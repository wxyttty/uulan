//! The Linux host: the shared engine (`uulan_host_core`: handshake, UDP pacing, adaptation,
//! sessions, file connection, web relay) with the Linux adapters behind it:
//! - screen: Wayland wlr-screencopy (`wayland_capture`)
//! - encode: VAAPI H.264 / HEVC (`video`, `vaenc`)
//! - input: uinput virtual keyboard / pointer (`input`)
//! - sound: the default sink's monitor (`audio`)
//! - clipboard: wl-clipboard (`clipboard`)
//!
//! The host reports itself as `OS_WINDOWS` to viewers: modifiers (Ctrl / Alt / Super), the
//! paste shortcut and the UI's wording fit a Linux desktop the same way they fit Windows, and
//! viewers that predate an OS byte for Linux treat it right. Capability bits say exactly what
//! is there (no privacy screen, no virtual display).

use crate::audio::PulseAudio;
use crate::clipboard::{current_files, LinuxClipboard};
use crate::files::LinuxFiles;
use crate::input::Uinput;
use crate::vaenc::find_device;
use crate::video::LinuxVideo;
use crate::virtual_input::WaylandVirtualInput;
use crate::wayland_capture::{self, Output};
use anyhow::{anyhow, Result};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering::SeqCst};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use uulan_core::proto::{self, DisplayInfo};
use uulan_host_core::{
    Cursor, DisplayRequest, Files, FrameOut, Host, HostSession, Input, Kept, Privacy, Refusal,
    Service, SessionLink, Video, VideoSpec,
};

pub struct LinuxHost {
    device: String,
    hevc_ok: bool,
    cache: Mutex<Option<(Instant, Vec<Output>)>>,
}

impl LinuxHost {
    /// Probes the VAAPI encoder and the Wayland outputs; fails with words the user can act on.
    pub fn new() -> Result<LinuxHost> {
        let (device, hevc_ok) = find_device()?;
        let outs = wayland_capture::list_outputs()?;
        if outs.is_empty() {
            return Err(anyhow!("没有找到 Wayland 显示器（要在图形会话里运行，WAYLAND_DISPLAY 必须指向正在运行的合成器）"));
        }
        Ok(LinuxHost {
            device,
            hevc_ok,
            cache: Mutex::new(Some((Instant::now(), outs))),
        })
    }

    fn outputs(&self, fresh: bool) -> Vec<Output> {
        if !fresh {
            let mut g = self.cache.lock().unwrap();
            if let Some((at, v)) = g.as_ref() {
                if at.elapsed() < Duration::from_secs(1) {
                    return v.clone();
                }
            }
            if let Ok(v) = wayland_capture::list_outputs() {
                if !v.is_empty() {
                    *g = Some((Instant::now(), v.clone()));
                    return v;
                }
            }
            return g.as_ref().map(|(_, v)| v.clone()).unwrap_or_default();
        }
        match wayland_capture::list_outputs() {
            Ok(v) if !v.is_empty() => {
                *self.cache.lock().unwrap() = Some((Instant::now(), v.clone()));
                v
            }
            _ => self.outputs(false),
        }
    }
}

fn hostname() -> String {
    let mut buf = [0u8; 256];
    let r = unsafe { libc::gethostname(buf.as_mut_ptr() as *mut libc::c_char, buf.len()) };
    if r == 0 {
        let end = buf.iter().position(|b| *b == 0).unwrap_or(buf.len());
        let s = String::from_utf8_lossy(&buf[..end]).into_owned();
        if !s.is_empty() {
            return s;
        }
    }
    "Linux".into()
}

impl Host for LinuxHost {
    fn os(&self) -> u8 {
        proto::OS_WINDOWS
    }

    fn caps(&self) -> u32 {
        proto::CAP_SMALL_PACKETS
            | proto::CAP_STREAM_RESIZE
            | proto::CAP_FILE_PULL
            | proto::CAP_PRIVACY_COVER
            | proto::CAP_PRIVACY_DISPLAYS_OFF
            | proto::CAP_PRIVACY_IMAGE
    }

    fn name(&self) -> String {
        hostname()
    }

    fn displays(&self) -> Vec<DisplayInfo> {
        self.outputs(false).into_iter().map(|o| o.info).collect()
    }

    fn files(&self) -> Option<Arc<dyn Files>> {
        Some(Arc::new(LinuxFiles))
    }

    fn open(
        &self,
        req: &DisplayRequest,
        link: Arc<SessionLink>,
        _kept: Option<Kept>,
    ) -> std::result::Result<Box<dyn HostSession>, Refusal> {
        let outs = self.outputs(true);
        let chosen = outs
            .iter()
            .find(|o| o.info.id == req.display_id && req.display_id != 0)
            .or_else(|| outs.iter().find(|o| o.info.main))
            .or_else(|| outs.first())
            .cloned()
            .ok_or_else(|| Refusal {
                status: 3,
                why: "没有可用的显示器：被控端没有连接屏幕".into(),
            })?;
        let bounds = wayland_capture::logical_bounds(&outs).ok_or_else(|| Refusal {
            status: 3,
            why: "显示器的位置信息不完整".into(),
        })?;
        Ok(Box::new(LinuxSession {
            link,
            device: self.device.clone(),
            hevc_ok: self.hevc_ok,
            connector: chosen.connector.clone(),
            display_id: chosen.info.id,
            display_name: chosen.info.name.clone(),
            native: (chosen.info.width as u32, chosen.info.height as u32),
            scope: chosen.logical,
            bounds,
            displays: outs.iter().map(|o| o.info.clone()).collect(),
            clipboard: Mutex::new(None),
        }))
    }
}

struct LinuxSession {
    link: Arc<SessionLink>,
    device: String,
    hevc_ok: bool,
    connector: String,
    display_id: u32,
    display_name: String,
    native: (u32, u32),
    scope: (i32, i32, u32, u32),
    bounds: (i32, i32, u32, u32),
    displays: Vec<DisplayInfo>,
    clipboard: Mutex<Option<Arc<LinuxClipboard>>>,
}

impl HostSession for LinuxSession {
    fn displays(&self) -> Vec<DisplayInfo> {
        self.displays.clone()
    }

    fn display(&self) -> (u32, String) {
        (self.display_id, self.display_name.clone())
    }

    fn start_video(&self, spec: VideoSpec, out: FrameOut) -> Result<Arc<dyn Video>> {
        LinuxVideo::start(
            self.connector.clone(),
            self.native,
            &spec,
            out,
            self.hevc_ok,
            self.device.clone(),
        )
        .map(|v| v as Arc<dyn Video>)
        .map_err(|e| {
            uulan_host_core::log(format!("start_video: {e:#}"));
            e
        })
    }

    fn input(&self) -> Option<Arc<dyn Input>> {
        // The compositor's own virtual devices first (no kernel module or permissions), then
        // /dev/uinput for compositors without them (GNOME/Mutter, X11).
        match WaylandVirtualInput::new(self.bounds, self.scope) {
            Ok(v) => {
                uulan_host_core::log("input: Wayland virtual keyboard + pointer");
                Some(Arc::new(v))
            }
            Err(we) => match Uinput::new(self.bounds, self.scope) {
                Ok(u) => {
                    uulan_host_core::log("input: /dev/uinput");
                    Some(Arc::new(u))
                }
                Err(e) => {
                    uulan_host_core::log(format!("input unavailable: {we:#}; /dev/uinput: {e:#}"));
                    None
                }
            },
        }
    }

    fn start_audio(&self, out: FrameOut) -> Option<Box<dyn Service>> {
        PulseAudio::start(out).map(|a| Box::new(a) as Box<dyn Service>)
    }

    fn start_cursor(&self) -> Option<Box<dyn Cursor>> {
        match crate::cursor_shapes::CursorShapes::start(self.connector.clone(), self.link.clone()) {
            Ok(c) => {
                uulan_host_core::log("input: Wayland cursor shapes");
                Some(Box::new(c))
            }
            Err(e) => {
                uulan_host_core::log(format!("cursor shapes unavailable: {e:#}"));
                None
            }
        }
    }

    fn privacy(&self) -> Option<Box<dyn Privacy>> {
        Some(Box::new(LinuxPrivacy::new()))
    }

    fn start_clipboard(&self, files: bool) -> Option<Arc<dyn uulan_host_core::Clipboard>> {
        let cb = Arc::new(LinuxClipboard::new(self.link.clone(), files));
        *self.clipboard.lock().unwrap() = Some(cb.clone());
        Some(cb as Arc<dyn uulan_host_core::Clipboard>)
    }

    fn copied_files(&self) -> std::result::Result<Vec<PathBuf>, String> {
        if let Some(cb) = self.clipboard.lock().unwrap().as_ref() {
            let v = cb.last_files();
            if !v.is_empty() {
                return Ok(v);
            }
        }
        let v = current_files();
        if v.is_empty() {
            Err("Linux 的剪贴板里没有复制的文件：先在那台电脑的文件管理器里选中文件复制".into())
        } else {
            Ok(v)
        }
    }

    fn stop(&self) {
        // The adapters are owned by the session; stopping the clipboard and input happens
        // through their own stop/Drop.
    }
}

fn niri_privacy_rule_present() -> bool {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")));
    let Some(base) = base else { return false };
    let Ok(text) = std::fs::read_to_string(base.join("niri/config.kdl")) else {
        return false;
    };
    text.contains("uulan-privacy-cover") && text.contains("block-out-from")
}

fn niri_action(action: &str) -> Result<()> {
    let out = Command::new("niri")
        .args(["msg", "action", action])
        .output()
        .map_err(|e| anyhow!("运行 niri msg action {action}：{e}"))?;
    if !out.status.success() {
        return Err(anyhow!(
            "niri msg action {action} 失败：{}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(())
}

/// Privacy cover (local layer-shell windows with an niri `block-out-from "screen-capture"` rule)
/// and displays-off (niri's power-off-monitors). The cover runs as a child so the host itself
/// needs no GTK main loop and a new cover can replace the old one for an image or a hotkey.
struct LinuxPrivacy {
    generation: Arc<AtomicU64>,
    pid: Option<u32>,
    callback: Arc<Mutex<Option<Box<dyn Fn() + Send + Sync>>>>,
    image_file: Option<PathBuf>,
    covered: bool,
    dark: bool,
}

impl LinuxPrivacy {
    fn new() -> Self {
        LinuxPrivacy {
            generation: Arc::new(AtomicU64::new(0)),
            pid: None,
            callback: Arc::new(Mutex::new(None)),
            image_file: None,
            covered: false,
            dark: false,
        }
    }

    fn stop_child(&mut self) {
        self.generation.fetch_add(1, SeqCst);
        if let Some(pid) = self.pid.take() {
            unsafe {
                libc::kill(pid as i32, libc::SIGTERM);
            }
        }
        if let Some(p) = self.image_file.take() {
            let _ = std::fs::remove_file(p);
        }
    }

    fn spawn_cover(&mut self, image: Option<&[u8]>) -> Result<()> {
        self.stop_child();
        let image_path = if let Some(bytes) = image {
            let p = std::env::temp_dir().join(format!(
                "uulan-privacy-{}-{}.img",
                std::process::id(),
                self.generation.load(SeqCst) + 1
            ));
            std::fs::write(&p, bytes)?;
            // The picture is only the local cover; keep it private to this user.
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600));
            }
            self.image_file = Some(p.clone());
            Some(p)
        } else {
            None
        };
        let exe = std::env::current_exe().map_err(|e| anyhow!("current_exe: {e}"))?;
        let mut cmd = Command::new(exe);
        cmd.arg("--privacy-cover");
        if let Some(p) = &image_path {
            cmd.arg("--privacy-image").arg(p);
        }
        cmd.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let mut child = cmd.spawn().map_err(|e| anyhow!("启动隐私屏窗口：{e}"))?;
        let pid = child.id();
        self.pid = Some(pid);
        let gen = self.generation.fetch_add(1, SeqCst) + 1;
        let generation = self.generation.clone();
        let callback = self.callback.clone();
        thread::spawn(move || {
            let _ = child.wait();
            if generation.load(SeqCst) == gen {
                generation.store(0, SeqCst);
                let f = callback.lock().unwrap().take();
                if let Some(f) = f {
                    f();
                }
            }
        });
        Ok(())
    }
}

impl Privacy for LinuxPrivacy {
    fn cover(
        &mut self,
        image: Option<Vec<u8>>,
        on_hotkey: Box<dyn Fn() + Send + Sync>,
    ) -> Result<String> {
        if !niri_privacy_rule_present() {
            return Err(anyhow!(
                "隐私屏需要在 niri 配置里加 layer-rule（match namespace=\"^uulan-privacy-cover$\"; block-out-from \"screen-capture\"），否则遮罩会被一起录进视频；可运行 linux/install.sh --niri-privacy-rule 添加"
            ));
        }
        *self.callback.lock().unwrap() = Some(on_hotkey);
        self.covered = true;
        self.spawn_cover(image.as_deref())?;
        Ok("niri layer-shell 隐私屏".into())
    }

    fn uncover(&mut self) {
        self.covered = false;
        self.stop_child();
    }

    fn set_image(&mut self, image: Option<Vec<u8>>) {
        if !self.covered || self.pid.is_none() {
            return;
        }
        if let Err(e) = self.spawn_cover(image.as_deref()) {
            uulan_host_core::log(format!("privacy set_image: {e:#}"));
        }
    }

    fn displays_off(&mut self, _screen: Option<(u16, u16, u16)>) -> Result<()> {
        niri_action("power-off-monitors")?;
        self.dark = true;
        Ok(())
    }

    fn displays_on(&mut self) {
        self.dark = false;
        if let Err(e) = niri_action("power-on-monitors") {
            uulan_host_core::log(format!("privacy displays_on: {e:#}"));
        }
    }

    fn keep_off(&mut self) -> Result<()> {
        Ok(())
    }

    fn on(&self) -> (bool, bool) {
        (self.covered, self.dark)
    }
}

impl Drop for LinuxPrivacy {
    fn drop(&mut self) {
        self.stop_child();
    }
}
