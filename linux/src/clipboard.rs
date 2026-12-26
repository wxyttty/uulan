//! Clipboard sync for the Linux host over `wl-clipboard` (wl-paste / wl-copy): text, PNG
//! pictures and copied files (as a `text/uri-list`).
//!
//! One `wl-paste --watch` child runs `uulan-linux --clip-poll` on every selection change; the
//! helper reads what is offered and writes one framed record to its stdout, which a thread here
//! turns into `Copied` events for the session.

use anyhow::{anyhow, Result};
use std::io::{Read, Write};
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::AtomicU64;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;
use uulan_core::files::ClipFiles;
use uulan_host_core::{Clipboard, Copied, LinkSource, SessionLink};

/// Framing of the helper's stdout: kind (u8), length (u32 LE), payload.
pub const KIND_TEXT: u8 = b'T';
pub const KIND_IMAGE: u8 = b'I';
pub const KIND_FILES: u8 = b'F';
pub const KIND_NONE: u8 = b'N';

fn wl_paste(arg: &str) -> Result<Vec<u8>> {
    let out = Command::new("wl-paste")
        .arg("--no-newline")
        .arg("--type")
        .arg(arg)
        .output()?;
    if !out.status.success() {
        return Err(anyhow!(
            "wl-paste {arg}: {}",
            String::from_utf8_lossy(&out.stderr)
        ));
    }
    Ok(out.stdout)
}

pub fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let Ok(v) = u8::from_str_radix(&s[i + 1..i + 3], 16) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub fn parse_uri_list(text: &str) -> Vec<PathBuf> {
    text.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .filter_map(|l| l.strip_prefix("file://"))
        .map(|p| PathBuf::from(percent_decode(p)))
        .collect()
}

/// Formats paths as a `text/uri-list` (percent-encoding what the URI syntax reserves).
fn uri_list(paths: &[PathBuf]) -> String {
    let mut s = String::new();
    for p in paths {
        let p = p.to_string_lossy();
        let mut enc = String::new();
        for b in p.bytes() {
            match b {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' | b'/' => {
                    enc.push(b as char)
                }
                _ => enc.push_str(&format!("%{b:02X}")),
            }
        }
        s.push_str("file://");
        s.push_str(&enc);
        s.push_str("\r\n");
    }
    s
}

/// Runs as the watcher helper: reads what `wl-paste` offers and prints one framed record.
/// What is copied on the host right now as files (text/uri-list), if anything.
pub fn current_files() -> Vec<PathBuf> {
    match wl_paste("text/uri-list") {
        Ok(raw) => parse_uri_list(&String::from_utf8_lossy(&raw)),
        Err(_) => Vec::new(),
    }
}

pub fn clip_poll_helper() -> Result<()> {
    // wl-paste --watch gives the new selection on stdin; drain it, then ask by type.
    let mut sink = Vec::new();
    let _ = std::io::stdin().read_to_end(&mut sink);
    let types = Command::new("wl-paste")
        .arg("--list-types")
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        .unwrap_or_default();
    let has = |t: &str| types.lines().any(|l| l.trim() == t);
    let mut out = std::io::stdout().lock();
    let mut emit = |kind: u8, data: &[u8]| -> Result<()> {
        out.write_all(&[kind])?;
        out.write_all(&(data.len() as u32).to_le_bytes())?;
        out.write_all(data)?;
        out.flush()?;
        Ok(())
    };
    let is_png = types.lines().any(|l| l.trim().starts_with("image/png"));
    if has("text/uri-list") {
        if let Ok(raw) = wl_paste("text/uri-list") {
            let text = String::from_utf8_lossy(&raw).into_owned();
            let paths = parse_uri_list(&text);
            // Files under our own staging folder (what a viewer just mounted on a shared
            // loopback clipboard, or what we staged for pasting) are not a new copy by the user.
            let stage = std::env::temp_dir().join("uulan-files");
            let user_paths: Vec<PathBuf> = paths
                .into_iter()
                .filter(|p| !p.starts_with(&stage))
                .collect();
            if !user_paths.is_empty() {
                let joined: Vec<u8> = user_paths
                    .iter()
                    .map(|p| p.to_string_lossy().into_owned())
                    .collect::<Vec<_>>()
                    .join("\0")
                    .into_bytes();
                return emit(KIND_FILES, &joined);
            }
        }
    }
    if is_png {
        if let Ok(png) = wl_paste("image/png") {
            if !png.is_empty() {
                return emit(KIND_IMAGE, &png);
            }
        }
    }
    for t in ["text/plain;charset=utf-8", "text/plain"] {
        if has(t) {
            if let Ok(raw) = wl_paste(t) {
                if let Ok(text) = String::from_utf8(raw) {
                    return emit(KIND_TEXT, text.as_bytes());
                }
            }
        }
    }
    emit(KIND_NONE, &[])
}

fn wl_copy(kind: &str, data: &[u8]) -> Result<()> {
    let mut c = Command::new("wl-copy")
        .arg("--type")
        .arg(kind)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    if let Some(mut stdin) = c.stdin.take() {
        stdin.write_all(data)?;
    }
    let _ = c.wait();
    Ok(())
}

pub struct LinuxClipboard {
    link: Arc<SessionLink>,
    files: bool,
    stop: Arc<AtomicBool>,
    applied: Arc<Mutex<Option<(u8, Vec<u8>)>>>,
    last_files: Arc<Mutex<Vec<PathBuf>>>,
    watcher: Arc<Mutex<Option<Child>>>,
    thread: Mutex<Option<JoinHandle<()>>>,
    image_gen: AtomicU64,
}

impl LinuxClipboard {
    pub fn new(link: Arc<SessionLink>, files: bool) -> LinuxClipboard {
        let stop = Arc::new(AtomicBool::new(false));
        let applied: Arc<Mutex<Option<(u8, Vec<u8>)>>> = Arc::new(Mutex::new(None));
        let last_files = Arc::new(Mutex::new(Vec::new()));
        let watcher: Arc<Mutex<Option<Child>>> = Arc::new(Mutex::new(None));
        let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("uulan-linux"));
        let files_ok = files;
        let (l, st, ap, lf, wm) = (
            link.clone(),
            stop.clone(),
            applied.clone(),
            last_files.clone(),
            watcher.clone(),
        );
        let h = std::thread::Builder::new()
            .name("linux-clipboard".into())
            .spawn(move || {
                while !st.load(Relaxed) {
                    let mut cmd = Command::new("wl-paste");
                    cmd.arg("--watch")
                        .arg(&exe)
                        .arg("--clip-poll")
                        .stdin(Stdio::null())
                        .stdout(Stdio::piped())
                        .stderr(Stdio::null());
                    // If the host dies (even by a signal), the watcher goes with it instead of
                    // lingering as an orphan holding the clipboard.
                    unsafe {
                        cmd.pre_exec(|| {
                            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
                            Ok(())
                        });
                    }
                    let child = cmd.spawn();
                    let mut child = match child {
                        Ok(c) => c,
                        Err(e) => {
                            uulan_host_core::log(format!("clipboard watcher: {e}; retrying"));
                            std::thread::sleep(Duration::from_secs(1));
                            continue;
                        }
                    };
                    let mut stdout = child.stdout.take().unwrap();
                    *wm.lock().unwrap() = Some(child);
                    loop {
                        let mut hdr = [0u8; 5];
                        if stdout.read_exact(&mut hdr).is_err() {
                            break;
                        }
                        let kind = hdr[0];
                        let len = u32::from_le_bytes([hdr[1], hdr[2], hdr[3], hdr[4]]) as usize;
                        let mut data = vec![0u8; len];
                        if stdout.read_exact(&mut data).is_err() {
                            break;
                        }
                        if st.load(Relaxed) {
                            break;
                        }
                        // Our own writes come back as changes: don't echo them to the viewer.
                        {
                            let mut ap = ap.lock().unwrap();
                            if ap.as_ref().is_some_and(|(k, d)| *k == kind && *d == data) {
                                *ap = None;
                                continue;
                            }
                        }
                        match kind {
                            KIND_TEXT => {
                                if let Ok(text) = String::from_utf8(data) {
                                    if !text.is_empty() {
                                        l.copied(Copied::Text(text));
                                    }
                                }
                            }
                            KIND_IMAGE => {
                                if !data.is_empty() {
                                    l.copied(Copied::Image(data));
                                }
                            }
                            KIND_FILES if files_ok => {
                                let paths: Vec<PathBuf> = data
                                    .split(|b| *b == 0)
                                    .filter(|s| !s.is_empty())
                                    .map(|s| PathBuf::from(String::from_utf8_lossy(s).into_owned()))
                                    .collect();
                                let had = {
                                    let mut g = lf.lock().unwrap();
                                    let had = !g.is_empty();
                                    *g = paths.clone();
                                    had
                                };
                                if paths.is_empty() {
                                    if had {
                                        l.copied(Copied::ClearFiles);
                                    }
                                } else {
                                    l.copied(Copied::Files(paths));
                                }
                            }
                            KIND_NONE => {
                                let had = std::mem::take(&mut *lf.lock().unwrap());
                                if !had.is_empty() {
                                    l.copied(Copied::ClearFiles);
                                }
                            }
                            _ => {}
                        }
                    }
                    *wm.lock().unwrap() = None;
                    if st.load(Relaxed) {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(300));
                }
            });
        LinuxClipboard {
            link,
            files,
            stop,
            applied,
            last_files,
            watcher,
            thread: Mutex::new(h.ok()),
            image_gen: AtomicU64::new(0),
        }
    }

    fn apply(&self, kind: u8, data: &[u8], mime: &str) {
        *self.applied.lock().unwrap() = Some((kind, data.to_vec()));
        if let Err(e) = wl_copy(mime, data) {
            uulan_host_core::log(format!("wl-copy {mime}: {e:#}"));
        }
    }

    /// The files that were last copied on the host (for T_FILE_PULL).
    pub fn last_files(&self) -> Vec<PathBuf> {
        self.last_files.lock().unwrap().clone()
    }
}

impl Clipboard for LinuxClipboard {
    fn apply_text(&self, text: String) {
        self.apply(KIND_TEXT, text.as_bytes(), "text/plain;charset=utf-8");
    }

    fn offer_files(&self, clip: ClipFiles, link: LinkSource) {
        if !self.files {
            return;
        }
        let ap = self.applied.clone();
        let link_self = self.link.clone();
        std::thread::Builder::new()
            .name("linux-clip-files".into())
            .spawn(move || {
                let Some(fl) = link(Duration::from_secs(5)) else {
                    link_self.notice("没能取回对方复制的文件：文件连接未建立");
                    return;
                };
                match fl
                    .fetch_clip(clip.id)
                    .recv_timeout(Duration::from_secs(300))
                {
                    Ok(Ok(paths)) if !paths.is_empty() => {
                        let uris = uri_list(&paths);
                        let joined = paths
                            .iter()
                            .map(|p| p.to_string_lossy().into_owned())
                            .collect::<Vec<_>>()
                            .join("\0")
                            .into_bytes();
                        *ap.lock().unwrap() = Some((KIND_FILES, joined));
                        if let Err(e) = wl_copy("text/uri-list", uris.as_bytes()) {
                            uulan_host_core::log(format!("wl-copy text/uri-list: {e:#}"));
                        }
                    }
                    Ok(Ok(_)) => {}
                    Ok(Err(e)) => link_self.notice(&format!("对方复制的文件取回失败：{e}")),
                    Err(_) => link_self.notice("对方复制的文件取回超时"),
                }
            })
            .ok();
    }

    fn withdraw_files(&self) {
        *self.last_files.lock().unwrap() = Vec::new();
    }

    fn begin_image(&self) -> u64 {
        self.image_gen.fetch_add(1, Relaxed) + 1
    }

    fn apply_image(&self, gen: u64, png: Vec<u8>) {
        if gen != self.image_gen.load(Relaxed) {
            return;
        }
        self.apply(KIND_IMAGE, &png, "image/png");
    }

    fn paste_files(&self, items: Vec<PathBuf>, then: Box<dyn FnOnce() + Send>) {
        let uris = uri_list(&items);
        let joined = items
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join("\0")
            .into_bytes();
        *self.applied.lock().unwrap() = Some((KIND_FILES, joined));
        if let Err(e) = wl_copy("text/uri-list", uris.as_bytes()) {
            uulan_host_core::log(format!("wl-copy text/uri-list: {e:#}"));
        }
        then();
    }

    fn stop(&self) {
        self.stop.store(true, Relaxed);
        if let Some(mut c) = self.watcher.lock().unwrap().take() {
            let _ = c.kill();
            let _ = c.wait();
        }
        if let Some(h) = self.thread.lock().unwrap().take() {
            let _ = h.join();
        }
    }
}
