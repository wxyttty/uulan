//! Desktop-style popover menus built from `uulan_core::session_ui::Entry` (the same definitions
//! the Windows, Mac and web viewers use): cascading submenus, arrow-key navigation, checks,
//! icons, hotkey hints and disabled reasons.

use gtk::prelude::*;
use gtk4 as gtk;
use std::cell::RefCell;
use std::rc::Rc;
use uulan_core::session_ui::{Cmd, Entry, Icon};

pub type CmdHandler = Rc<dyn Fn(Cmd)>;

fn icon_name(icon: Icon) -> &'static str {
    match icon {
        Icon::Display => "video-display-symbolic",
        Icon::NextDisplay => "media-skip-forward-symbolic",
        Icon::Quality => "image-x-generic-symbolic",
        Icon::Audio => "audio-volume-high-symbolic",
        Icon::Security => "security-high-symbolic",
        Icon::Devices => "input-keyboard-symbolic",
        Icon::Tools => "applications-engineering-symbolic",
        Icon::More => "view-more-symbolic",
        Icon::Fullscreen => "view-fullscreen-symbolic",
        Icon::ExitFullscreen => "view-restore-symbolic",
        Icon::Minimize => "window-minimize-symbolic",
        Icon::Place => "video-display-symbolic",
        Icon::Input => "input-mouse-symbolic",
        Icon::TextSize => "font-x-generic-symbolic",
        Icon::Disconnect => "system-shutdown-symbolic",
    }
}

#[derive(Clone)]
struct Ctx {
    on_cmd: CmdHandler,
    all: Rc<RefCell<Vec<gtk::Popover>>>,
    dark: bool,
}

impl Ctx {
    fn close_all(&self) {
        let list = std::mem::take(&mut *self.all.borrow_mut());
        for p in list {
            p.popdown();
        }
    }
}

struct MenuList {
    buttons: Rc<RefCell<Vec<gtk::Button>>>,
    subs: Rc<RefCell<Vec<Option<Rc<dyn Fn()>>>>>,
}

fn make_popover(
    anchor: &impl IsA<gtk::Widget>,
    position: Option<gtk::PositionType>,
    dark: bool,
) -> (gtk::Popover, gtk::Box) {
    let popover = gtk::Popover::new();
    popover.set_parent(anchor);
    popover.set_has_arrow(false);
    popover.add_css_class("uulan-menu");
    if dark {
        popover.add_css_class("uulan-menu-dark");
    }
    if let Some(pos) = position {
        popover.set_position(pos);
    }
    let scroll = gtk::ScrolledWindow::new();
    scroll.set_policy(gtk::PolicyType::Never, gtk::PolicyType::Automatic);
    scroll.set_propagate_natural_height(true);
    scroll.set_propagate_natural_width(true);
    scroll.set_max_content_height(620);
    scroll.set_max_content_width(620);
    scroll.add_css_class("uulan-menu-scroll");
    let list = gtk::Box::new(gtk::Orientation::Vertical, 1);
    list.add_css_class("uulan-menu-list");
    scroll.set_child(Some(&list));
    popover.set_child(Some(&scroll));
    (popover, list)
}

fn move_focus(btns: &[gtk::Button], from: Option<usize>, dir: i32) {
    let n = btns.len();
    if n == 0 {
        return;
    }
    let sensitive: Vec<usize> = (0..n).filter(|&i| btns[i].is_sensitive()).collect();
    if sensitive.is_empty() {
        return;
    }
    let pos = from.and_then(|f| sensitive.iter().position(|&i| i == f));
    let next = match (pos, dir >= 0) {
        (Some(p), true) => (p + 1) % sensitive.len(),
        (Some(p), false) => (p + sensitive.len() - 1) % sensitive.len(),
        (None, true) => 0,
        (None, false) => sensitive.len() - 1,
    };
    btns[sensitive[next]].grab_focus();
}

fn fill(list: &gtk::Box, entries: &[Entry], ctx: &Ctx, depth: usize) -> MenuList {
    let buttons = Rc::new(RefCell::new(Vec::new()));
    let subs = Rc::new(RefCell::new(Vec::new()));
    for e in entries {
        match e {
            Entry::Header(text) => {
                let l = gtk::Label::new(Some(text));
                l.add_css_class("uulan-menu-header");
                l.set_xalign(0.0);
                list.append(&l);
            }
            Entry::Separator => {
                let sep = gtk::Separator::new(gtk::Orientation::Horizontal);
                sep.add_css_class("uulan-menu-sep");
                list.append(&sep);
            }
            Entry::Item {
                label,
                cmd,
                checked,
                enabled,
                keys,
                icon,
            } => {
                let btn = gtk::Button::new();
                btn.add_css_class("uulan-menu-item");
                btn.set_can_focus(*enabled);
                let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
                let slot = gtk::Box::new(gtk::Orientation::Horizontal, 0);
                slot.set_size_request(22, -1);
                if *checked {
                    slot.append(&gtk::Image::from_icon_name("object-select-symbolic"));
                } else if let Some(ic) = icon {
                    slot.append(&gtk::Image::from_icon_name(icon_name(*ic)));
                }
                row.append(&slot);
                let l = gtk::Label::new(Some(label));
                l.set_xalign(0.0);
                l.set_hexpand(true);
                row.append(&l);
                if let Some(k) = keys {
                    let kl = gtk::Label::new(Some(k));
                    kl.add_css_class("uulan-menu-keys");
                    row.append(&kl);
                }
                btn.set_child(Some(&row));
                btn.set_sensitive(*enabled);
                if matches!(cmd, Some(Cmd::Disconnect)) {
                    btn.add_css_class("uulan-menu-danger");
                }
                if let Some(c) = cmd {
                    let c = *c;
                    let ctx2 = ctx.clone();
                    btn.connect_clicked(move |_| {
                        ctx2.close_all();
                        (ctx2.on_cmd)(c);
                    });
                }
                if *enabled {
                    buttons.borrow_mut().push(btn.clone());
                    subs.borrow_mut().push(None);
                }
                list.append(&btn);
            }
            Entry::Sub { label, icon, items } => {
                let btn = gtk::Button::new();
                btn.add_css_class("uulan-menu-item");
                btn.set_can_focus(true);
                let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
                let slot = gtk::Box::new(gtk::Orientation::Horizontal, 0);
                slot.set_size_request(22, -1);
                if let Some(ic) = icon {
                    slot.append(&gtk::Image::from_icon_name(icon_name(*ic)));
                }
                row.append(&slot);
                let l = gtk::Label::new(Some(label));
                l.set_xalign(0.0);
                l.set_hexpand(true);
                row.append(&l);
                row.append(&gtk::Image::from_icon_name("go-next-symbolic"));
                btn.set_child(Some(&row));

                let ctx2 = ctx.clone();
                let items2 = items.clone();
                let btn2 = btn.clone();
                let open: Rc<dyn Fn()> = Rc::new(move || {
                    // Close submenus at or below this level, never the parents.
                    let mut all = ctx2.all.borrow_mut();
                    while all.len() > depth {
                        if let Some(old) = all.pop() {
                            old.popdown();
                        }
                    }
                    drop(all);
                    let (child, child_list) =
                        make_popover(&btn2, Some(gtk::PositionType::Right), ctx2.dark);
                    let ml = fill(&child_list, &items2, &ctx2, depth + 1);
                    attach_keys(
                        &child_list,
                        &child,
                        ml.buttons.clone(),
                        ml.subs.clone(),
                        Some(btn2.clone()),
                    );
                    connect_cleanup(&child, &ctx2);
                    ctx2.all.borrow_mut().push(child.clone());
                    child.popup();
                    let first = ml.buttons.borrow().first().cloned();
                    if let Some(b) = first {
                        let b2 = b.clone();
                        child.connect_map(move |_| {
                            b2.grab_focus();
                        });
                        gtk::glib::timeout_add_local_once(
                            std::time::Duration::from_millis(120),
                            move || {
                                b.grab_focus();
                            },
                        );
                    }
                });
                let open2 = open.clone();
                btn.connect_clicked(move |_| open2());
                buttons.borrow_mut().push(btn.clone());
                subs.borrow_mut().push(Some(open));
                list.append(&btn);
            }
        }
    }
    MenuList { buttons, subs }
}

fn attach_keys(
    list: &gtk::Box,
    pop: &gtk::Popover,
    buttons: Rc<RefCell<Vec<gtk::Button>>>,
    subs: Rc<RefCell<Vec<Option<Rc<dyn Fn()>>>>>,
    parent_trigger: Option<gtk::Button>,
) {
    let key = gtk::EventControllerKey::new();
    key.set_propagation_phase(gtk::PropagationPhase::Capture);
    let pop2 = pop.clone();
    key.connect_key_pressed(move |_, keyval, _, _| {
        use gtk::gdk::Key;
        let btns = buttons.borrow();
        let cur = btns.iter().position(|b| b.has_focus());
        match keyval {
            Key::Down | Key::KP_Down => {
                move_focus(&btns, cur, 1);
                gtk::glib::Propagation::Stop
            }
            Key::Up | Key::KP_Up => {
                move_focus(&btns, cur, -1);
                gtk::glib::Propagation::Stop
            }
            Key::Right | Key::KP_Right => {
                if let Some(Some(open)) = cur.and_then(|i| subs.borrow().get(i).cloned()) {
                    drop(btns);
                    open();
                }
                gtk::glib::Propagation::Stop
            }
            Key::Left | Key::KP_Left => {
                if let Some(t) = &parent_trigger {
                    pop2.popdown();
                    t.grab_focus();
                }
                gtk::glib::Propagation::Stop
            }
            Key::Escape => {
                pop2.popdown();
                if let Some(t) = &parent_trigger {
                    t.grab_focus();
                }
                gtk::glib::Propagation::Stop
            }
            _ => gtk::glib::Propagation::Proceed,
        }
    });
    list.add_controller(key);
}

fn connect_cleanup(pop: &gtk::Popover, ctx: &Ctx) {
    let p = pop.clone();
    let all = ctx.all.clone();
    pop.connect_closed(move |_| {
        // Closing a menu also closes any submenus it opened.
        let children: Vec<gtk::Popover> = {
            let mut v = all.borrow_mut();
            if let Some(pos) = v.iter().position(|x| x == &p) {
                let rest = v.split_off(pos + 1);
                v.pop();
                rest
            } else {
                Vec::new()
            }
        };
        for c in children {
            c.popdown();
        }
        p.unparent();
    });
}

/// Opens a cascading menu at `anchor`. The title parameter is unused (desktop menus have no
/// title row); it stays for the shared call site.
pub fn popup(
    anchor: &impl IsA<gtk::Widget>,
    _title: &str,
    entries: Vec<Entry>,
    on_cmd: CmdHandler,
    position: Option<gtk::PositionType>,
    dark: bool,
) -> gtk::Popover {
    let ctx = Ctx {
        on_cmd,
        all: Rc::new(RefCell::new(Vec::new())),
        dark,
    };
    let (popover, list) = make_popover(anchor, position, dark);
    let ml = fill(&list, &entries, &ctx, 1);
    attach_keys(&list, &popover, ml.buttons.clone(), ml.subs.clone(), None);
    connect_cleanup(&popover, &ctx);
    ctx.all.borrow_mut().push(popover.clone());
    popover.popup();
    let first = ml.buttons.borrow().first().cloned();
    if let Some(b) = first {
        let b2 = b.clone();
        popover.connect_map(move |_| {
            b2.grab_focus();
        });
        gtk::glib::timeout_add_local_once(std::time::Duration::from_millis(120), move || {
            b.grab_focus();
        });
    }
    popover
}

/// Session UI is defined once in `uulan_core::session_ui`. The Linux viewer is Windows-style for
/// keys and shortcuts but does not compose region updates; `Viewer::Web { regions: false }` gives
/// that, with the desktop-specific adjustments below: Minimize is a real window action, there is
/// no mobile-style "发送组合键" picker (focused key capture sends every key, including system
/// combos), and some labels mention pages that differ here.
pub fn fixup(entries: Vec<Entry>) -> Vec<Entry> {
    let mut entries: Vec<Entry> = entries
        .into_iter()
        .filter(|e| !matches!(e, Entry::Sub { label, .. } if label == "发送组合键"))
        .map(|e| match e {
            Entry::Sub { label, icon, items } => Entry::Sub {
                label,
                icon,
                items: fixup(items),
            },
            Entry::Item {
                mut label,
                cmd,
                checked,
                enabled,
                keys,
                icon,
            } => {
                label = label
                    .replace("主窗口「设备」页", "设备页")
                    .replace("在设置页修改", "在设备页修改");
                if label.contains("局部更新") && label.contains("浏览器的显卡接口不够用")
                {
                    label =
                        label.replace("这个浏览器的显卡接口不够用", "Linux 查看端暂不支持局部更新");
                }
                Entry::Item {
                    label,
                    cmd,
                    checked,
                    enabled,
                    keys,
                    icon,
                }
            }
            other => other,
        })
        .collect();

    // Only the full menu (控制中心) has 断开连接 at its root; give it the Minimize row too.
    if entries.iter().any(|e| {
        matches!(
            e,
            Entry::Item {
                cmd: Some(Cmd::Disconnect),
                ..
            }
        )
    }) && !entries.iter().any(|e| {
        matches!(
            e,
            Entry::Item {
                cmd: Some(Cmd::Minimize),
                ..
            }
        )
    }) {
        let min = Entry::Item {
            label: "最小化".to_string(),
            cmd: Some(Cmd::Minimize),
            checked: false,
            enabled: true,
            keys: Some("Ctrl+Alt+Shift+M".to_string()),
            icon: Some(Icon::Minimize),
        };
        if let Some(i) = entries.iter().position(|e| {
            matches!(
                e,
                Entry::Item {
                    cmd: Some(Cmd::Disconnect),
                    ..
                }
            )
        }) {
            entries.insert(i, min);
        }
    }
    entries
}
