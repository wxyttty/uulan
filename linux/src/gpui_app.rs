//! The Linux desktop main window is the shared GPUI window (crates/ui). Viewer sessions open
//! in a separate native GTK session window (`--session-window`), and this computer's host runs
//! as the existing `--host` child process.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use uulan_core::config::{self, Config};
use uulan_core::proto::{self, OS_WINDOWS};
use uulan_core::session::{SessionCtl, SessionEnd, SessionRequest};
use uulan_ui::{Diagnostics, HostBackend, Platform};

pub struct InitialConnect {
    pub host: String,
    pub port: u16,
    pub password: String,
    pub display_id: u32,
}

fn hostname() -> String {
    let mut buf = [0u8; 256];
    let r = unsafe { libc::gethostname(buf.as_mut_ptr() as *mut libc::c_char, buf.len()) };
    if r == 0 {
        let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
        String::from_utf8_lossy(&buf[..end]).into_owned()
    } else {
        "Linux".into()
    }
}

fn state_dir() -> PathBuf {
    if let Some(d) = std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
    {
        return d.join("uulan");
    }
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join(".local/state/uulan")
}

/// Linux fork repository used for update checks (overridable with `UULAN_UPDATE_REPO`).
pub const UPDATE_REPO: &str = "wxyttty/uulan";

pub fn run(initial: Option<InitialConnect>) -> anyhow::Result<()> {
    if std::env::var_os("UULAN_UPDATE_REPO").is_none() {
        std::env::set_var("UULAN_UPDATE_REPO", UPDATE_REPO);
    }
    // No tray in the Linux build: closing the main window quits instead of hiding (the setting
    // still exists for Windows/macOS; Linux ignores it when closing).
    Config::update(|c| {
        if c.ui.close_to_tray {
            c.ui.close_to_tray = false;
        }
    });
    let connect = initial.map(|i| {
        let cfg = Config::load();
        let found = uulan_core::discovery::probe(&i.host, i.port, Duration::from_millis(500));
        SessionRequest {
            addr: i.host,
            port: i.port,
            password: i.password,
            display_id: i.display_id,
            native: found.as_ref().and_then(|f| {
                f.displays
                    .iter()
                    .find(|d| d.id == i.display_id)
                    .or_else(|| f.displays.iter().find(|d| d.main))
                    .map(|d| (d.width as u32, d.height as u32))
            }),
            host_os: found.as_ref().map(|f| f.os),
            settings: cfg.settings,
            hevc_available: true,
            size_override: None,
            bitrate_override: None,
            screen: None,
        }
    });
    let platform = Platform {
        device_name: hostname(),
        os: OS_WINDOWS,
        hevc_available: Arc::new(|| crate::avdec::Decoder::new(true).is_ok()),
        run_session: Arc::new(run_session),
        host: Some(Arc::new(LinuxHostBackend::new())),
        session_command: None,
        diagnostics: Arc::new(|| Diagnostics {
            log_dirs: vec![("", state_dir())],
            system: format!(
                "{} {} ({})",
                std::env::consts::OS,
                std::env::consts::ARCH,
                hostname()
            ),
            save_dir: None,
        }),
    };
    let launch = uulan_ui::Launch {
        connect,
        background: false,
        on_ready: None,
    };
    uulan_ui::run(platform, launch);
    Ok(())
}

// ---- viewer sessions in a native GTK window child process ----

#[derive(Default)]
struct ChildInfo {
    host_name: Option<String>,
    host_id: Option<String>,
    host_os: Option<u8>,
    display_id: Option<u32>,
    displays: Vec<proto::DisplayInfo>,
    error: Option<String>,
}

fn run_session(mut req: SessionRequest, ctl: SessionCtl) -> SessionEnd {
    // Linux now composes region updates; old configs saved by the previous GTK launcher had
    // them forced off because that viewer could not.
    req.settings.regions = true;
    let exe = match std::env::current_exe() {
        Ok(e) => e,
        Err(e) => {
            return SessionEnd {
                settings: req.settings,
                display_id: req.display_id,
                host_name: None,
                host_id: None,
                displays: Vec::new(),
                host_os: None,
                error: Some(format!("无法启动会话窗口：{e}")),
            }
        }
    };
    let mut cmd = Command::new(exe);
    cmd.arg("--session-window")
        .arg("--addr")
        .arg(&req.addr)
        .arg("--port")
        .arg(req.port.to_string())
        .arg("--password")
        .arg(&req.password)
        .arg("--display-id")
        .arg(req.display_id.to_string());
    if let Some(os) = req.host_os {
        cmd.arg("--host-os").arg(os.to_string());
    }
    if let Some((w, h)) = req.native {
        cmd.arg("--native").arg(format!("{w}x{h}"));
    }
    if let Some((w, h, pct)) = req.screen {
        cmd.arg("--screen").arg(format!("{w}x{h}@{pct}"));
    }
    if let Some((w, h)) = req.size_override {
        cmd.arg("--size-override").arg(format!("{w}x{h}"));
    }
    if let Some(k) = req.bitrate_override {
        cmd.arg("--bitrate").arg(k.to_string());
    }
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            return SessionEnd {
                settings: req.settings,
                display_id: req.display_id,
                host_name: None,
                host_id: None,
                displays: Vec::new(),
                host_os: None,
                error: Some(format!("无法启动会话窗口：{e}")),
            }
        }
    };
    if let Some(mut stdin) = child.stdin.take() {
        if let Ok(bytes) = serde_json::to_vec(&req.settings) {
            let _ = stdin.write_all(&bytes);
        }
    }
    let info = Arc::new(Mutex::new(ChildInfo::default()));
    let latest_settings = Arc::new(Mutex::new(req.settings.clone()));
    let reader = child.stdout.take().and_then(|out| {
        let info = info.clone();
        let latest_settings = latest_settings.clone();
        let (ctl, notify) = (ctl.clone(), ctl.notify.clone());
        std::thread::Builder::new()
            .name("session-events".into())
            .spawn(move || {
                for line in BufReader::new(out).lines().map_while(Result::ok) {
                    let Some(rest) = line.strip_prefix("@@UULAN@@") else {
                        continue;
                    };
                    let Ok(v) = serde_json::from_str::<serde_json::Value>(rest) else {
                        continue;
                    };
                    match v["event"].as_str().unwrap_or("") {
                        "connected" => {
                            let mut i = info.lock().unwrap();
                            i.host_name = v["host_name"].as_str().map(str::to_string);
                            i.host_id = v["host_id"].as_str().map(str::to_string);
                            i.host_os = v["host_os"].as_u64().map(|x| x as u8);
                            if let Some(id) = v["display_id"].as_u64() {
                                i.display_id = Some(id as u32);
                            }
                            i.displays = v["displays"]
                                .as_array()
                                .map(|a| {
                                    a.iter()
                                        .filter_map(|d| {
                                            Some(proto::DisplayInfo {
                                                id: d["id"].as_u64()? as u32,
                                                width: d["width"].as_u64()? as u16,
                                                height: d["height"].as_u64()? as u16,
                                                main: d["main"].as_bool().unwrap_or(false),
                                                name: d["name"].as_str().unwrap_or("").to_string(),
                                            })
                                        })
                                        .collect()
                                })
                                .unwrap_or_default();
                            drop(i);
                            ctl.connected.store(true, Ordering::Relaxed);
                            if let Some(os) = v["host_os"].as_u64() {
                                *ctl.host_os.lock().unwrap() = Some(os as u8);
                            }
                            if let Some(id) = v["display_id"].as_u64() {
                                ctl.notify_display_picked(id as u32);
                            }
                            if let Some(f) = &notify {
                                f();
                            }
                        }
                        "settings_saved" => {
                            let before: Result<uulan_core::config::Settings, _> =
                                serde_json::from_value(v["before"].clone());
                            let after: Result<uulan_core::config::Settings, _> =
                                serde_json::from_value(v["after"].clone());
                            if let (Ok(before), Ok(after)) = (before, after) {
                                *latest_settings.lock().unwrap() = after.clone();
                                if let Some(f) = &ctl.settings_saved {
                                    f(&before, &after);
                                }
                            }
                        }
                        "exit" => {
                            if let Some(e) = v["error"].as_str() {
                                if !e.is_empty() {
                                    info.lock().unwrap().error = Some(e.to_string());
                                }
                            }
                        }
                        _ => {}
                    }
                }
            })
            .ok()
    });
    // Poll for stop requests and child exit (the GTK session window keeps running until closed).
    loop {
        if ctl.stop.load(Ordering::Relaxed) {
            let _ = child.kill();
            break;
        }
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) => std::thread::sleep(Duration::from_millis(30)),
            Err(_) => break,
        }
    }
    let _ = child.wait();
    if let Some(h) = reader {
        let _ = h.join();
    }
    let i = info.lock().unwrap();
    let settings = latest_settings.lock().unwrap().clone();
    SessionEnd {
        settings,
        display_id: i.display_id.unwrap_or(req.display_id),
        host_name: i.host_name.clone(),
        host_id: i.host_id.clone(),
        displays: i.displays.clone(),
        host_os: i.host_os,
        error: i.error.clone(),
    }
}

// ---- this computer as a host: the existing --host child process ----

#[derive(Default)]
struct HostState {
    child: Option<Child>,
    port: u16,
    password: String,
    web: bool,
}

pub struct LinuxHostBackend {
    state: Mutex<HostState>,
}

impl LinuxHostBackend {
    pub fn new() -> Self {
        Self {
            state: Mutex::new(HostState {
                port: proto::DEFAULT_PORT,
                ..Default::default()
            }),
        }
    }

    fn start_child(&self) -> Result<(), String> {
        let mut st = self.state.lock().unwrap();
        if let Some(mut c) = st.child.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
        config::check_password(&st.password).map_err(str::to_string)?;
        let exe = std::env::current_exe().map_err(|e| format!("无法定位 uulan-linux：{e}"))?;
        let mut cmd = Command::new(exe);
        cmd.arg("--host")
            .arg("--password")
            .arg(&st.password)
            .arg("--port")
            .arg(st.port.to_string());
        if st.web {
            cmd.arg("--web");
        }
        cmd.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        unsafe {
            cmd.pre_exec(|| {
                libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
                Ok(())
            });
        }
        let child = cmd.spawn().map_err(|e| format!("启动共享失败：{e}"))?;
        st.child = Some(child);
        Ok(())
    }

    fn kill_child(&self) {
        let mut st = self.state.lock().unwrap();
        if let Some(mut c) = st.child.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

impl Drop for LinuxHostBackend {
    fn drop(&mut self) {
        self.kill_child();
    }
}

impl HostBackend for LinuxHostBackend {
    fn start(
        &self,
        port: u16,
        password: &str,
        on_status: Box<dyn Fn(Option<String>) + Send + Sync>,
    ) -> anyhow::Result<()> {
        {
            let mut st = self.state.lock().unwrap();
            st.port = port;
            st.password = password.to_string();
        }
        self.start_child().map_err(anyhow::Error::msg)?;
        on_status(None);
        Ok(())
    }

    fn stop(&self) {
        self.kill_child();
    }

    fn disconnect(&self) {
        if self.state.lock().unwrap().child.is_some() {
            let _ = self.start_child();
        }
    }

    fn set_password(&self, password: &str) {
        let mut st = self.state.lock().unwrap();
        st.password = password.to_string();
        let running = st.child.is_some();
        drop(st);
        if running {
            let _ = self.start_child();
        }
    }

    fn set_web(&self, on: bool) -> Result<Option<u16>, String> {
        let mut st = self.state.lock().unwrap();
        st.web = on;
        let port = st.port;
        let running = st.child.is_some();
        drop(st);
        if running {
            self.start_child()?;
        }
        Ok(on.then_some(port + 3))
    }

    fn has_web(&self) -> bool {
        true
    }
}
