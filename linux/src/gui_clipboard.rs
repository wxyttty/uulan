//! Clipboard sync for the GTK viewer: text, pictures and files, both ways.
//!
//! - Tracks local copies (text / image / `text/uri-list` files).
//! - Files and pictures go through the core `Shelf` + `FileLink` protocol (bidirectional
//!   clipboard when the host grants it; legacy paste interception for file copies otherwise).
//! - Files copied on the host are fetched on demand through `FileLink::fetch_clip` (the Wayland
//!   clipboard has no lazy virtual-file provider) and put on the local clipboard as URIs.

use crate::gui_files::{FileCmd, Files};
use gtk::gdk;
use gtk::gio;
use gtk::glib;
use gtk::prelude::*;
use gtk4 as gtk;
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use uulan_core::files::{ClipFiles, Shelf};
use uulan_core::net::InputSender;

const MAX_DIRECT_FILES: u64 = 1 << 30;

struct Fetched {
    paths: Vec<PathBuf>,
    dirs: Vec<PathBuf>,
    image: bool,
}

pub struct ClipState {
    clipboard: gdk::Clipboard,
    files: Rc<Files>,
    input: Arc<InputSender>,
    shelf: Arc<Shelf>,
    enabled: bool,
    file_clip: bool,
    bidir: bool,
    loopback: bool,
    notice: Rc<dyn Fn(String)>,
    mounted_sig: RefCell<Option<(bool, Vec<(String, bool)>)>>,
    announced: RefCell<HashMap<u32, (bool, Vec<(String, bool)>)>>,
    last_local_image: RefCell<Option<Vec<u8>>>,
    ignore: Cell<u32>,
    gen: Cell<u64>,
    clip_seq: Cell<u64>,
    last_text: RefCell<Option<String>>,
    local_files: RefCell<Option<(Vec<PathBuf>, u64)>>,
    mounted_host: RefCell<Option<Vec<PathBuf>>>,
    mounted_texture: RefCell<Option<gdk::Texture>>,
    cache: RefCell<HashMap<u32, Fetched>>,
    pending: RefCell<HashMap<u32, u64>>,
    next_req: Cell<u64>,
    handler: RefCell<Option<glib::SignalHandlerId>>,
}

impl ClipState {
    pub fn new(
        files: Rc<Files>,
        input: Arc<InputSender>,
        enabled: bool,
        file_clip: bool,
        bidir: bool,
        loopback: bool,
        notice: Rc<dyn Fn(String)>,
    ) -> Rc<ClipState> {
        let clipboard = gdk::Display::default().expect("no display").clipboard();
        let state = Rc::new(ClipState {
            clipboard: clipboard.clone(),
            files,
            input,
            shelf: Arc::new(Shelf::default()),
            enabled,
            file_clip,
            bidir,
            loopback,
            notice,
            mounted_sig: RefCell::new(None),
            announced: RefCell::new(HashMap::new()),
            last_local_image: RefCell::new(None),
            ignore: Cell::new(0),
            gen: Cell::new(0),
            clip_seq: Cell::new(0),
            last_text: RefCell::new(None),
            local_files: RefCell::new(None),
            mounted_host: RefCell::new(None),
            mounted_texture: RefCell::new(None),
            cache: RefCell::new(HashMap::new()),
            pending: RefCell::new(HashMap::new()),
            next_req: Cell::new(0),
            handler: RefCell::new(None),
        });
        if file_clip {
            state.files.send(FileCmd::SetShelf(state.shelf.clone()));
        }
        if enabled {
            let weak = Rc::downgrade(&state);
            let id = clipboard.connect_changed(move |_| {
                if let Some(s) = weak.upgrade() {
                    s.on_local_changed();
                }
            });
            *state.handler.borrow_mut() = Some(id);
            // Existing clipboard content at session start (files copied before connecting).
            let weak = Rc::downgrade(&state);
            glib::idle_add_local_once(move || {
                if let Some(s) = weak.upgrade() {
                    s.on_local_changed();
                }
            });
        }
        state
    }

    pub fn disconnect(&self) {
        if let Some(id) = self.handler.borrow_mut().take() {
            self.clipboard.disconnect(id);
        }
        self.clean_fetched();
    }

    pub fn local_files_for_paste(&self) -> Option<(Vec<PathBuf>, u64)> {
        self.local_files.borrow().clone()
    }

    /// Called when the host clipboard became text (or plain text was selected on the host).
    pub fn apply_host_text(&self, text: String) {
        if !self.enabled {
            return;
        }
        self.clean_fetched();
        self.announced.borrow_mut().clear();
        self.mounted_host.borrow_mut().take();
        self.mounted_texture.borrow_mut().take();
        self.local_files.borrow_mut().take();
        let mut lt = self.last_text.borrow_mut();
        if lt.as_deref() == Some(text.as_str()) {
            return;
        }
        *lt = Some(text.clone());
        drop(lt);
        self.ignore.set(self.ignore.get().saturating_add(1));
        self.clipboard.set_text(&text);
    }

    /// Host clipboard files / picture announcement (T_CLIPBOARD format 1/2).
    pub fn host_clip(&self, clip: ClipFiles) {
        if !self.enabled || !self.file_clip {
            return;
        }
        if clip.tops.is_empty() && clip.id == 0 {
            // Withdrawn.
            self.clean_fetched();
            self.announced.borrow_mut().clear();
            if self.mounted_host.borrow_mut().take().is_some() {
                self.ignore.set(self.ignore.get().saturating_add(1));
                let _ = self.clipboard.set_content(None::<&gdk::ContentProvider>);
            }
            return;
        }
        let sig = (clip.image, clip.tops.clone());
        if self.loopback {
            if let Some(prev) = self.mounted_sig.borrow_mut().take() {
                if prev == sig {
                    // Echo of what we just mounted on a local loopback clipboard.
                    return;
                }
            }
        }
        if !clip.image && !self.bidir {
            // Without the bidirectional file clipboard the host's copied files are received with
            // 工具 › 接收对方复制的文件 (T_FILE_PULL), not mounted.
            return;
        }
        if !clip.image {
            if let Some(total) = clip.total {
                if total > MAX_DIRECT_FILES {
                    (self.notice)(format!(
                        "对方复制的{}超过直接粘贴上限（1 GB），请用「工具 › 接收对方复制的文件」或「从对方下载…」",
                        clip.label()
                    ));
                    return;
                }
            }
        }
        if let Some(f) = self.cache.borrow().get(&clip.id) {
            let paths = f.paths.clone();
            let image = f.image;
            self.mount(&paths, image, clip.id);
            if self.loopback {
                *self.mounted_sig.borrow_mut() = Some(sig);
            }
            return;
        }
        if self.pending.borrow().contains_key(&clip.id) {
            return;
        }
        let req = self.next_req.get() + 1;
        self.next_req.set(req);
        self.pending.borrow_mut().insert(clip.id, req);
        self.announced.borrow_mut().insert(clip.id, sig);
        self.files.send(FileCmd::FetchClip {
            clip: clip.id,
            request: req,
        });
    }

    pub fn on_fetch_result(&self, clip: u32, request: u64, result: Result<Vec<PathBuf>, String>) {
        let still = self.pending.borrow_mut().get(&clip).copied() == Some(request);
        if !still {
            // Superseded: remove whatever was staged.
            if let Ok(paths) = result {
                clean_paths(&paths);
            }
            return;
        }
        self.pending.borrow_mut().remove(&clip);
        let meta = self.announced.borrow_mut().remove(&clip);
        match result {
            Ok(paths) => {
                let image = paths
                    .first()
                    .and_then(|p| p.file_name())
                    .map(|n| n.to_string_lossy().ends_with(".png"))
                    .unwrap_or(false);
                let mut dirs: Vec<PathBuf> = paths
                    .iter()
                    .filter_map(|p| p.parent().map(|x| x.to_path_buf()))
                    .collect();
                dirs.sort();
                dirs.dedup();
                let fetched = Fetched {
                    paths: paths.clone(),
                    dirs,
                    image,
                };
                let replace = self
                    .cache
                    .borrow()
                    .get(&clip)
                    .map(|f| f.paths != fetched.paths)
                    .unwrap_or(true);
                if self.loopback {
                    *self.mounted_sig.borrow_mut() = meta;
                }
                if replace {
                    // New host copy: drop the old staged files and cached picture.
                    self.clean_fetched();
                    self.cache.borrow_mut().insert(
                        clip,
                        Fetched {
                            paths: paths.clone(),
                            dirs: fetched.dirs.clone(),
                            image,
                        },
                    );
                    self.mount(&paths, image, clip);
                } else {
                    self.mount(&paths, image, clip);
                }
            }
            Err(e) => (self.notice)(format!("接收对方复制的文件失败：{e}")),
        }
    }

    fn mount(&self, paths: &[PathBuf], image: bool, clip: u32) {
        if image {
            let Some(p) = paths.first() else { return };
            match std::fs::read(p)
                .ok()
                .and_then(|b| gdk::Texture::from_bytes(&glib::Bytes::from_owned(b)).ok())
            {
                Some(tex) => {
                    self.mounted_host.borrow_mut().replace(paths.to_vec());
                    self.mounted_texture.borrow_mut().replace(tex.clone());
                    self.ignore.set(self.ignore.get().saturating_add(1));
                    self.clipboard.set_texture(&tex);
                    let _ = clip;
                }
                None => (self.notice)("对方复制的图片无法解码".into()),
            }
            return;
        }
        let uri = uri_list(paths);
        let gnome = gnome_files(paths);
        let p1 = gdk::ContentProvider::for_bytes(
            "text/uri-list",
            &glib::Bytes::from_owned(uri.into_bytes()),
        );
        let p2 = gdk::ContentProvider::for_bytes(
            "x-special/gnome-copied-files",
            &glib::Bytes::from_owned(gnome.into_bytes()),
        );
        let union = gdk::ContentProvider::new_union(&[p1, p2]);
        self.mounted_host.borrow_mut().replace(paths.to_vec());
        self.ignore.set(self.ignore.get().saturating_add(1));
        if self.clipboard.set_content(Some(&union)).is_err() {
            self.ignore.set(self.ignore.get().saturating_sub(1));
            self.mounted_host.borrow_mut().take();
        }
    }

    fn clean_fetched(&self) {
        let old: Vec<Fetched> = self.cache.borrow_mut().drain().map(|(_, v)| v).collect();
        for f in old {
            for d in f.dirs {
                let _ = std::fs::remove_dir_all(d);
            }
        }
    }

    fn on_local_changed(self: &Rc<Self>) {
        if self.ignore.get() > 0 {
            self.ignore.set(self.ignore.get() - 1);
            return;
        }
        let gen = self.gen.get() + 1;
        self.gen.set(gen);
        // The user replaced whatever we had put on the clipboard.
        self.clean_fetched();
        self.mounted_host.borrow_mut().take();
        self.mounted_texture.borrow_mut().take();
        let weak = Rc::downgrade(self);
        let cb = self.clipboard.clone();
        cb.read_async(
            &["text/uri-list"],
            glib::Priority::DEFAULT_IDLE,
            None::<&gio::Cancellable>,
            move |res| {
                let Some(s) = weak.upgrade() else { return };
                if s.gen.get() != gen {
                    return;
                }
                if let Ok((stream, _mime)) = res {
                    if let Ok(bytes) = stream.read_bytes(1 << 20, None::<&gio::Cancellable>) {
                        let paths = parse_uri_list(&bytes);
                        if !paths.is_empty() {
                            s.on_local_files(gen, paths);
                            return;
                        }
                    }
                }
                s.read_local_image(gen);
            },
        );
    }

    fn read_local_image(self: &Rc<Self>, gen: u64) {
        let weak = Rc::downgrade(self);
        self.clipboard
            .read_texture_async(None::<&gio::Cancellable>, move |res| {
                let Some(s) = weak.upgrade() else { return };
                if s.gen.get() != gen {
                    return;
                }
                if let Ok(Some(tex)) = res {
                    let png = tex.save_to_png_bytes().to_vec();
                    s.on_local_image(gen, png);
                    return;
                }
                s.read_local_text(gen);
            });
    }

    fn read_local_text(self: &Rc<Self>, gen: u64) {
        let weak = Rc::downgrade(self);
        self.clipboard
            .read_text_async(None::<&gio::Cancellable>, move |res| {
                let Some(s) = weak.upgrade() else { return };
                if s.gen.get() != gen {
                    return;
                }
                if let Ok(Some(t)) = res {
                    s.on_local_text(gen, t.to_string());
                }
            });
    }

    fn on_local_files(&self, _gen: u64, paths: Vec<PathBuf>) {
        if !self.enabled || !self.file_clip {
            return;
        }
        // Files in our staging folder are copies mounted from the host (or pasted onto a shared
        // loopback clipboard), not a new copy by the person here.
        let stage = std::env::temp_dir().join("uulan-files");
        let paths: Vec<PathBuf> = paths
            .into_iter()
            .filter(|p| !p.starts_with(&stage))
            .collect();
        if paths.is_empty() {
            return;
        }
        let seq = self.clip_seq.get() + 1;
        self.clip_seq.set(seq);
        self.local_files.borrow_mut().replace((paths.clone(), seq));
        // Text accompanying a file copy should not be announced.
        self.last_text.borrow_mut().take();
        if self.bidir {
            let clip = self.shelf.offer(paths);
            self.files.send(FileCmd::AnnounceClip(clip));
        }
    }

    fn on_local_image(&self, _gen: u64, png: Vec<u8>) {
        if !self.enabled || !self.file_clip || !self.bidir {
            return;
        }
        if self.loopback && self.last_local_image.borrow().as_deref() == Some(png.as_slice()) {
            return;
        }
        *self.last_local_image.borrow_mut() = Some(png.clone());
        self.last_text.borrow_mut().take();
        if let Some(clip) = self.shelf.offer_image(&png) {
            self.files.send(FileCmd::AnnounceClip(clip));
        }
    }

    fn on_local_text(&self, _gen: u64, text: String) {
        if !self.enabled {
            return;
        }
        if self.local_files.borrow().is_some() {
            // A file copy that also exposes text/plain: already handled as files.
            return;
        }
        let mut lt = self.last_text.borrow_mut();
        if lt.as_deref() == Some(text.as_str()) {
            return;
        }
        *lt = Some(text.clone());
        drop(lt);
        self.input.clipboard(&text);
    }

    /// Called when the host clipboard files are no longer available (session end).
    pub fn shutdown(&self) {
        self.clean_fetched();
    }
}

fn parse_uri_list(bytes: &[u8]) -> Vec<PathBuf> {
    let text = String::from_utf8_lossy(bytes);
    let mut out = Vec::new();
    for line in text.lines() {
        let line = line.trim_end_matches('\r');
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some(p) = gio::File::for_uri(line).path() {
            if p.exists() {
                out.push(p);
            }
        }
    }
    out
}

fn uri_list(paths: &[PathBuf]) -> String {
    let mut s = String::new();
    for p in paths {
        s.push_str(&gio::File::for_path(p).uri());
        s.push_str("\r\n");
    }
    s
}

fn gnome_files(paths: &[PathBuf]) -> String {
    let mut s = String::from("copy\n");
    for p in paths {
        s.push_str(&gio::File::for_path(p).uri());
        s.push('\n');
    }
    s
}

fn clean_paths(paths: &[PathBuf]) {
    let mut dirs: Vec<PathBuf> = paths
        .iter()
        .filter_map(|p| p.parent().map(|x| x.to_path_buf()))
        .collect();
    dirs.sort();
    dirs.dedup();
    for d in dirs {
        if d.starts_with(std::env::temp_dir()) {
            let _ = std::fs::remove_dir_all(d);
        }
    }
}
