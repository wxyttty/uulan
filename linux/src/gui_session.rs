#![allow(deprecated)]
//! One remote-desktop session window for the Linux desktop app. The window, toolbar, display
//! tabs, status text, menus, fullscreen floating button and statistics follow UI_SPEC.md through
//! `uulan_core::session_ui`; video decoding, audio playback, input, clipboard, file transfer and
//! cursor shapes are in worker threads and fed into the GTK main loop here.

use crate::gui_audio;
use crate::gui_browse::BrowseWindow;
use crate::gui_clipboard::ClipState;
use crate::gui_decode::{spawn_decode, spawn_events, DecodedFrame, Shared};
use crate::gui_files::{FileCmd, FileResult, Files};
use crate::gui_input::{
    button_code, keycode_from_gtk, pointer_norm, raw_super_to_command, scroll_units,
};
use crate::gui_menu;
use gtk::gdk;
use gtk::gio;
use gtk::glib;
use gtk::prelude::*;
use gtk4 as gtk;
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::process::Command;
use std::rc::{Rc, Weak};
use std::sync::atomic::{AtomicBool, Ordering::*};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use uulan_core::config::{self, Config, EdgeSide, Settings};
use uulan_core::files::{self, Dir, FileEvent, Purpose, Transfers};
use uulan_core::keymap::KeyMap;
use uulan_core::net::{now_us, Client, Closer, InputSender, SessionInfo, Stats, StatsSnapshot};
use uulan_core::overlay::{self, StatsView};
use uulan_core::proto::{self, OS_MAC, PRIVACY_MODE_COVER, PRIVACY_MODE_DISPLAYS_OFF};
use uulan_core::session::{
    input_blocked_notice, Privacy, SessionRequest, SECURE_DESKTOP_NOTICE, SUPER_SCREENS,
};
use uulan_core::session_ui::{self, Action, Cmd, Entry, MenuKind, Stream, Tool, ToolItem, Viewer};

/// The Linux viewer speaks Windows' key names and shortcuts but does not compose region updates.
const VIEWER: Viewer = Viewer::Web {
    mac: false,
    regions: true,
    regions_444: true,
};
const FAB_BODY: i32 = 36;
const FAB_GAP: i32 = 8;
const FAB_LIP: i32 = 11;

pub type EndFn = Rc<dyn Fn(SessionEndKind)>;
pub type SettingsFn = Rc<dyn Fn(&Settings, &Settings)>;

pub enum SessionEndKind {
    Closed,
    Disconnected(String),
    Reconnect {
        req: SessionRequest,
        remember: bool,
        game: bool,
    },
}

pub struct Session {
    inner: Rc<Inner>,
}

impl Session {
    pub fn window(&self) -> gtk::ApplicationWindow {
        self.inner.window.clone()
    }
    pub fn mark_closing(&self) -> bool {
        self.inner.shared.closing.swap(true, SeqCst)
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.inner.close();
    }
}

/// A small two-state widget: the full 36 px button, or the 11 px lip at the edge.
struct Fab {
    button: gtk::Button,
    lip: gtk::Button,
    side: Cell<EdgeSide>,
    pos: Cell<f32>,
    out: Cell<bool>,
    full_until: RefCell<Option<Instant>>,
    menu_open: Cell<bool>,
    drag: Cell<Option<(f64, f64)>>,
    drag_origin: Cell<(i32, i32)>,
    drag_free: Cell<Option<(i32, i32)>>,
    drag_active: Cell<bool>,
    ignore_click: Cell<bool>,
    hot: Cell<bool>,
}

struct Inner {
    req: RefCell<SessionRequest>,
    info: SessionInfo,
    remember: bool,
    on_end: EndFn,
    on_settings: SettingsFn,
    game_initial: bool,

    window: gtk::ApplicationWindow,
    overlay: gtk::Overlay,
    picture: gtk::Picture,
    headerbar: gtk::HeaderBar,
    name_label: gtk::Label,
    tabs_box: gtk::Box,
    stats_label: gtk::Label,
    toolbar_box: gtk::Box,
    toolbar_buttons: RefCell<Vec<(Tool, gtk::Button, gtk::Label, gtk::Image)>>,
    fab: Fab,
    stats_panel: gtk::Box,
    stats_rows: RefCell<Vec<(gtk::Label, gtk::Label)>>,
    message: gtk::Label,
    toast: gtk::Label,
    transfer_panel: gtk::Box,
    transfer_content: gtk::Box,
    transfer_sig: RefCell<String>,

    shared: Arc<Shared>,
    stats: Arc<Stats>,
    input: Arc<InputSender>,
    files: Rc<Files>,
    clip: RefCell<Option<Rc<ClipState>>>,
    transfers: RefCell<Transfers>,
    browse: RefCell<Option<BrowseWindow>>,
    browse_path: RefCell<String>,

    settings: RefCell<Settings>,
    privacy: RefCell<Privacy>,
    game: Cell<bool>,
    fullscreen: Cell<bool>,
    chroma_444: Cell<bool>,
    active: Cell<bool>,
    keymap: RefCell<KeyMap>,
    held: RefCell<HashSet<u16>>,
    swallowed: RefCell<HashSet<u16>>,
    last_ptr: Cell<Option<(f64, f64)>>,

    session_start: Instant,
    last_stats_at: Cell<Instant>,
    last_viewport: Cell<(u32, u32)>,
    ready_sent: Cell<bool>,
    notice: RefCell<Option<(String, Instant)>>,
    last_width_cls: Cell<u8>,

    pointer_lock: RefCell<Option<crate::gui_pointer_lock::PointerLock>>,
    lock_active: Cell<bool>,
    inhibit_active: Cell<bool>,
    menu_open: Cell<u32>,
    cursor_applied: RefCell<(Option<u32>, u64, bool, i32, i32)>,
    cursor_cache: RefCell<HashMap<(u32, i32, i32), gdk::Cursor>>,
    default_cursor: RefCell<Option<gdk::Cursor>>,
    hidden_cursor: RefCell<Option<gdk::Cursor>>,

    closer: RefCell<Option<Closer>>,
    audio_stop: Arc<AtomicBool>,
    threads: RefCell<Vec<JoinHandle<()>>>,
    timers: RefCell<Vec<glib::SourceId>>,
    timer_running: Cell<bool>,
    closed: Cell<bool>,
    weak_self: RefCell<Weak<Inner>>,
}

fn hotkey_letter(sc: u16) -> Option<char> {
    Some(match sc {
        0x21 => 'F',
        0x22 => 'G',
        0x18 => 'O',
        0x20 => 'D',
        0x14 => 'T',
        0x1F => 'S',
        0x32 => 'M',
        0x10 => 'Q',
        _ => return None,
    })
}

fn tool_icon(tool: Tool, exit_fullscreen: bool) -> &'static str {
    match tool {
        Tool::Quality => "image-x-generic-symbolic",
        Tool::Security => "security-high-symbolic",
        Tool::Devices => "input-keyboard-symbolic",
        Tool::Tools => "applications-engineering-symbolic",
        Tool::Audio => "audio-volume-high-symbolic",
        Tool::Fullscreen => {
            if exit_fullscreen {
                "view-restore-symbolic"
            } else {
                "view-fullscreen-symbolic"
            }
        }
        Tool::Center => "emblem-system-symbolic",
        Tool::Place => "video-display-symbolic",
    }
}

fn ctrl(sc: u16) -> bool {
    sc == 0x1D || sc == 0xE01D
}
fn alt(sc: u16) -> bool {
    sc == 0x38 || sc == 0xE038
}
fn shift(sc: u16) -> bool {
    sc == 0x2A || sc == 0x36
}

fn norm_point(shared: &Shared, picture: &gtk::Picture, x: f64, y: f64) -> (u16, u16) {
    let size = shared.stream_size.load(Relaxed);
    pointer_norm(
        x,
        y,
        (
            picture.width().max(0) as f64,
            picture.height().max(0) as f64,
        ),
        ((size >> 32) as u32, size as u32),
    )
}

/// The local pointer shown when the host does not draw a cursor into the video and sends no
/// cursor shapes (the Linux host): always an opaque, visible arrow so the user can find the
/// pointer over the remote picture.
fn default_arrow_cursor() -> gdk::Cursor {
    for name in ["default", "left_ptr", "arrow"] {
        if let Some(cur) = gdk::Cursor::from_name(name, None::<&gdk::Cursor>) {
            return cur;
        }
    }
    // Fallback: draw a classic white arrow with a black outline.
    const W: i32 = 12;
    const H: i32 = 19;
    let mut px = vec![0u8; (W * H * 4) as usize];
    let mut plot = |x: i32, y: i32, r: u8, g: u8, b: u8| {
        if x >= 0 && y >= 0 && x < W && y < H {
            let i = ((y * W + x) * 4) as usize;
            px[i] = b;
            px[i + 1] = g;
            px[i + 2] = r;
            px[i + 3] = 255;
        }
    };
    // Outline
    for y in 0..H {
        let w = (y * 8) / H + 1;
        for x in -1..=w {
            plot(x, y, 0, 0, 0);
        }
    }
    for y in 1..H - 1 {
        let w = (y * 8) / H;
        for x in 0..w {
            plot(x, y, 255, 255, 255);
        }
    }
    // Stem
    for y in 10..H {
        for x in 3..6 {
            plot(x, y, 0, 0, 0);
        }
    }
    for y in 10..H - 1 {
        for x in 4..5 {
            plot(x, y, 255, 255, 255);
        }
    }
    let bytes = glib::Bytes::from_owned(px);
    let tex = gdk::MemoryTexture::new(W, H, gdk::MemoryFormat::B8g8r8a8, &bytes, (W * 4) as usize);
    gdk::Cursor::from_texture(&tex, 0, 0, None::<&gdk::Cursor>)
}

fn scale_bgra(src: &[u8], sw: u32, sh: u32, dw: u32, dh: u32) -> Vec<u8> {
    if sw == dw && sh == dh {
        return src.to_vec();
    }
    let mut out = vec![0u8; dw as usize * dh as usize * 4];
    for y in 0..dh {
        let sy = (y as f32 + 0.5) * sh as f32 / dh as f32 - 0.5;
        let y0 = sy.max(0.0) as u32;
        let y1 = (y0 + 1).min(sh - 1);
        let fy = (sy - y0 as f32).clamp(0.0, 1.0);
        for x in 0..dw {
            let sx = (x as f32 + 0.5) * sw as f32 / dw as f32 - 0.5;
            let x0 = sx.max(0.0) as u32;
            let x1 = (x0 + 1).min(sw - 1);
            let fx = (sx - x0 as f32).clamp(0.0, 1.0);
            for c in 0..4usize {
                let p = |xx: u32, yy: u32| src[(yy * sw + xx) as usize * 4 + c] as f32;
                let v = p(x0, y0) * (1.0 - fx) * (1.0 - fy)
                    + p(x1, y0) * fx * (1.0 - fy)
                    + p(x0, y1) * (1.0 - fx) * fy
                    + p(x1, y1) * fx * fy;
                out[(y as usize * dw as usize + x as usize) * 4 + c] =
                    v.round().clamp(0.0, 255.0) as u8;
            }
        }
    }
    out
}

pub fn open_session(
    app: &gtk::Application,
    _id: u64,
    req: SessionRequest,
    client: Client,
    remember: bool,
    game_initial: bool,
    on_end: EndFn,
    on_settings: SettingsFn,
) -> Session {
    let Client {
        info,
        input,
        stats,
        audio,
        frames,
        frame_sink: _,
        events,
        closer,
    } = client;
    let settings = req.settings.clone();
    let shared = Arc::new(Shared::new(info.width, info.height));
    let files = Rc::new(Files::spawn(info.addr, info.token, input.clone()));
    let audio_stop = Arc::new(AtomicBool::new(false));

    let window = gtk::ApplicationWindow::builder()
        .application(app)
        .title(&info.host_name)
        .default_width(1280)
        .default_height(800)
        .build();

    let overlay = gtk::Overlay::new();
    overlay.add_css_class("video-area");
    let picture = gtk::Picture::new();
    picture.set_content_fit(gtk::ContentFit::Contain);
    picture.set_hexpand(true);
    picture.set_vexpand(true);
    picture.set_can_focus(true);
    picture.set_focusable(true);
    overlay.set_child(Some(&picture));

    let message = gtk::Label::new(Some("正在接收画面…"));
    message.add_css_class("osd");
    message.set_halign(gtk::Align::Center);
    message.set_valign(gtk::Align::Center);
    message.set_wrap(true);
    message.set_max_width_chars(64);
    message.set_can_target(false);
    overlay.add_overlay(&message);

    let toast = gtk::Label::new(None);
    toast.add_css_class("toast");
    toast.set_halign(gtk::Align::Center);
    toast.set_valign(gtk::Align::Start);
    toast.set_margin_top(16);
    toast.set_wrap(true);
    toast.set_max_width_chars(70);
    toast.set_can_target(false);
    toast.set_visible(false);
    overlay.add_overlay(&toast);

    let stats_panel = gtk::Box::new(gtk::Orientation::Vertical, 1);
    stats_panel.add_css_class("stats-panel");
    stats_panel.set_halign(gtk::Align::End);
    stats_panel.set_valign(gtk::Align::End);
    stats_panel.set_margin_end(16);
    stats_panel.set_margin_bottom(64);
    stats_panel.set_can_target(false);
    stats_panel.set_visible(false);
    overlay.add_overlay(&stats_panel);
    let mut rows = Vec::new();
    for name in [
        "时长", "画面", "编码", "帧率", "码率", "延迟", "网络", "丢包",
    ] {
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 24);
        row.add_css_class("stats-row");
        let n = gtk::Label::new(Some(name));
        n.add_css_class("stats-name");
        n.set_xalign(0.0);
        let v = gtk::Label::new(Some(""));
        v.add_css_class("stats-value");
        v.set_xalign(1.0);
        v.set_hexpand(true);
        row.append(&n);
        row.append(&v);
        stats_panel.append(&row);
        rows.push((n, v));
    }

    let transfer_panel = gtk::Box::new(gtk::Orientation::Vertical, 6);
    transfer_panel.add_css_class("transfer-panel");
    transfer_panel.set_halign(gtk::Align::Center);
    transfer_panel.set_valign(gtk::Align::End);
    transfer_panel.set_margin_bottom(48);
    transfer_panel.set_visible(false);
    overlay.add_overlay(&transfer_panel);
    let transfer_content = gtk::Box::new(gtk::Orientation::Vertical, 3);
    transfer_panel.append(&transfer_content);

    // Floating button (fullscreen) and its tucked lip.
    let fab_button = gtk::Button::new();
    fab_button.add_css_class("fab");
    fab_button.set_size_request(FAB_BODY, FAB_BODY);
    fab_button.set_halign(gtk::Align::Start);
    fab_button.set_valign(gtk::Align::Start);
    fab_button.set_child(Some(&gtk::Image::from_icon_name("emblem-system-symbolic")));
    fab_button.set_tooltip_text(Some("控制中心"));
    fab_button.set_visible(false);
    overlay.add_overlay(&fab_button);
    let fab_lip = gtk::Button::new();
    fab_lip.add_css_class("fab-lip");
    fab_lip.set_halign(gtk::Align::Start);
    fab_lip.set_valign(gtk::Align::Start);
    let dash = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    dash.add_css_class("fab-dash");
    dash.set_size_request(14, 3);
    fab_lip.set_child(Some(&dash));
    fab_lip.set_tooltip_text(Some("控制中心"));
    fab_lip.set_visible(false);
    overlay.add_overlay(&fab_lip);

    let headerbar = gtk::HeaderBar::new();
    // No centred window title: the host name, display tabs and stats live at the left.
    headerbar.set_title_widget(Some(&gtk::Label::new(None)));
    let left = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    let name_label = gtk::Label::new(Some(&info.host_name));
    name_label.add_css_class("session-title");
    name_label.set_ellipsize(gtk::pango::EllipsizeMode::End);
    left.append(&name_label);
    let tabs_box = gtk::Box::new(gtk::Orientation::Horizontal, 4);
    left.append(&tabs_box);
    let stats_label = gtk::Label::new(Some(""));
    stats_label.add_css_class("session-stats");
    stats_label.set_ellipsize(gtk::pango::EllipsizeMode::End);
    left.append(&stats_label);
    headerbar.pack_start(&left);
    let toolbar_box = gtk::Box::new(gtk::Orientation::Horizontal, 2);
    headerbar.pack_end(&toolbar_box);
    window.add_css_class("session-window");
    window.set_titlebar(Some(&headerbar));
    window.set_child(Some(&overlay));

    let inner = Rc::new_cyclic(|_weak| {
        let fab = Fab {
            button: fab_button.clone(),
            lip: fab_lip.clone(),
            side: Cell::new(settings.edge_side),
            pos: Cell::new(settings.edge_pos),
            out: Cell::new(false),
            full_until: RefCell::new(None),
            menu_open: Cell::new(false),
            drag: Cell::new(None),
            drag_origin: Cell::new((0, 0)),
            drag_free: Cell::new(None),
            drag_active: Cell::new(false),
            ignore_click: Cell::new(false),
            hot: Cell::new(false),
        };
        let this = Inner {
            req: RefCell::new(req.clone()),
            info: info.clone(),
            remember,
            on_end: on_end.clone(),
            on_settings: on_settings.clone(),
            game_initial,
            window: window.clone(),
            overlay: overlay.clone(),
            picture: picture.clone(),
            headerbar: headerbar.clone(),
            name_label: name_label.clone(),
            tabs_box: tabs_box.clone(),
            stats_label: stats_label.clone(),
            toolbar_box: toolbar_box.clone(),
            toolbar_buttons: RefCell::new(Vec::new()),
            fab,
            stats_panel,
            stats_rows: RefCell::new(rows),
            message,
            toast,
            transfer_panel,
            transfer_content,
            transfer_sig: RefCell::new(String::new()),
            shared: shared.clone(),
            stats: stats.clone(),
            input: input.clone(),
            files: files.clone(),
            clip: RefCell::new(None),
            transfers: RefCell::new(Transfers::default()),
            browse: RefCell::new(None),
            browse_path: RefCell::new(String::new()),
            settings: RefCell::new(settings.clone()),
            privacy: RefCell::new(Privacy::default()),
            game: Cell::new(false),
            fullscreen: Cell::new(false),
            chroma_444: Cell::new(info.chroma_444),
            active: Cell::new(true),
            // Linux 默认按物理键位发送：Ctrl 仍是 Control（Ctrl+C 能中断终端），
            // Win 是 Command（Win+Tab、Win+C 走 Mac 系统快捷键）。用户在设置里
            // 显式改过 key_map 后按用户映射发送。
            keymap: RefCell::new(if settings.key_map.is_some() && info.host_os == OS_MAC {
                settings.keys()
            } else {
                KeyMap::DIRECT
            }),
            held: RefCell::new(HashSet::new()),
            swallowed: RefCell::new(HashSet::new()),
            last_ptr: Cell::new(None),
            session_start: Instant::now(),
            last_stats_at: Cell::new(Instant::now()),
            last_viewport: Cell::new((0, 0)),
            ready_sent: Cell::new(false),
            notice: RefCell::new(None),
            last_width_cls: Cell::new(255),
            pointer_lock: RefCell::new(None),
            lock_active: Cell::new(false),
            inhibit_active: Cell::new(false),
            menu_open: Cell::new(0),
            cursor_applied: RefCell::new((Some(u32::MAX), u64::MAX, true, -1, -1)),
            cursor_cache: RefCell::new(HashMap::new()),
            default_cursor: RefCell::new(None),
            hidden_cursor: RefCell::new(None),
            closer: RefCell::new(Some(closer)),
            audio_stop: audio_stop.clone(),
            threads: RefCell::new(Vec::new()),
            timers: RefCell::new(Vec::new()),
            timer_running: Cell::new(false),
            closed: Cell::new(false),
            weak_self: RefCell::new(Weak::new()),
        };
        this
    });

    *inner.weak_self.borrow_mut() = Rc::downgrade(&inner);
    // Params 携带的是 settings.keys()；Linux 的默认物理键位需要同步给 InputSender。
    inner.input.set_keys(*inner.keymap.borrow());
    inner.setup_input(Rc::downgrade(&inner));
    inner.setup_workers(frames, events, audio);
    inner.rebuild_tabs();
    inner.rebuild_toolbar();
    inner.update_cursor();
    window.present();
    let weak = Rc::downgrade(&inner);
    let source = glib::timeout_add_local(Duration::from_millis(2), move || {
        let Some(inner) = weak.upgrade() else {
            return glib::ControlFlow::Break;
        };
        if inner.closed.get() {
            return glib::ControlFlow::Break;
        }
        inner.timer_running.set(true);
        let action = inner.tick();
        inner.timer_running.set(false);
        if let Some(kind) = action {
            (inner.on_end)(kind);
            return glib::ControlFlow::Break;
        }
        glib::ControlFlow::Continue
    });
    inner.timers.borrow_mut().push(source);
    if inner.settings.borrow().fullscreen {
        inner.toggle_fullscreen();
    }
    if inner.game_initial {
        inner.game.set(true);
        inner.set_toast("游戏模式已开启（Ctrl+Alt+Shift+G 退出）", 3);
        let weak = Rc::downgrade(&inner);
        glib::idle_add_local_once(move || {
            if let Some(inner) = weak.upgrade() {
                if inner.game.get() {
                    inner.start_pointer_lock();
                }
            }
        });
    }
    Session { inner }
}

impl Inner {
    fn setup_workers(
        &self,
        frames: std::sync::mpsc::Receiver<uulan_core::net::Frame>,
        events: std::sync::mpsc::Receiver<uulan_core::net::Event>,
        audio: Arc<uulan_core::audio::AudioQueue>,
    ) {
        let clipboard = self.info.clipboard && self.settings.borrow().clipboard;
        if clipboard {
            let notice: Rc<dyn Fn(String)> = {
                let shared = self.shared.clone();
                Rc::new(move |s| shared.notice(s))
            };
            let clip = ClipState::new(
                self.files.clone(),
                self.input.clone(),
                true,
                self.info.file_clip,
                self.info.file_clip_bidir,
                self.info.addr.ip().is_loopback(),
                notice,
            );
            *self.clip.borrow_mut() = Some(clip);
        }
        let mut threads = self.threads.borrow_mut();
        threads.push(spawn_decode(
            frames,
            self.stats.clone(),
            self.input.clone(),
            self.shared.clone(),
            self.info.hevc,
            self.info.regions,
            self.info.chroma_444,
        ));
        threads.push(spawn_events(events, self.shared.clone(), clipboard));
        if self.info.audio && self.settings.borrow().audio {
            threads.push(gui_audio::spawn(audio, self.audio_stop.clone()));
        }
    }

    fn setup_input(self: &Rc<Self>, weak: Weak<Inner>) {
        // Keyboard.
        let key = gtk::EventControllerKey::new();
        key.set_propagation_phase(gtk::PropagationPhase::Capture);
        {
            let weak = weak.clone();
            key.connect_key_pressed(move |_, keyval, keycode, state| match weak.upgrade() {
                Some(inner) => inner.on_key(keyval, keycode, state, true),
                None => glib::Propagation::Proceed,
            });
        }
        {
            let weak = weak.clone();
            key.connect_key_released(move |_, keyval, keycode, state| {
                if let Some(inner) = weak.upgrade() {
                    let _ = inner.on_key(keyval, keycode, state, false);
                }
            });
        }
        self.window.add_controller(key);

        // Pointer over the picture: absolute input / relative in game mode.
        let motion = gtk::EventControllerMotion::new();
        {
            let weak = weak.clone();
            motion.connect_motion(move |_, x, y| {
                if let Some(inner) = weak.upgrade() {
                    inner.on_motion(x, y);
                }
            });
        }
        {
            let weak = weak.clone();
            motion.connect_leave(move |_| {
                if let Some(inner) = weak.upgrade() {
                    inner.last_ptr.set(None);
                }
            });
        }
        self.picture.add_controller(motion);

        let click = gtk::GestureClick::new();
        click.set_button(0);
        {
            let weak = weak.clone();
            click.connect_pressed(move |g, _n, x, y| {
                if let Some(inner) = weak.upgrade() {
                    if let Some(b) = button_code(g.current_button()) {
                        inner.on_button(b, true, x, y);
                    }
                }
            });
        }
        {
            let weak = weak.clone();
            click.connect_released(move |g, _n, x, y| {
                if let Some(inner) = weak.upgrade() {
                    if let Some(b) = button_code(g.current_button()) {
                        inner.on_button(b, false, x, y);
                    }
                }
            });
        }
        self.picture.add_controller(click);

        let scroll = gtk::EventControllerScroll::new(gtk::EventControllerScrollFlags::BOTH_AXES);
        let rem = Rc::new(Cell::new((0.0f64, 0.0f64)));
        {
            let weak = weak.clone();
            let rem = rem.clone();
            scroll.connect_scroll(move |_, dx, dy| {
                if let Some(inner) = weak.upgrade() {
                    inner.on_scroll(dx, dy, &rem);
                }
                glib::Propagation::Proceed
            });
        }
        self.picture.add_controller(scroll);

        // Window-wide motion: the fullscreen floating button's edge hot zone.
        let win_motion = gtk::EventControllerMotion::new();
        win_motion.set_propagation_phase(gtk::PropagationPhase::Capture);
        {
            let weak = weak.clone();
            win_motion.connect_motion(move |_, x, y| {
                if let Some(inner) = weak.upgrade() {
                    inner.on_window_motion(x, y);
                }
            });
        }
        self.window.add_controller(win_motion);

        // Focus loss: lift every key and button.
        {
            let weak = weak.clone();
            self.window.connect_is_active_notify(move |w| {
                let active = w.is_active();
                if let Some(inner) = weak.upgrade() {
                    inner.active.set(active);
                    if !active {
                        inner.set_shortcut_inhibit(false);
                        inner.input.release_all();
                        inner.held.borrow_mut().clear();
                        inner.swallowed.borrow_mut().clear();
                        inner.last_ptr.set(None);
                        inner.stop_pointer_lock();
                    } else {
                        inner.set_shortcut_inhibit(true);
                        if inner.game.get() {
                            inner.start_pointer_lock();
                        }
                    }
                }
            });
        }

        // Dropping files / folders on the session sends them to the host.
        let drop = gtk::DropTarget::new(gdk::FileList::static_type(), gdk::DragAction::COPY);
        {
            let weak = weak.clone();
            drop.connect_drop(move |_, value, _, _| {
                let Some(inner) = weak.upgrade() else {
                    return false;
                };
                let Ok(list) = value.get::<gdk::FileList>() else {
                    return false;
                };
                let paths: Vec<PathBuf> = list.files().iter().filter_map(|f| f.path()).collect();
                if paths.is_empty() {
                    false
                } else {
                    inner.send_files(paths);
                    true
                }
            });
        }
        self.window.add_controller(drop);

        // FAB: click opens the control centre, drag moves it, lip slides it back out.
        {
            let weak = weak.clone();
            self.fab.button.connect_clicked(move |_| {
                let Some(inner) = weak.upgrade() else { return };
                if inner.fab.ignore_click.replace(false) {
                    return;
                }
                inner.open_full_menu_for_fab();
            });
        }
        {
            let weak = weak.clone();
            self.fab.lip.connect_clicked(move |_| {
                if let Some(inner) = weak.upgrade() {
                    inner.show_fab(true, 4);
                }
            });
        }
        let drag = gtk::GestureDrag::new();
        {
            let weak = weak.clone();
            drag.connect_drag_begin(move |_, x, y| {
                let Some(inner) = weak.upgrade() else { return };
                inner.fab.drag.set(Some((x, y)));
                inner.fab.drag_active.set(false);
                let (bx, by) = fab_button_pos(&inner);
                inner.fab.drag_origin.set((bx, by));
                inner.fab.drag_free.set(Some((bx, by)));
            });
        }
        {
            let weak = weak.clone();
            drag.connect_drag_update(move |_, dx, dy| {
                let Some(inner) = weak.upgrade() else { return };
                if inner.fab.drag.get().is_none() {
                    return;
                }
                if !inner.fab.drag_active.get() {
                    if dx * dx + dy * dy < 25.0 {
                        return;
                    }
                    inner.fab.drag_active.set(true);
                    inner.fab.ignore_click.set(true);
                }
                let (ox, oy) = inner.fab.drag_origin.get();
                inner
                    .fab
                    .drag_free
                    .set(Some((ox + dx as i32, oy + dy as i32)));
                inner.position_fab();
            });
        }
        {
            let weak = weak.clone();
            drag.connect_drag_end(move |_, _, _| {
                let Some(inner) = weak.upgrade() else { return };
                let was_drag = inner.fab.drag_active.replace(false);
                inner.fab.drag.set(None);
                let screen = (inner.overlay.width(), inner.overlay.height());
                if was_drag {
                    if let Some((x, y)) = inner.fab.drag_free.take() {
                        let (side, pos) =
                            overlay::dock((x + FAB_BODY / 2, y + FAB_BODY / 2), screen);
                        inner.fab.side.set(side);
                        inner.fab.pos.set(pos);
                        let mut cfg = Config::load();
                        cfg.settings.edge_side = side;
                        cfg.settings.edge_pos = pos;
                        let _ = cfg.save();
                    }
                    let weak3 = weak.clone();
                    glib::timeout_add_local_once(Duration::from_millis(250), move || {
                        if let Some(inner) = weak3.upgrade() {
                            inner.fab.ignore_click.set(false);
                        }
                    });
                    inner.show_fab(true, 1);
                } else {
                    inner.fab.drag_free.take();
                }
                inner.update_fab_layout();
            });
        }
        self.fab.button.add_controller(drag);

        // Window close: tell the app and let GTK close it.
        {
            let weak = weak.clone();
            self.window.connect_close_request(move |_| {
                if let Some(inner) = weak.upgrade() {
                    if !inner.shared.closing.swap(true, SeqCst) {
                        (inner.on_end)(SessionEndKind::Closed);
                    }
                }
                glib::Propagation::Proceed
            });
        }
    }

    fn ui_state<'a>(&'a self, settings: &'a Settings, stream: &'a Stream) -> session_ui::State<'a> {
        session_ui::State {
            viewer: VIEWER,
            settings,
            stream: Some(stream),
            resolution_overridden: false,
            hevc_available: true,
            hevc_444_available: true,
            fullscreen: self.fullscreen.get(),
            game: self.game.get(),
            privacy: *self.privacy.borrow(),
            transfers: self.transfers.borrow().is_active(),
            as_screen: None,
        }
    }

    fn stream_snapshot(&self) -> Stream {
        let size = self.shared.stream_size.load(Relaxed);
        let (w, h) = ((size >> 32) as u32, size as u32);
        let target_fps = self.stats.target_fps.load(Relaxed);
        let target_kbps = self.stats.target_kbps.load(Relaxed);
        Stream {
            host_name: self.info.host_name.clone(),
            host_os: self.info.host_os,
            caps: self.info.caps,
            width: w,
            height: h,
            fps: if target_fps > 0 {
                target_fps
            } else {
                self.settings.borrow().fps as u32
            },
            kbps: if target_kbps > 0 {
                target_kbps
            } else {
                self.info.bitrate_kbps
            },
            hevc: self.info.hevc,
            chroma_444: self.chroma_444.get(),
            regions: self.info.regions,
            display_id: self.info.display_id,
            displays: self.info.displays.clone(),
            decoder: Some("FFmpeg (软件解码)".into()),
        }
    }

    fn menu_entries(&self, kind: MenuKind) -> Vec<Entry> {
        // 菜单显示会话实际生效的按键映射（Linux 默认物理键位），不写回配置。
        let mut settings = self.settings.borrow().clone();
        settings.set_keys(*self.keymap.borrow());
        let stream = self.stream_snapshot();
        let st = self.ui_state(&settings, &stream);
        gui_menu::fixup(session_ui::menu(kind, &st))
    }

    fn show_menu(
        &self,
        kind: MenuKind,
        anchor: &impl IsA<gtk::Widget>,
        position: Option<gtk::PositionType>,
    ) {
        let title = match kind {
            MenuKind::Full => "控制中心",
            MenuKind::Quality => "画质",
            MenuKind::Security => "安全",
            MenuKind::Devices => "外设",
            MenuKind::Tools => "工具",
            MenuKind::Place => "位置",
        };
        let entries = self.menu_entries(kind);
        let weak = self.weak_self.borrow().clone();
        let on_cmd: gui_menu::CmdHandler = Rc::new(move |cmd| {
            if let Some(inner) = weak.upgrade() {
                inner.exec_cmd(cmd);
            }
        });
        self.menu_open.set(self.menu_open.get() + 1);
        self.set_shortcut_inhibit(false);
        let popup = gui_menu::popup(
            anchor,
            title,
            entries,
            on_cmd,
            position,
            self.fullscreen.get(),
        );
        {
            let weak = self.weak_self.borrow().clone();
            popup.connect_closed(move |_| {
                if let Some(inner) = weak.upgrade() {
                    inner.menu_open.set(inner.menu_open.get().saturating_sub(1));
                }
            });
        }
        if kind == MenuKind::Full {
            self.fab.menu_open.set(true);
            let weak = self.weak_self.borrow().clone();
            popup.connect_closed(move |_| {
                if let Some(inner) = weak.upgrade() {
                    inner.fab.menu_open.set(false);
                    inner.show_fab(false, 1);
                }
            });
        }
    }

    fn rebuild_toolbar(&self) {
        let stream = self.stream_snapshot();
        let settings = self.settings.borrow().clone();
        let st = self.ui_state(&settings, &stream);
        let items = session_ui::toolbar(&st);
        let weak = self.weak_self.borrow().clone();
        let mut buttons = self.toolbar_buttons.borrow_mut();
        while let Some(c) = self.toolbar_box.first_child() {
            self.toolbar_box.remove(&c);
        }
        buttons.clear();
        for ToolItem { tool, label, .. } in items {
            let btn = gtk::Button::new();
            btn.add_css_class("toolbar-btn");
            btn.set_tooltip_text(Some(label));
            let child = gtk::Box::new(gtk::Orientation::Horizontal, 4);
            let img = gtk::Image::from_icon_name(tool_icon(tool, false));
            img.set_pixel_size(14);
            let lab = gtk::Label::new(Some(label));
            child.append(&img);
            child.append(&lab);
            btn.set_child(Some(&child));
            match tool.menu() {
                Some(kind) => {
                    let weak = weak.clone();
                    btn.connect_clicked(move |b| {
                        if let Some(inner) = weak.upgrade() {
                            inner.show_menu(kind, b, Some(gtk::PositionType::Bottom));
                        }
                    });
                }
                None => {
                    if let Some(cmd) = tool.cmd() {
                        let weak = weak.clone();
                        btn.connect_clicked(move |_| {
                            if let Some(inner) = weak.upgrade() {
                                inner.exec_cmd(cmd);
                            }
                        });
                    }
                }
            }
            self.toolbar_box.append(&btn);
            buttons.push((tool, btn, lab, img));
        }
        drop(buttons);
        self.update_toolbar();
    }

    fn update_toolbar(&self) {
        let stream = self.stream_snapshot();
        let settings = self.settings.borrow().clone();
        let st = self.ui_state(&settings, &stream);
        let items = session_ui::toolbar(&st);
        let width = self.window.width();
        let mode = if width < 780 {
            3
        } else if width < 940 {
            2
        } else if width < 1100 {
            1
        } else {
            0
        };
        self.last_width_cls.set(mode);
        for (tool, btn, lab, img) in self.toolbar_buttons.borrow().iter() {
            if let Some(item) = items.iter().find(|i| i.tool == *tool) {
                lab.set_text(item.label);
                btn.set_tooltip_text(Some(item.label));
                img.set_icon_name(Some(tool_icon(*tool, item.label == "退出全屏")));
                // Only menu categories stay lit; toggles like 声音/全屏 are not highlighted.
                if item.active && tool.menu().is_some() {
                    btn.add_css_class("toolbar-btn-active");
                } else {
                    btn.remove_css_class("toolbar-btn-active");
                }
                let keep_label = mode < 2 || matches!(tool, Tool::Fullscreen | Tool::Center);
                lab.set_visible(keep_label);
            }
            btn.set_visible(true);
        }
        self.stats_label
            .set_visible(settings.show_stats && mode == 0 && !self.fullscreen.get());
        self.update_tabs(mode);
    }

    fn rebuild_tabs(&self) {
        while let Some(c) = self.tabs_box.first_child() {
            self.tabs_box.remove(&c);
        }
        if self.info.displays.len() <= 1 {
            return;
        }
        let settings = self.settings.borrow().clone();
        let stream = self.stream_snapshot();
        let st = self.ui_state(&settings, &stream);
        let tabs = session_ui::display_tabs(&st);
        let weak = self.weak_self.borrow().clone();
        for tab in tabs {
            let btn = gtk::Button::with_label(&tab.label);
            btn.add_css_class("display-tab");
            btn.set_tooltip_text(Some(&tab.tip));
            if tab.current {
                btn.add_css_class("display-tab-active");
            }
            if let Cmd::Display(k) = tab.cmd {
                let weak = weak.clone();
                btn.connect_clicked(move |_| {
                    if let Some(inner) = weak.upgrade() {
                        inner.exec_cmd(Cmd::Display(k));
                    }
                });
            }
            self.tabs_box.append(&btn);
        }
    }

    fn update_tabs(&self, mode: u8) {
        if self.info.displays.len() <= 1 {
            return;
        }
        let settings = self.settings.borrow().clone();
        let stream = self.stream_snapshot();
        let st = self.ui_state(&settings, &stream);
        let tabs = session_ui::display_tabs(&st);
        let children: Vec<gtk::Widget> = {
            let mut v = Vec::new();
            let mut c = self.tabs_box.first_child();
            while let Some(w) = c {
                c = w.next_sibling();
                v.push(w);
            }
            v
        };
        for (btn, tab) in children.into_iter().zip(tabs.iter()) {
            if let Ok(b) = btn.downcast::<gtk::Button>() {
                let text = if mode >= 1 { &tab.short } else { &tab.label };
                if let Some(l) = b.child().and_then(|c| c.downcast::<gtk::Label>().ok()) {
                    l.set_text(text);
                }
                b.set_tooltip_text(Some(&tab.tip));
            }
        }
        self.name_label.set_visible(true);
        self.tabs_box.set_visible(true);
        let _ = mode;
    }

    fn set_toast(&self, text: impl Into<String>, secs: u64) {
        *self.notice.borrow_mut() = Some((text.into(), Instant::now() + Duration::from_secs(secs)));
    }

    fn send_files(&self, paths: Vec<PathBuf>) {
        if paths.is_empty() {
            return;
        }
        self.files.send(FileCmd::Send(paths));
    }
}

impl Inner {
    fn request_reconnect(&self, req: SessionRequest, game: bool) {
        (self.on_end)(SessionEndKind::Reconnect {
            req,
            remember: self.remember,
            game,
        });
    }

    fn reconnect_settings(&self) {
        let mut req = self.req.borrow().clone();
        req.settings = self.settings.borrow().clone();
        req.native = None;
        req.host_os = Some(self.info.host_os);
        self.request_reconnect(req, self.game.get());
    }

    fn save_settings(&self, before: &Settings, after: &Settings) {
        let (b, a) = (before.clone(), after.clone());
        Config::update(move |c| c.settings.apply_changes(&b, &a));
        (self.on_settings)(before, after);
    }

    fn exec_cmd(&self, cmd: Cmd) {
        match cmd {
            Cmd::Fullscreen => {
                self.toggle_fullscreen();
                return;
            }
            Cmd::Minimize => {
                self.window.minimize();
                return;
            }
            Cmd::Disconnect => {
                (self.on_end)(SessionEndKind::Closed);
                return;
            }
            Cmd::Combo(k) => {
                if let Some(c) = session_ui::combos(self.info.host_os).get(k) {
                    self.input.combo(c.scancodes);
                }
                return;
            }
            Cmd::Refresh => {
                self.input.request_keyframe();
                self.set_toast("正在刷新画面…", 2);
                return;
            }
            Cmd::NextDisplay => {
                if let Some(k) = session_ui::next_display(&self.info.displays, self.info.display_id)
                {
                    self.switch_display(k);
                }
                return;
            }
            Cmd::Display(k) => {
                self.switch_display(k);
                return;
            }
            Cmd::Game => {
                self.toggle_game();
                return;
            }
            Cmd::Privacy | Cmd::DisplayOff | Cmd::SuperScreen(_) => {
                self.privacy_command(cmd);
                return;
            }
            Cmd::PickPrivacyImage => {
                self.pick_privacy_image();
                return;
            }
            Cmd::ClearPrivacyImage => {
                match config::set_privacy_image(None) {
                    Ok(()) => {
                        self.input.sync_privacy_image();
                        self.set_toast("隐私屏图片已清除，恢复黑屏", 3);
                    }
                    Err(e) => self.set_toast(e, 4),
                }
                return;
            }
            Cmd::SendFiles => {
                self.pick_send_files(false);
                return;
            }
            Cmd::SendFolder => {
                self.pick_send_files(true);
                return;
            }
            Cmd::BrowseFiles => {
                self.open_browse();
                return;
            }
            Cmd::PullFiles => {
                self.files.send(FileCmd::Pull);
                self.set_toast("正在请对方发送复制的文件…", 3);
                return;
            }
            Cmd::CancelFiles => {
                self.files.send(FileCmd::Cancel(Dir::Send));
                self.files.send(FileCmd::Cancel(Dir::Recv));
                self.transfers.borrow_mut().set_cancelling(Dir::Send);
                self.transfers.borrow_mut().set_cancelling(Dir::Recv);
                self.update_transfer_bar();
                return;
            }
            _ => {}
        }
        let before = self.settings.borrow().clone();
        let mut settings = before.clone();
        // 菜单展示的是 Linux 默认物理键位；第一次改映射时从这份生效映射开始算。
        if matches!(cmd, Cmd::MapKey(..))
            && self.info.host_os == OS_MAC
            && settings.key_map.is_none()
        {
            settings.set_keys(*self.keymap.borrow());
        }
        match session_ui::apply(cmd, &mut settings, self.game.get()) {
            Some(true) => {
                *self.settings.borrow_mut() = settings.clone();
                self.save_settings(&before, &settings);
                self.reconnect_settings();
            }
            Some(false) => {
                if matches!(cmd, Cmd::ResetKeys) {
                    // Linux 的默认是物理键位，而不是上游的 Ctrl↔Command 互换。
                    settings.set_keys(KeyMap::DIRECT);
                }
                *self.settings.borrow_mut() = settings.clone();
                self.save_settings(&before, &settings);
                if matches!(cmd, Cmd::MapKey(..) | Cmd::ResetKeys) {
                    let keys = if self.info.host_os == OS_MAC {
                        settings.keys()
                    } else {
                        KeyMap::DIRECT
                    };
                    *self.keymap.borrow_mut() = keys;
                    self.input.set_keys(keys);
                }
                self.update_toolbar();
                self.update_stats_panel();
            }
            None => {}
        }
    }

    fn switch_display(&self, k: usize) {
        let Some(d) = self.info.displays.get(k) else {
            return;
        };
        let mut req = self.req.borrow().clone();
        req.settings = self.settings.borrow().clone();
        req.display_id = d.id;
        req.native = Some((d.width as u32, d.height as u32));
        req.host_os = Some(self.info.host_os);
        Config::update(|c| {
            if let Some(h) = c
                .hosts
                .iter_mut()
                .find(|h| h.id == self.info.host_id || (h.addr == req.addr && h.port == req.port))
            {
                h.display_id = d.id;
            }
        });
        self.request_reconnect(req, self.game.get());
    }

    fn privacy_command(&self, cmd: Cmd) {
        let mut p = self.privacy.borrow_mut();
        let (mode, note) = match cmd {
            Cmd::SuperScreen(k) => match SUPER_SCREENS.get(k) {
                Some((_, size)) => p.super_screen(*size),
                None => return,
            },
            Cmd::DisplayOff => p.toggle(PRIVACY_MODE_DISPLAYS_OFF),
            _ => p.toggle(PRIVACY_MODE_COVER),
        };
        let screen = p.screen;
        drop(p);
        self.input.privacy(mode, screen);
        self.set_toast(note, 4);
    }

    fn pick_privacy_image(&self) {
        let dialog = gtk::FileDialog::new();
        dialog.set_title("选择隐私屏图片");
        let weak = self.weak_self.borrow().clone();
        let parent = self.window.clone();
        dialog.open(Some(&parent), None::<&gio::Cancellable>, move |res| {
            let Some(inner) = weak.upgrade() else { return };
            match res {
                Ok(file) => {
                    let Some(path) = file.path() else { return };
                    match config::set_privacy_image(Some(&path)) {
                        Ok(()) => {
                            inner.input.sync_privacy_image();
                            inner.set_toast("隐私屏图片已更新", 3);
                        }
                        Err(e) => inner.set_toast(e, 4),
                    }
                }
                Err(e) if e.matches(gtk::gio::IOErrorEnum::Cancelled) => {}
                Err(e) => inner.set_toast(format!("选择图片失败：{e}"), 4),
            }
        });
    }

    fn pick_send_files(&self, folder: bool) {
        let dialog = gtk::FileDialog::new();
        dialog.set_title(if folder {
            "发送文件夹到对方电脑"
        } else {
            "发送文件到对方电脑"
        });
        let weak = self.weak_self.borrow().clone();
        let parent = self.window.clone();
        if folder {
            dialog.select_folder(Some(&parent), None::<&gio::Cancellable>, move |res| {
                let Some(inner) = weak.upgrade() else { return };
                match res {
                    Ok(file) => {
                        if let Some(path) = file.path() {
                            inner.send_files(vec![path]);
                        }
                    }
                    Err(e) if e.matches(gtk::gio::IOErrorEnum::Cancelled) => {}
                    Err(e) => inner.set_toast(format!("选择文件夹失败：{e}"), 4),
                }
            });
        } else {
            dialog.open_multiple(Some(&parent), None::<&gio::Cancellable>, move |res| {
                let Some(inner) = weak.upgrade() else { return };
                match res {
                    Ok(list) => {
                        let mut paths = Vec::new();
                        for i in 0..list.n_items() {
                            if let Some(f) =
                                list.item(i).and_then(|o| o.downcast::<gio::File>().ok())
                            {
                                if let Some(p) = f.path() {
                                    paths.push(p);
                                }
                            }
                        }
                        inner.send_files(paths);
                    }
                    Err(e) if e.matches(gtk::gio::IOErrorEnum::Cancelled) => {}
                    Err(e) => inner.set_toast(format!("选择文件失败：{e}"), 4),
                }
            });
        }
    }

    fn open_browse(&self) {
        if !self.info.file_browse {
            self.set_toast("对方的 uulan 版本较旧，不能浏览它的文件；请先更新对方，或在对方电脑上复制文件后用「接收对方复制的文件」", 6);
            return;
        }
        if self.browse.borrow().is_some() {
            return;
        }
        let start = self.browse_path.borrow().clone();
        let weak = self.weak_self.borrow().clone();
        let on_close: Rc<dyn Fn()> = Rc::new(move || {
            if let Some(inner) = weak.upgrade() {
                let _ = inner.browse.borrow_mut().take();
            }
        });
        let b = BrowseWindow::open(
            &self.window,
            &self.info.host_name,
            self.files.clone(),
            &start,
            on_close,
        );
        *self.browse.borrow_mut() = Some(b);
    }

    fn toggle_fullscreen(&self) {
        let on = !self.fullscreen.get();
        self.fullscreen.set(on);
        {
            let before = self.settings.borrow().clone();
            let mut s = before.clone();
            s.fullscreen = on;
            *self.settings.borrow_mut() = s.clone();
            self.save_settings(&before, &s);
        }
        if on {
            self.window.fullscreen();
            self.headerbar.set_visible(false);
            self.show_fab(true, 4);
        } else {
            self.window.unfullscreen();
            self.headerbar.set_visible(true);
            self.show_fab(false, 0);
            self.fab.button.set_visible(false);
            self.fab.lip.set_visible(false);
        }
        self.update_toolbar();
        self.update_stats_panel();
    }

    fn toggle_game(&self) {
        if !self.game.get() {
            if !self.info.cursor_in_video {
                // Game mode needs the host to draw its pointer; the stream restarts with that.
                let mut req = self.req.borrow().clone();
                req.settings = self.settings.borrow().clone();
                req.native = None;
                req.host_os = Some(self.info.host_os);
                self.request_reconnect(req, true);
                return;
            }
            self.game.set(true);
            self.start_pointer_lock();
            self.set_toast("游戏模式已开启：鼠标已锁定，按 Ctrl+Alt+Shift+G 退出", 4);
        } else {
            self.game.set(false);
            self.stop_pointer_lock();
            if !self.settings.borrow().cursor_in_video && self.info.cursor_in_video {
                // The host was drawing its pointer only because of game mode. Restart without
                // it, so the local cursor is visible again.
                let mut req = self.req.borrow().clone();
                req.settings = self.settings.borrow().clone();
                req.native = None;
                req.host_os = Some(self.info.host_os);
                self.request_reconnect(req, false);
                return;
            }
            self.set_toast("游戏模式已关闭", 2);
        }
        self.last_ptr.set(None);
        self.update_cursor();
        self.update_toolbar();
        self.update_stats_panel();
    }
}

impl Inner {
    fn on_key(
        &self,
        _keyval: gdk::Key,
        keycode: u32,
        _state: gdk::ModifierType,
        down: bool,
    ) -> glib::Propagation {
        self.key_sc(keycode_from_gtk(keycode), down)
    }

    /// One physical key event, in PC Set-1 scancodes after the platform mapping (GTK key code or
    /// evdev capture). Handles local hotkeys, legacy file-paste interception and forwarding.
    fn key_sc(&self, sc: Option<u16>, down: bool) -> glib::Propagation {
        if down {
            if let Some(sc) = sc {
                // A swallowed key repeats locally without retriggering its hotkey.
                if self.swallowed.borrow().contains(&sc) {
                    return glib::Propagation::Stop;
                }
            }
            if self.info.file_clip && !self.info.file_clip_bidir && self.info.clipboard {
                if let Some(sc) = sc {
                    if let Some(clip) = self.clip.borrow().as_ref() {
                        if let Some((paths, seq)) = clip.local_files_for_paste() {
                            let km = *self.keymap.borrow();
                            let held: Vec<u16> =
                                self.held.borrow().iter().map(|&k| km.map(k)).collect();
                            if files::is_paste_combo(&held, km.map(sc), self.info.host_os) {
                                self.files.send(FileCmd::Paste { paths, key: seq });
                                self.swallowed.borrow_mut().insert(sc);
                                return glib::Propagation::Stop;
                            }
                        }
                    }
                }
            }
            if let Some(sc) = sc {
                let held = self.held.borrow().clone();
                let mods = held.iter().any(|&k| ctrl(k))
                    && held.iter().any(|&k| alt(k))
                    && held.iter().any(|&k| shift(k));
                if mods {
                    if let Some(letter) = hotkey_letter(sc) {
                        if let Some(action) = session_ui::hotkey(letter) {
                            self.swallowed.borrow_mut().insert(sc);
                            match action {
                                Action::Cmd(cmd) => self.exec_cmd(cmd),
                                Action::OpenMenu => {
                                    if self.fullscreen.get() {
                                        self.open_full_menu_for_fab();
                                    } else {
                                        self.open_center_menu();
                                    }
                                }
                            }
                            return glib::Propagation::Stop;
                        }
                    }
                }
                self.held.borrow_mut().insert(sc);
                self.forward_key(sc, true);
            }
            glib::Propagation::Proceed
        } else {
            if let Some(sc) = sc {
                if self.swallowed.borrow_mut().remove(&sc) {
                    return glib::Propagation::Stop;
                }
                self.held.borrow_mut().remove(&sc);
                self.forward_key(sc, false);
            }
            glib::Propagation::Proceed
        }
    }

    fn forward_key(&self, sc: u16, down: bool) {
        if raw_super_to_command(self.info.host_os, *self.keymap.borrow(), sc) {
            self.input.host_key(sc, down);
        } else {
            self.input.key(sc, down);
        }
    }

    fn on_motion(&self, x: f64, y: f64) {
        if self.game.get() {
            if !self.active.get() {
                return;
            }
            // Once the compositor has actually locked the pointer, relative motion comes from
            // the pointer-lock queue (polled in tick); before that GTK motion is the fallback.
            if self.lock_active.get() {
                return;
            }
            if let Some((lx, ly)) = self.last_ptr.get() {
                let size = self.shared.stream_size.load(Relaxed);
                let sw = (size >> 32) as u32;
                let (pw, ph) = (self.picture.width() as f64, self.picture.height() as f64);
                let scale = if pw > 0.0 && sw > 0 {
                    sw as f64 / pw.min(ph * sw as f64 / (size as u32).max(1) as f64)
                } else {
                    1.0
                };
                let dx = ((x - lx) * scale).round() as i32;
                let dy = ((y - ly) * scale).round() as i32;
                if dx != 0 || dy != 0 {
                    self.input.mouse_relative(dx, dy);
                }
            }
            self.last_ptr.set(Some((x, y)));
            return;
        }
        let (nx, ny) = norm_point(&self.shared, &self.picture, x, y);
        self.input.mouse_move(nx, ny);
        self.last_ptr.set(Some((x, y)));
    }

    fn on_button(&self, button: u8, down: bool, x: f64, y: f64) {
        if self.game.get() {
            self.input.mouse_button_here(button, down);
        } else {
            let (nx, ny) = norm_point(&self.shared, &self.picture, x, y);
            self.input.mouse_button(button, down, nx, ny);
        }
    }

    fn on_scroll(&self, dx: f64, dy: f64, rem: &Cell<(f64, f64)>) {
        let mut r = rem.get();
        if let Some((ix, iy, kind)) = scroll_units(dx, dy, &mut r) {
            self.input.scroll(ix, iy, kind);
        }
        rem.set(r);
    }

    fn on_window_motion(&self, x: f64, y: f64) {
        if !self.fullscreen.get() || self.game.get() || !self.settings.borrow().show_toolbar {
            return;
        }
        let (w, h) = (self.overlay.width(), self.overlay.height());
        let (bx, by) = fab_full_pos(self.fab.side.get(), self.fab.pos.get(), w, h);
        let in_button = x >= bx as f64 - 14.0
            && x <= (bx + FAB_BODY) as f64 + 14.0
            && y >= by as f64 - 14.0
            && y <= (by + FAB_BODY) as f64 + 14.0;
        let along = fab_along(self.fab.side.get(), self.fab.pos.get(), w, h);
        let near_edge = match self.fab.side.get() {
            EdgeSide::Top => y <= 30.0 && (x - along as f64).abs() <= 110.0,
            EdgeSide::Bottom => (h as f64 - y) <= 30.0 && (x - along as f64).abs() <= 110.0,
            EdgeSide::Left => x <= 30.0 && (y - along as f64).abs() <= 110.0,
            EdgeSide::Right => (w as f64 - x) <= 30.0 && (y - along as f64).abs() <= 110.0,
        };
        let near = in_button || near_edge;
        self.fab.hot.set(near);
        if near {
            self.fab.out.set(true);
            *self.fab.full_until.borrow_mut() = None;
        } else if self.fab.out.get() && self.fab.full_until.borrow().is_none() {
            *self.fab.full_until.borrow_mut() = Some(Instant::now() + Duration::from_millis(900));
        }
        self.update_fab_layout();
    }

    fn open_center_menu(&self) {
        let buttons = self.toolbar_buttons.borrow();
        if let Some((_, b, _, _)) = buttons.iter().find(|(t, _, _, _)| *t == Tool::Center) {
            self.show_menu(MenuKind::Full, b, Some(gtk::PositionType::Bottom));
        }
    }

    fn open_full_menu_for_fab(&self) {
        self.show_fab(true, 4);
        let pos = match self.fab.side.get() {
            EdgeSide::Top => gtk::PositionType::Bottom,
            EdgeSide::Bottom => gtk::PositionType::Top,
            EdgeSide::Left => gtk::PositionType::Right,
            EdgeSide::Right => gtk::PositionType::Left,
        };
        self.show_menu(MenuKind::Full, &self.fab.button, Some(pos));
    }

    fn show_fab(&self, show: bool, secs: u64) {
        self.fab.out.set(show);
        *self.fab.full_until.borrow_mut() = if show && secs > 0 {
            Some(Instant::now() + Duration::from_secs(secs))
        } else {
            None
        };
        self.update_fab_layout();
    }

    fn update_fab_layout(&self) {
        let visible =
            self.fullscreen.get() && self.settings.borrow().show_toolbar && !self.game.get();
        if !visible {
            self.fab.button.set_visible(false);
            self.fab.lip.set_visible(false);
            return;
        }
        let (w, h) = (self.overlay.width(), self.overlay.height());
        if self.fab.drag.get().is_some() {
            if let Some((x, y)) = self.fab.drag_free.get() {
                place_start(
                    &self.fab.button,
                    x.clamp(0, (w - FAB_BODY).max(0)),
                    y.clamp(0, (h - FAB_BODY).max(0)),
                );
                self.fab.button.set_size_request(FAB_BODY, FAB_BODY);
                self.fab.button.set_visible(true);
                self.fab.lip.set_visible(false);
            }
            return;
        }
        if self.fab.out.get() {
            let (bx, by) = fab_full_pos(self.fab.side.get(), self.fab.pos.get(), w, h);
            self.fab.button.set_size_request(FAB_BODY, FAB_BODY);
            place_start(&self.fab.button, bx, by);
            self.fab.button.set_visible(true);
            self.fab.lip.set_visible(false);
        } else {
            let along = fab_along(self.fab.side.get(), self.fab.pos.get(), w, h);
            let (lw, lh, x, y) = match self.fab.side.get() {
                EdgeSide::Top => (FAB_BODY, FAB_LIP, along, 0),
                EdgeSide::Bottom => (FAB_BODY, FAB_LIP, along, h - FAB_LIP),
                EdgeSide::Left => (FAB_LIP, FAB_BODY, 0, along),
                EdgeSide::Right => (FAB_LIP, FAB_BODY, w - FAB_LIP, along),
            };
            self.fab.lip.set_size_request(lw, lh);
            place_start(&self.fab.lip, x, y);
            self.fab.lip.set_visible(true);
            self.fab.button.set_visible(false);
        }
    }

    fn position_fab(&self) {
        self.update_fab_layout();
    }

    fn set_shortcut_inhibit(&self, on: bool) {
        if self.inhibit_active.get() == on {
            return;
        }
        let Some(surface) = self.window.native().and_then(|n| n.surface()) else {
            return;
        };
        let Ok(toplevel) = surface.downcast::<gdk::Toplevel>() else {
            return;
        };
        if on {
            toplevel.inhibit_system_shortcuts(None::<&gdk::Event>);
        } else {
            toplevel.restore_system_shortcuts();
        }
        self.inhibit_active.set(on);
    }

    fn update_cursor(&self) {
        let hidden = self.info.cursor_in_video || self.game.get();
        let size = self.shared.stream_size.load(Relaxed);
        let (sw, sh) = ((size >> 32) as f64, size as f64);
        let (pw, ph) = (self.picture.width() as f64, self.picture.height() as f64);
        let content_w = if sw > 0.0 && sh > 0.0 && pw > 0.0 && ph > 0.0 {
            sw * (pw / sw).min(ph / sh)
        } else {
            0.0
        };
        let set = *self.shared.cursor_set.lock().unwrap();
        let version = self.shared.shape_version.load(Relaxed);
        let shape = set.and_then(|id| self.shared.shapes.lock().unwrap().get(&id).cloned());
        let (tw, th) = match (&shape, set) {
            (Some(sh), _) if content_w > 0.0 => {
                let base = if sh.display_w > 0 {
                    sh.display_w as f64
                } else {
                    sw.max(1.0)
                };
                let tw = (sh.w as f64 * content_w / base).round().clamp(1.0, 256.0) as i32;
                let th = (sh.h as f64 * content_w / base).round().clamp(1.0, 256.0) as i32;
                (tw, th)
            }
            _ => (0, 0),
        };
        let key = (
            set,
            if hidden { 0 } else { version }.max(if hidden { 0 } else { 0 }),
            hidden,
            tw,
            th,
        );
        let mut applied = self.cursor_applied.borrow_mut();
        if *applied == key {
            return;
        }
        *applied = key;
        drop(applied);
        if hidden {
            if self.hidden_cursor.borrow().is_none() {
                let bytes = glib::Bytes::from_owned(vec![0u8; 4]);
                let tex: gdk::Texture =
                    gdk::MemoryTexture::new(1, 1, gdk::MemoryFormat::B8g8r8a8, &bytes, 4).upcast();
                let cur = gdk::Cursor::from_texture(&tex, 0, 0, None::<&gdk::Cursor>);
                *self.hidden_cursor.borrow_mut() = Some(cur);
            }
            if let Some(cur) = self.hidden_cursor.borrow().as_ref() {
                self.picture.set_cursor(Some(cur));
            }
            return;
        }
        match (set, shape) {
            (Some(id), Some(sh)) if tw > 0 && th > 0 => {
                let cache_key = (id, tw, th);
                let cur = {
                    let mut cache = self.cursor_cache.borrow_mut();
                    if let Some(c) = cache.get(&cache_key) {
                        c.clone()
                    } else {
                        if cache.len() > 128 {
                            cache.clear();
                        }
                        let bgra =
                            scale_bgra(&sh.bgra, sh.w as u32, sh.h as u32, tw as u32, th as u32);
                        let bytes = glib::Bytes::from_owned(bgra);
                        let tex = gdk::MemoryTexture::new(
                            tw,
                            th,
                            gdk::MemoryFormat::B8g8r8a8,
                            &bytes,
                            tw as usize * 4,
                        );
                        let hx = (sh.hot_x as f64 * tw as f64 / sh.w.max(1) as f64).round() as i32;
                        let hy = (sh.hot_y as f64 * th as f64 / sh.h.max(1) as f64).round() as i32;
                        let c = gdk::Cursor::from_texture(&tex, hx, hy, None::<&gdk::Cursor>);
                        cache.insert(cache_key, c.clone());
                        c
                    }
                };
                self.picture.set_cursor(Some(&cur));
            }
            _ => {
                if self.default_cursor.borrow().is_none() {
                    let cur = default_arrow_cursor();
                    *self.default_cursor.borrow_mut() = Some(cur);
                }
                if let Some(cur) = self.default_cursor.borrow().as_ref() {
                    self.picture.set_cursor(Some(cur));
                }
            }
        }
    }

    fn update_stats_panel(&self) {
        let show = self.settings.borrow().show_stats;
        self.stats_panel
            .set_visible(show && self.fullscreen.get() && !self.game.get());
        self.stats_label
            .set_visible(show && !self.fullscreen.get() && self.last_width_cls.get() == 0);
    }

    fn update_stats(&self, snap: &StatsSnapshot) {
        let size = self.shared.stream_size.load(Relaxed);
        let (w, h) = ((size >> 32) as u32, size as u32);
        let codec = session_ui::codec_name(self.info.hevc, self.chroma_444.get(), false);
        let target = self.stats.target_fps.load(Relaxed);
        let asked = self.settings.borrow().fps as u32;
        let target_fps = if target > 0 && target != asked {
            Some(target)
        } else {
            None
        };
        let mbps = snap.bytes as f64 * 8.0 / 1e6;
        let view = StatsView {
            elapsed_s: self.session_start.elapsed().as_secs(),
            width: w,
            height: h,
            codec: codec.clone(),
            fps: snap.rendered,
            target_fps,
            mbps,
            latency_ms: (snap.latency_avg_ms > 0.0).then_some(snap.latency_avg_ms),
            rtt_ms: snap.rtt_ms,
            loss: snap.loss,
        };
        let rows = view.rows();
        for (i, (n, v)) in self.stats_rows.borrow().iter().enumerate() {
            if let Some((name, value)) = rows.get(i) {
                n.set_text(name);
                v.set_text(value);
                n.set_visible(true);
                v.set_visible(true);
            } else {
                n.set_visible(false);
                v.set_visible(false);
            }
        }
        self.stats_label.set_text(&format!(
            "{}×{} {} · {} fps · 延迟 {:.0} ms · {:.1} Mbit/s",
            w, h, codec, snap.rendered, snap.latency_avg_ms, mbps
        ));
    }

    fn refresh_overlay(&self) {
        let text = if self.shared.secure.load(Relaxed) {
            Some(SECURE_DESKTOP_NOTICE.to_string())
        } else if let Some(app) = self.shared.input_blocked.lock().unwrap().clone() {
            Some(input_blocked_notice(&app))
        } else if !self.shared.has_frame.load(Relaxed) {
            Some("正在接收画面…".to_string())
        } else {
            None
        };
        match text {
            Some(t) => {
                if self.message.text() != t {
                    self.message.set_text(&t);
                }
                self.message.set_visible(true);
            }
            None => self.message.set_visible(false),
        }
        let mut n = self.notice.borrow_mut();
        match n.as_ref() {
            Some((t, until)) if Instant::now() < *until => {
                self.toast.set_text(t);
                self.toast.set_visible(true);
            }
            Some(_) => {
                self.toast.set_visible(false);
                *n = None;
            }
            None => self.toast.set_visible(false),
        }
    }

    fn update_transfer_bar(&self) {
        let rows = self.transfers.borrow().rows();
        let sig: String = rows
            .iter()
            .map(|r| {
                format!(
                    "{}|{}|{}|{}|{}",
                    r.dir == Dir::Send,
                    r.title,
                    r.detail,
                    r.fraction.unwrap_or(-1.0),
                    r.cancelling
                )
            })
            .collect();
        let mut old = self.transfer_sig.borrow_mut();
        if *old == sig {
            return;
        }
        *old = sig;
        while let Some(c) = self.transfer_content.first_child() {
            self.transfer_content.remove(&c);
        }
        if rows.is_empty() {
            self.transfer_panel.set_visible(false);
            return;
        }
        let weak = self.weak_self.borrow().clone();
        for row in rows {
            let line = gtk::Box::new(gtk::Orientation::Horizontal, 8);
            let title = gtk::Label::new(Some(&row.title));
            title.add_css_class("transfer-title");
            title.set_xalign(0.0);
            title.set_hexpand(true);
            let cancel = gtk::Button::with_label(if row.cancelling {
                "正在取消…"
            } else {
                "取消"
            });
            cancel.add_css_class("flat");
            cancel.set_sensitive(!row.cancelling);
            let dir = row.dir;
            let weak2 = weak.clone();
            cancel.connect_clicked(move |_| {
                if let Some(inner) = weak2.upgrade() {
                    inner.files.send(FileCmd::Cancel(dir));
                    inner.transfers.borrow_mut().set_cancelling(dir);
                    inner.update_transfer_bar();
                }
            });
            line.append(&title);
            line.append(&cancel);
            self.transfer_content.append(&line);
            let bar = gtk::ProgressBar::new();
            if let Some(f) = row.fraction {
                bar.set_fraction(f.clamp(0.0, 1.0) as f64);
                bar.set_show_text(false);
            } else {
                bar.set_fraction(0.0);
                bar.set_show_text(false);
                bar.add_css_class("pulse");
            }
            self.transfer_content.append(&bar);
            let detail = gtk::Label::new(Some(&row.detail));
            detail.add_css_class("transfer-detail");
            detail.set_xalign(0.0);
            self.transfer_content.append(&detail);
        }
        self.transfer_panel.set_visible(true);
    }

    fn tick(&self) -> Option<SessionEndKind> {
        if let Some(msg) = self.shared.end.lock().unwrap().take() {
            return Some(SessionEndKind::Disconnected(msg));
        }
        self.set_shortcut_inhibit(self.active.get() && self.menu_open.get() == 0);
        self.update_cursor();
        let toast_top = if self.fullscreen.get() && self.settings.borrow().show_toolbar {
            54
        } else {
            16
        };
        if self.toast.margin_top() != toast_top {
            self.toast.set_margin_top(toast_top);
        }

        if let Some(frame) = self.shared.latest.lock().unwrap().take() {
            match frame {
                DecodedFrame::Dmabuf(dm) => {
                    let (w, h) = (dm.width, dm.height);
                    self.shared
                        .stream_size
                        .store(((w as u64) << 32) | h as u64, Relaxed);
                    let cap = dm.capture_us;
                    let supported = gdk::Display::default()
                        .map(|d| d.dmabuf_formats().contains(dm.fourcc, dm.modifier))
                        .unwrap_or(false);
                    if !supported {
                        eprintln!(
                            "dmabuf format {:#x}/mod {:#x} not supported; using CPU conversion",
                            dm.fourcc, dm.modifier
                        );
                        self.shared.dmabuf_disabled.store(true, Relaxed);
                        drop(dm);
                    } else {
                        let (ptr, fourcc, modifier, n, fds, strides, offsets, w, h, _cap) =
                            dm.into_parts();
                        let mut b = gdk::DmabufTextureBuilder::new()
                            .set_display(&gdk::Display::default().unwrap())
                            .set_width(w)
                            .set_height(h)
                            .set_fourcc(fourcc)
                            .set_modifier(modifier)
                            .set_n_planes(n as u32);
                        for i in 0..n {
                            b = b
                                .set_stride(i as u32, strides[i])
                                .set_offset(i as u32, offsets[i]);
                            b = unsafe { b.set_fd(i as u32, fds[i]) };
                        }
                        let t0 = now_us();
                        let res = unsafe {
                            b.build_with_release_func(move || {
                                crate::avdec::release_dmabuf_raw(ptr, fds, n);
                            })
                        };
                        match res {
                            Ok(tex) => {
                                self.picture.set_paintable(Some(&tex));
                                let t1 = now_us();
                                self.stats.record_present(t1.saturating_sub(t0));
                                if let Some(cap) = cap {
                                    self.stats.record_end_to_end(t1.saturating_sub(cap));
                                }
                                self.stats.record_rendered();
                            }
                            Err(e) => {
                                eprintln!("dmabuf texture failed: {e}; using CPU conversion");
                                self.shared.dmabuf_disabled.store(true, Relaxed);
                            }
                        }
                    }
                }
                DecodedFrame::Cpu(d) => {
                    self.shared
                        .stream_size
                        .store(((d.w as u64) << 32) | d.h as u64, Relaxed);
                    let t0 = now_us();
                    let bytes = glib::Bytes::from_owned(d.bgra);
                    let tex = gdk::MemoryTexture::new(
                        d.w as i32,
                        d.h as i32,
                        gdk::MemoryFormat::B8g8r8a8,
                        &bytes,
                        d.w as usize * 4,
                    );
                    self.picture.set_paintable(Some(&tex));
                    let t1 = now_us();
                    self.stats.record_present(t1.saturating_sub(t0));
                    if let Some(cap) = d.capture_us {
                        self.stats.record_end_to_end(t1.saturating_sub(cap));
                    }
                    self.stats.record_rendered();
                }
            }
        }

        let texts = std::mem::take(&mut *self.shared.clipboard_in.lock().unwrap());
        let clips = std::mem::take(&mut *self.shared.clip_events.lock().unwrap());
        if let Some(clip) = self.clip.borrow().as_ref() {
            for t in texts {
                clip.apply_host_text(t);
            }
            for c in clips {
                clip.host_clip(c);
            }
        }

        let notices = std::mem::take(&mut *self.shared.notices.lock().unwrap());
        if let Some(last) = notices.last() {
            self.set_toast(last.clone(), 4);
        }

        let privacy_events = std::mem::take(&mut *self.shared.privacy_events.lock().unwrap());
        for (state, why) in privacy_events {
            let (note, reask) = self.privacy.borrow_mut().on_state(state, &why);
            if let Some(note) = note {
                self.set_toast(note, 5);
            }
            if let Some(mode) = reask {
                let screen = self.privacy.borrow().screen;
                self.input.privacy(mode, screen);
            }
        }
        if self.info.caps & proto::CAP_PRIVACY_COVER == 0
            && self.info.caps & proto::CAP_PRIVACY_DISPLAYS_OFF == 0
        {
            // no privacy support: nothing to update
        }

        let chroma = self.shared.chroma.swap(-1, Relaxed);
        if chroma >= 0 {
            let on = chroma == 1;
            if on != self.chroma_444.get() {
                self.chroma_444.set(on);
                self.set_toast(
                    if on {
                        "画面已切换到 4:4:4 色彩采样"
                    } else {
                        "画面已切换到 4:2:0 色彩采样"
                    },
                    3,
                );
            }
        }

        loop {
            match self.files.results.try_recv() {
                Ok(FileResult::Listing { req, path, result }) => {
                    if let Ok(list) = &result {
                        *self.browse_path.borrow_mut() = list.dir.clone();
                    }
                    if let Some(b) = self.browse.borrow().as_ref() {
                        b.on_listing(req, path, result);
                    }
                }
                Ok(FileResult::ClipFetched {
                    clip,
                    request,
                    result,
                }) => {
                    if let Some(c) = self.clip.borrow().as_ref() {
                        c.on_fetch_result(clip, request, result);
                    } else if let Ok(paths) = result {
                        let _ = paths;
                    }
                }
                Ok(FileResult::PasteStart(start)) => {
                    use uulan_core::files::PasteStart::*;
                    match start {
                        Sending => self.set_toast("正在发送文件到对方电脑…", 4),
                        Again => self.set_toast("已粘贴到对方电脑", 3),
                        Busy => self.set_toast("这批文件还在发送中，稍后会自动粘贴", 3),
                        Closed => self.set_toast("文件通道已关闭", 4),
                    }
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => break,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => break,
            }
        }

        let file_events = std::mem::take(&mut *self.files.events.lock().unwrap());
        let mut changed = false;
        for e in &file_events {
            if !e.is_progress() {
                if let Some(m) = e.message() {
                    self.set_toast(m, 4);
                }
            }
            if let FileEvent::Done {
                dir: Dir::Recv,
                purpose: Purpose::Save,
                items,
                ..
            } = e
            {
                if !self.fullscreen.get() {
                    if let Some(p) = items.first().and_then(|p| p.parent()) {
                        let _ = Command::new("xdg-open").arg(p).spawn();
                    }
                }
            }
            changed |= self.transfers.borrow_mut().apply(e);
        }
        if changed {
            self.update_transfer_bar();
            self.update_toolbar();
        }

        if self.game.get() {
            let lock = self.pointer_lock.borrow();
            if let Some(l) = lock.as_ref() {
                let (dx, dy, locked) = l.poll();
                self.lock_active.set(locked);
                if dx != 0 || dy != 0 {
                    self.input.mouse_relative(dx, dy);
                }
            }
        }

        self.update_cursor();

        let sf = self.picture.scale_factor().max(1) as u32;
        let pw = self.picture.width().max(0) as u32 * sf;
        let ph = self.picture.height().max(0) as u32 * sf;
        if pw > 0 && ph > 0 && (pw, ph) != self.last_viewport.get() {
            self.last_viewport.set((pw, ph));
            self.input.viewport(pw, ph);
            if !self.ready_sent.get() {
                self.ready_sent.set(true);
                self.stats.video_ready.store(true, Relaxed);
            }
        }

        let width = self.window.width();
        let mode = if width < 760 {
            2
        } else if width < 1050 {
            1
        } else {
            0
        };
        if mode != self.last_width_cls.get() {
            self.update_toolbar();
        }

        if self.last_stats_at.get().elapsed() >= Duration::from_secs(1) {
            self.last_stats_at.set(Instant::now());
            let snap = self.stats.take();
            if std::env::var_os("UULAN_STATS_LOG").is_some() {
                eprintln!(
                    "stats: fps={} frames={} bytes={} target={}kbps/{}fps queue={:.1}ms decode={:.1}ms present={:.1}ms latency={:.1}ms max={:.1}ms rtt={:.1}ms net={:.1}ms loss={:.1}% drop={} kfreq={} nack={}",
                    snap.rendered,
                    snap.frames,
                    snap.bytes,
                    snap.target_kbps,
                    snap.target_fps,
                    snap.queue_avg_ms,
                    snap.decode_avg_ms,
                    snap.present_avg_ms,
                    snap.latency_avg_ms,
                    snap.latency_max_ms,
                    snap.rtt_ms,
                    snap.net_avg_ms,
                    snap.loss,
                    snap.dropped,
                    snap.keyframe_requests,
                    snap.nacks,
                );
            }
            self.update_stats(&snap);
            self.update_stats_panel();
        }

        // Floating button auto-tuck.
        if self.fullscreen.get() {
            let expired = self
                .fab
                .full_until
                .borrow()
                .is_some_and(|t| Instant::now() >= t);
            if expired
                && !self.fab.hot.get()
                && !self.fab.menu_open.get()
                && self.fab.drag.get().is_none()
                && self.fab.out.get()
            {
                self.fab.out.set(false);
                *self.fab.full_until.borrow_mut() = None;
            }
        }
        self.update_fab_layout();
        self.refresh_overlay();
        None
    }

    fn start_pointer_lock(&self) {
        if self.pointer_lock.borrow().is_some() {
            return;
        }
        self.lock_active.set(false);
        if let Some(l) = crate::gui_pointer_lock::PointerLock::start(&self.window) {
            *self.pointer_lock.borrow_mut() = Some(l);
        }
    }

    fn stop_pointer_lock(&self) {
        self.pointer_lock.borrow_mut().take();
        self.lock_active.set(false);
    }

    fn close(&self) {
        if self.closed.replace(true) {
            return;
        }
        self.stop_pointer_lock();
        self.set_shortcut_inhibit(false);
        self.shared.stop.store(true, SeqCst);
        self.audio_stop.store(true, SeqCst);
        if let Some(clip) = self.clip.borrow_mut().take() {
            clip.disconnect();
            clip.shutdown();
        }
        self.files.close();
        if let Some(b) = self.browse.borrow_mut().take() {
            b.close();
        }
        self.closer.borrow_mut().take();
        for t in self.threads.borrow_mut().drain(..) {
            let _ = t.join();
        }
        if !self.timer_running.get() {
            for id in self.timers.borrow_mut().drain(..) {
                id.remove();
            }
        }
    }
}

fn place_start(w: &impl IsA<gtk::Widget>, x: i32, y: i32) {
    w.set_halign(gtk::Align::Start);
    w.set_valign(gtk::Align::Start);
    w.set_margin_start(x);
    w.set_margin_top(y);
    w.set_margin_end(0);
    w.set_margin_bottom(0);
}

fn fab_along(side: EdgeSide, pos: f32, w: i32, h: i32) -> i32 {
    match side {
        EdgeSide::Top | EdgeSide::Bottom => ((pos.clamp(0.0, 1.0) * (w - FAB_BODY).max(0) as f32)
            .round() as i32)
            .clamp(0, (w - FAB_BODY).max(0)),
        EdgeSide::Left | EdgeSide::Right => ((pos.clamp(0.0, 1.0) * (h - FAB_BODY).max(0) as f32)
            .round() as i32)
            .clamp(0, (h - FAB_BODY).max(0)),
    }
}

fn fab_full_pos(side: EdgeSide, pos: f32, w: i32, h: i32) -> (i32, i32) {
    let along = fab_along(side, pos, w, h);
    match side {
        EdgeSide::Top => (along, FAB_GAP),
        EdgeSide::Bottom => (along, (h - FAB_BODY - FAB_GAP).max(FAB_GAP)),
        EdgeSide::Left => (FAB_GAP, along),
        EdgeSide::Right => ((w - FAB_BODY - FAB_GAP).max(FAB_GAP), along),
    }
}

fn fab_button_pos(inner: &Inner) -> (i32, i32) {
    if let Some((x, y)) = inner.fab.drag_free.get() {
        return (x, y);
    }
    fab_full_pos(
        inner.fab.side.get(),
        inner.fab.pos.get(),
        inner.overlay.width(),
        inner.overlay.height(),
    )
}
