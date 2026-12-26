//! "从对方下载" file browser window: lists a host folder through `FileLink::list_dir` and
//! sends the picked files/folders back with `FileLink::download`.

use crate::gui_files::{FileCmd, Files};
use gtk::prelude::*;
use gtk::{gio, glib};
use gtk4 as gtk;
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use uulan_core::files::{self, DirEntry, DirList, EntryKind};

#[derive(Clone)]
struct RowData {
    entry: DirEntry,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SortCol {
    Name,
    Modified,
    Size,
}

struct BrowseInner {
    window: gtk::Window,
    files: Rc<Files>,
    store: gio::ListStore,
    selection: gtk::MultiSelection,
    path_entry: gtk::Entry,
    status: gtk::Label,
    up_btn: gtk::Button,
    download_btn: gtk::Button,
    current: RefCell<DirList>,
    rows: RefCell<Vec<DirEntry>>,
    req: Cell<u64>,
    sort_col: Cell<SortCol>,
    sort_asc: Cell<bool>,
    loading: Cell<bool>,
    closed: Cell<bool>,
    on_close: Rc<dyn Fn()>,
}

pub struct BrowseWindow {
    inner: Rc<BrowseInner>,
}

impl BrowseWindow {
    pub fn open(
        parent: &impl IsA<gtk::Window>,
        host_name: &str,
        files: Rc<Files>,
        start_path: &str,
        on_close: Rc<dyn Fn()>,
    ) -> BrowseWindow {
        let title = format!("从「{host_name}」下载");
        let window = gtk::Window::builder()
            .title(&title)
            .transient_for(parent)
            .default_width(900)
            .default_height(600)
            .build();
        let hb = gtk::HeaderBar::new();
        hb.set_title_widget(Some(&gtk::Label::new(Some(&title))));
        window.set_titlebar(Some(&hb));
        window.add_css_class("browse-window");

        let root = gtk::Box::new(gtk::Orientation::Vertical, 8);
        root.set_margin_top(10);
        root.set_margin_bottom(10);
        root.set_margin_start(12);
        root.set_margin_end(12);

        let top = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        let up_btn = gtk::Button::with_label("上一级");
        let refresh_btn = gtk::Button::with_label("刷新");
        let path_entry = gtk::Entry::new();
        path_entry.set_hexpand(true);
        path_entry.set_placeholder_text(Some("对方电脑上的路径，回车前往"));
        top.append(&up_btn);
        top.append(&refresh_btn);
        top.append(&path_entry);
        root.append(&top);

        // Column headers (clickable to sort).
        let headers = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        for (label, _col, expand) in [
            ("名称", SortCol::Name, true),
            ("修改日期", SortCol::Modified, false),
            ("大小", SortCol::Size, false),
        ] {
            let b = gtk::Button::with_label(label);
            b.add_css_class("flat");
            b.set_hexpand(expand);
            if !expand {
                b.set_size_request(150, -1);
            }
            headers.append(&b);
        }
        root.append(&headers);

        let store = gio::ListStore::new::<glib::BoxedAnyObject>();
        let selection = gtk::MultiSelection::new(Some(store.clone()));
        let factory = gtk::SignalListItemFactory::new();
        factory.connect_setup(|_, item| {
            let item = item.downcast_ref::<gtk::ListItem>().unwrap();
            let row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
            let icon = gtk::Image::new();
            let name = gtk::Label::new(None);
            name.set_xalign(0.0);
            name.set_hexpand(true);
            name.set_ellipsize(gtk::pango::EllipsizeMode::End);
            let modified = gtk::Label::new(None);
            modified.set_size_request(140, -1);
            modified.set_xalign(0.0);
            modified.add_css_class("dim");
            let size = gtk::Label::new(None);
            size.set_size_request(100, -1);
            size.set_xalign(1.0);
            size.add_css_class("dim");
            row.append(&icon);
            row.append(&name);
            row.append(&modified);
            row.append(&size);
            item.set_child(Some(&row));
        });
        factory.connect_bind(|_, item| {
            let item = item.downcast_ref::<gtk::ListItem>().unwrap();
            let Some(child) = item.child() else { return };
            let row = child.downcast::<gtk::Box>().unwrap();
            let Some(obj) = item.item() else { return };
            let Some(wrapped) = obj.downcast_ref::<glib::BoxedAnyObject>() else {
                return;
            };
            let data = wrapped.borrow::<RowData>();
            let icon = row
                .first_child()
                .and_then(|w| w.downcast::<gtk::Image>().ok());
            let name = icon
                .as_ref()
                .and_then(|i| i.next_sibling())
                .and_then(|w| w.downcast::<gtk::Label>().ok());
            let modified = name
                .as_ref()
                .and_then(|n| n.next_sibling())
                .and_then(|w| w.downcast::<gtk::Label>().ok());
            let size = modified
                .as_ref()
                .and_then(|m| m.next_sibling())
                .and_then(|w| w.downcast::<gtk::Label>().ok());
            if let Some(i) = icon {
                let icon_name = match data.entry.kind {
                    EntryKind::Folder | EntryKind::Place | EntryKind::Drive => "folder-symbolic",
                    EntryKind::File => "text-x-generic-symbolic",
                };
                i.set_icon_name(Some(icon_name));
            }
            if let Some(l) = name {
                l.set_text(&data.entry.name);
            }
            if let Some(l) = modified {
                l.set_text(&fmt_time(data.entry.modified_ms));
            }
            if let Some(l) = size {
                let text = if data.entry.kind == EntryKind::File {
                    files::size(data.entry.size)
                } else {
                    String::new()
                };
                l.set_text(&text);
            }
        });
        let list = gtk::ListView::new(Some(selection.clone()), Some(factory));
        list.set_vexpand(true);
        let scroll = gtk::ScrolledWindow::new();
        scroll.set_child(Some(&list));
        scroll.set_vexpand(true);
        root.append(&scroll);

        let bottom = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        let status = gtk::Label::new(Some("正在读取…"));
        status.set_xalign(0.0);
        status.set_hexpand(true);
        status.set_ellipsize(gtk::pango::EllipsizeMode::End);
        let close_btn = gtk::Button::with_label("关闭");
        let download_btn = gtk::Button::with_label("下载到本机");
        download_btn.add_css_class("primary-btn");
        bottom.append(&status);
        bottom.append(&close_btn);
        bottom.append(&download_btn);
        root.append(&bottom);
        window.set_child(Some(&root));

        let inner = Rc::new(BrowseInner {
            window: window.clone(),
            files,
            store,
            selection: selection.clone(),
            path_entry: path_entry.clone(),
            status,
            up_btn: up_btn.clone(),
            download_btn: download_btn.clone(),
            current: RefCell::new(DirList::default()),
            rows: RefCell::new(Vec::new()),
            req: Cell::new(0),
            sort_col: Cell::new(SortCol::Name),
            sort_asc: Cell::new(true),
            loading: Cell::new(false),
            closed: Cell::new(false),
            on_close,
        });

        // Sort header buttons (header children order: 名称, 修改日期, 大小).
        let mut hb_child = headers.first_child();
        for col in [SortCol::Name, SortCol::Modified, SortCol::Size] {
            if let Some(w) = hb_child.take() {
                if let Ok(b) = w.clone().downcast::<gtk::Button>() {
                    let inner2 = inner.clone();
                    b.connect_clicked(move |_| inner2.toggle_sort(col));
                }
                hb_child = w.next_sibling();
            }
        }
        {
            let inner2 = inner.clone();
            up_btn.connect_clicked(move |_| inner2.go_up());
        }
        {
            let inner2 = inner.clone();
            refresh_btn.connect_clicked(move |_| inner2.reload());
        }
        {
            let inner2 = inner.clone();
            path_entry.connect_activate(move |e| inner2.go_path(e.text().trim()));
        }
        {
            let inner2 = inner.clone();
            let list_for_sel = list.clone();
            selection.connect_selection_changed(move |sel, _, _| {
                if !sel.selection().is_empty() {
                    list_for_sel.grab_focus();
                }
                inner2.update_status();
            });
        }
        {
            let inner2 = inner.clone();
            list.connect_activate(move |_, pos| inner2.activate(pos));
        }
        {
            let inner2 = inner.clone();
            download_btn.connect_clicked(move |_| inner2.download_selected());
        }
        {
            let inner2 = inner.clone();
            close_btn.connect_clicked(move |_| inner2.close());
        }
        {
            let inner2 = inner.clone();
            window.connect_close_request(move |_| {
                if !inner2.closed.replace(true) {
                    (inner2.on_close)();
                }
                glib::Propagation::Proceed
            });
        }

        let key = gtk::EventControllerKey::new();
        key.set_propagation_phase(gtk::PropagationPhase::Capture);
        {
            let inner2 = inner.clone();
            key.connect_key_pressed(move |_, keyval, _, state| {
                if keyval == gtk::gdk::Key::Escape {
                    inner2.close();
                    return glib::Propagation::Stop;
                }
                if inner2.path_entry.has_focus() {
                    return glib::Propagation::Proceed;
                }
                let ctrl = state.contains(gtk::gdk::ModifierType::CONTROL_MASK);
                match keyval {
                    k if k == gtk::gdk::Key::BackSpace => {
                        inner2.go_up();
                        glib::Propagation::Stop
                    }
                    k if k == gtk::gdk::Key::F5 => {
                        inner2.reload();
                        glib::Propagation::Stop
                    }
                    k if k == gtk::gdk::Key::Return || k == gtk::gdk::Key::KP_Enter => {
                        inner2.enter_pressed();
                        glib::Propagation::Stop
                    }
                    k if ctrl && (k == gtk::gdk::Key::a || k == gtk::gdk::Key::A) => {
                        inner2.selection.select_all();
                        glib::Propagation::Stop
                    }
                    _ => glib::Propagation::Proceed,
                }
            });
        }
        window.add_controller(key);

        window.present();
        inner.load(start_path);
        BrowseWindow { inner }
    }

    pub fn on_listing(&self, req: u64, path: String, result: Result<DirList, String>) {
        self.inner.on_listing(req, path, result);
    }

    pub fn close(&self) {
        self.inner.close();
    }
}

impl BrowseInner {
    fn load(&self, path: &str) {
        let req = self.req.get() + 1;
        self.req.set(req);
        self.loading.set(true);
        self.status.remove_css_class("error");
        self.status.set_text("正在读取…");
        self.download_btn.set_sensitive(false);
        self.files.send(FileCmd::ListDir {
            path: path.to_string(),
            req,
        });
    }

    fn reload(&self) {
        let p = self.current.borrow().dir.clone();
        self.load(&p);
    }

    fn go_up(&self) {
        let cur = self.current.borrow().clone();
        if let Some(p) = cur.parent {
            self.load(&p);
        }
    }

    fn go_path(&self, path: &str) {
        self.load(path.trim());
    }

    fn on_listing(&self, req: u64, path: String, result: Result<DirList, String>) {
        if req != self.req.get() {
            return;
        }
        self.loading.set(false);
        match result {
            Ok(list) => {
                *self.current.borrow_mut() = list.clone();
                self.rows.borrow_mut().clear();
                self.rows.borrow_mut().extend(list.entries.iter().cloned());
                self.sort_and_fill();
                self.path_entry.set_text(&path);
                self.path_entry.set_position(-1);
                self.up_btn.set_sensitive(list.parent.is_some());
                self.update_status();
            }
            Err(e) => {
                self.status.add_css_class("error");
                self.status.set_text(&e);
                self.download_btn.set_sensitive(false);
            }
        }
    }

    fn toggle_sort(&self, col: SortCol) {
        if self.sort_col.get() == col {
            self.sort_asc.set(!self.sort_asc.get());
        } else {
            self.sort_col.set(col);
            self.sort_asc.set(true);
        }
        self.sort_and_fill();
    }

    fn sort_and_fill(&self) {
        let col = self.sort_col.get();
        let asc = self.sort_asc.get();
        let mut rows = self.rows.borrow().clone();
        // The top level (places and volumes) keeps the host's order.
        if !self.current.borrow().dir.is_empty() {
            rows.sort_by(|a, b| {
                let folder = (b.kind != EntryKind::File).cmp(&(a.kind != EntryKind::File));
                if folder != std::cmp::Ordering::Equal {
                    return folder;
                }
                let ord = match col {
                    SortCol::Name => files::natural_cmp(&a.name, &b.name),
                    SortCol::Modified => a.modified_ms.cmp(&b.modified_ms),
                    SortCol::Size => a.size.cmp(&b.size),
                };
                if asc {
                    ord
                } else {
                    ord.reverse()
                }
            });
        }
        self.store.remove_all();
        for e in rows {
            self.store
                .append(&glib::BoxedAnyObject::new(RowData { entry: e }));
        }
        self.selection.unselect_all();
        self.update_status();
    }

    fn selected_entries(&self) -> Vec<DirEntry> {
        let bits = self.selection.selection();
        let model = self.selection.model().unwrap();
        let n = model.n_items();
        let mut out = Vec::new();
        for i in 0..n {
            if bits.contains(i) {
                if let Some(obj) = model.item(i) {
                    if let Some(w) = obj.downcast_ref::<glib::BoxedAnyObject>() {
                        let d = w.borrow::<RowData>();
                        out.push(d.entry.clone());
                    }
                }
            }
        }
        out
    }

    fn update_status(&self) {
        if self.loading.get() {
            return;
        }
        if self.status.has_css_class("error") {
            return;
        }
        let entries = self.rows.borrow();
        let sel = self.selected_entries();
        let total: u64 = sel
            .iter()
            .filter(|e| e.kind == EntryKind::File)
            .map(|e| e.size)
            .sum();
        self.download_btn.set_sensitive(!sel.is_empty());
        if sel.is_empty() {
            self.status.set_text(&format!("{} 项", entries.len()));
        } else {
            self.status.set_text(&format!(
                "{} 项，已选 {} 项（{}）",
                entries.len(),
                sel.len(),
                files::size(total)
            ));
        }
    }

    fn activate(&self, pos: u32) {
        let model = self.selection.model().unwrap();
        let Some(obj) = model.item(pos) else { return };
        let Some(w) = obj.downcast_ref::<glib::BoxedAnyObject>() else {
            return;
        };
        let entry = w.borrow::<RowData>().entry.clone();
        if entry.kind.is_folder() {
            self.load(&entry.path);
        } else {
            self.download_paths(vec![entry.path]);
        }
    }

    fn enter_pressed(&self) {
        let sel = self.selected_entries();
        if sel.len() == 1 && sel[0].kind.is_folder() {
            self.load(&sel[0].path);
        } else if !sel.is_empty() {
            self.download_selected();
        }
    }

    fn download_selected(&self) {
        let sel = self.selected_entries();
        let paths: Vec<String> = sel
            .iter()
            .filter(|e| e.kind != EntryKind::Drive)
            .map(|e| e.path.clone())
            .collect();
        if paths.is_empty() {
            return;
        }
        self.download_paths(paths);
    }

    fn download_paths(&self, paths: Vec<String>) {
        self.files.send(FileCmd::Download(paths));
        self.close();
    }

    fn close(&self) {
        if !self.closed.replace(true) {
            (self.on_close)();
        }
        self.window.close();
    }
}

fn fmt_time(ms: u64) -> String {
    if ms == 0 {
        return String::new();
    }
    let secs = (ms / 1000) as i64;
    match glib::DateTime::from_unix_local(secs) {
        Ok(dt) => dt
            .format("%Y-%m-%d %H:%M")
            .map(|s| s.to_string())
            .unwrap_or_default(),
        Err(_) => String::new(),
    }
}
