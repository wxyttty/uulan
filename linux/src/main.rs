//! uulan for Linux.
//!
//! Desktop app by default: the shared GPUI main window (crates/ui) connects to uulan hosts on
//! the LAN or shares this computer. A remote session opens in a native GTK4 window (a child
//! process, `--session-window`). `--host` is the windowless host for systemd services, and
//! `--web` adds the browser viewer to the shared host. `--connect HOST` is a headless
//! receive-only viewer for checking a connection and the stream; `--host-probe` lists what the
//! host found on this machine.

mod audio;
mod avdec;
mod clipboard;
mod cursor_shapes;
mod files;
mod gpui_app;
mod gui_audio;
mod gui_browse;
mod gui_clipboard;
mod gui_decode;
mod gui_files;
mod gui_input;
mod gui_menu;
mod gui_pointer_lock;
mod gui_session;
mod host;
mod input;
mod privacy_cover;
mod regions;
mod session_app;
mod style;
mod vaenc;
mod video;
mod virtual_input;
mod wayland_capture;

use anyhow::{anyhow, bail, Context, Result};
use std::io::Write;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use uulan_core::config;
use uulan_core::headless;
use uulan_core::keymap::KeyMap;
use uulan_core::net::{self, Params};
use uulan_core::proto;
use uulan_host_core::{Host, Options, Server};

const USAGE: &str = "\
usage: uulan-linux                                   desktop app (GPUI main window)
       uulan-linux --gui                             desktop app (same)
       uulan-linux --gui --connect HOST --password PW [--port N] [--display-id N]
                                                     desktop app, session window directly
       uulan-linux --host --password PW [options]    share this computer (service mode)
       uulan-linux --host-probe                      check capture/encoder/input
       uulan-linux --connect HOST [options]          headless test viewer (no window)

  --host                 share this computer's screen (no window)
  --password PW          password viewers need (4 to 32 characters)
  --port N               control port (default 47800; UDP media N+1, discovery N+2)
  --web                  also serve the browser viewer at https://ADDRESS:PORT+3/
  --max-fps N            frame rate cap (default 240)
  --max-kbps N           bitrate cap in kbit/s (default 400000)

  --host-probe           list displays, encoders and input access, then exit

  --connect HOST         receive-only viewer for testing: connect and print stats
  --regions               with --connect: ask a Mac host for local region updates
  --regions-444           with --connect --regions: also request 4:4:4 region updates
  --seconds N            with --connect: exit after N seconds
  --dump FILE            with --connect: write the elementary stream to FILE

  --session-window       internal: one native GTK session window (spawned by the GPUI app)

  --clip-poll            internal helper of the clipboard watcher

Host requirements: a Wayland session with wlr-screencopy and virtual keyboard/pointer (niri,
sway, Hyprland, ...), plus a VAAPI encoder (/dev/dri/renderD*). /dev/uinput is only a fallback for
compositors without virtual devices. Sound comes from the PulseAudio / PipeWire-Pulse default
sink's monitor when available.
";

fn state_dir() -> std::path::PathBuf {
    if let Some(d) = std::env::var_os("XDG_STATE_HOME")
        .map(std::path::PathBuf::from)
        .filter(|p| p.is_absolute())
    {
        return d.join("uulan");
    }
    std::env::var_os("HOME")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join(".local/state/uulan")
}

fn setup_log() {
    let path = state_dir().join("host.log");
    let _ = std::fs::create_dir_all(path.parent().unwrap());
    let file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .ok();
    let file = Mutex::new(file);
    uulan_host_core::set_log(move |msg| {
        let line = format!("[{:10.3}] {msg}", uulan_core::net::now_us() as f64 / 1e6);
        eprintln!("{line}");
        if let Some(f) = file.lock().unwrap().as_mut() {
            let _ = writeln!(f, "{line}");
        }
    });
}

fn emit_exit_error(msg: &str) {
    println!(
        "@@UULAN@@{}",
        serde_json::json!({"event":"exit","error":msg})
    );
    use std::io::Write;
    let _ = std::io::stdout().flush();
}

fn main() {
    // Follow the XDG base directory when the session sets it (config.json lives there too).
    if let Some(x) = std::env::var_os("XDG_CONFIG_HOME")
        .map(std::path::PathBuf::from)
        .filter(|p| p.is_absolute())
    {
        config::set_config_dir(x.join("uulan"));
    }
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "--privacy-cover") {
        let image = opt(&args, "--privacy-image").map(std::path::PathBuf::from);
        if let Err(e) = privacy_cover::run(image.as_deref()) {
            eprintln!("privacy-cover: {e:#}");
            std::process::exit(1);
        }
        return;
    }
    if args.iter().any(|a| a == "--session-window") {
        if let Err(e) = session_app::run(&args) {
            eprintln!("session-window: {e:#}");
            emit_exit_error(&format!("{e:#}"));
            std::process::exit(1);
        }
        return;
    }
    if args.iter().any(|a| a == "--clip-poll") {
        if let Err(e) = clipboard::clip_poll_helper() {
            eprintln!("clip-poll: {e:#}");
            std::process::exit(1);
        }
        return;
    }
    if args.is_empty() {
        if let Err(e) = gpui_app::run(None) {
            eprintln!("error: {e:#}");
            std::process::exit(1);
        }
        return;
    }
    if args.iter().any(|a| a == "-h" || a == "--help") {
        print!("{USAGE}");
        return;
    }
    if let Err(e) = run(&args) {
        eprintln!("error: {e:#}");
        std::process::exit(1);
    }
}

fn run(args: &[String]) -> Result<()> {
    if args.is_empty()
        || (args.iter().any(|a| a == "--gui") && !args.iter().any(|a| a == "--connect"))
    {
        return gpui_app::run(None);
    }
    if args.iter().any(|a| a == "--gui") {
        let i = args.iter().position(|a| a == "--connect").unwrap();
        let host = args
            .get(i + 1)
            .cloned()
            .with_context(|| "--connect needs a host address")?;
        let port: u16 = opt(&args, "--port")
            .map(|s| s.parse())
            .transpose()
            .context("--port")?
            .unwrap_or(proto::DEFAULT_PORT);
        let password = opt(&args, "--password")
            .map(String::from)
            .with_context(|| "--gui --connect needs --password PW")?;
        let display_id: u32 = opt(&args, "--display-id")
            .map(|s| s.parse())
            .transpose()
            .context("--display-id")?
            .unwrap_or(0);
        return gpui_app::run(Some(gpui_app::InitialConnect {
            host,
            port,
            password,
            display_id,
        }));
    }
    if args.iter().any(|a| a == "--host-probe") {
        return probe();
    }
    if args.iter().any(|a| a == "--host") {
        return run_host(&args[1..]);
    }
    let connect_at = args.iter().position(|a| a == "--connect");
    if let Some(i) = connect_at {
        let host = args
            .get(i + 1)
            .cloned()
            .with_context(|| "--connect needs a host address")?;
        return run_viewer(&host, args);
    }
    bail!("nothing to do\n\n{USAGE}");
}

fn opt<'a>(args: &'a [String], name: &str) -> Option<&'a str> {
    args.iter()
        .position(|a| a == name)
        .and_then(|i| args.get(i + 1))
        .map(String::as_str)
}

fn flag(args: &[String], name: &str) -> bool {
    args.iter().any(|a| a == name)
}

fn probe() -> Result<()> {
    println!(
        "WAYLAND_DISPLAY = {:?}",
        std::env::var("WAYLAND_DISPLAY").unwrap_or_default()
    );
    match wayland_capture::list_outputs() {
        Ok(outs) => {
            for o in &outs {
                println!(
                    "display {}: {} {}x{}@{} Hz at logical ({}, {}) {}x{} scale {:.2}{}",
                    o.info.id,
                    o.connector,
                    o.info.width,
                    o.info.height,
                    (o.refresh_mhz + 500) / 1000,
                    o.logical.0,
                    o.logical.1,
                    o.logical.2,
                    o.logical.3,
                    o.scale,
                    if o.info.main { " (main)" } else { "" }
                );
            }
            if outs.is_empty() {
                println!("no outputs");
            }
        }
        Err(e) => println!("capture: {e:#}"),
    }
    match vaenc::find_device() {
        Ok((dev, hevc)) => {
            println!(
                "encoder: VAAPI on {dev}, H.264 yes, HEVC {}",
                if hevc { "yes" } else { "no" }
            );
            // A short real encode proves the encoder opens and produces packets.
            match vaenc::Encoder::new(true, &dev, (64, 64), (64, 64), 30, 1000)
                .or_else(|_| vaenc::Encoder::new(false, &dev, (64, 64), (64, 64), 30, 1000))
            {
                Ok(mut enc) => {
                    let src = vec![0x80u8; 64 * 64 * 4];
                    let mut n = 0;
                    let mut key = false;
                    let r = enc.encode(&src, 64 * 4, true, 0, &mut |d, k| {
                        n += d.len();
                        key |= k;
                    });
                    match r {
                        Ok(()) => println!("encoder test: {n} bytes, keyframe {key}"),
                        Err(e) => println!("encoder test failed: {e:#}"),
                    }
                }
                Err(e) => println!("encoder test: {e:#}"),
            }
        }
        Err(e) => println!("encoder: {e:#}"),
    }
    let wl_input = wayland_capture::list_outputs().ok().and_then(|outs| {
        let scope = outs
            .iter()
            .find(|o| o.info.main)
            .or_else(|| outs.first())?
            .logical;
        let bounds = wayland_capture::logical_bounds(&outs)?;
        Some((bounds, scope))
    });
    let mut wl_ok = false;
    if let Some((bounds, scope)) = wl_input {
        match virtual_input::WaylandVirtualInput::new(bounds, scope) {
            Ok(_) => {
                println!("input: Wayland virtual keyboard + pointer");
                wl_ok = true;
            }
            Err(e) => println!("input: Wayland virtual devices unavailable ({e:#})"),
        }
    }
    if !wl_ok {
        match std::fs::OpenOptions::new().write(true).open("/dev/uinput") {
            Ok(_) => println!("input: /dev/uinput writable"),
            Err(e) => println!("input: /dev/uinput not writable ({e}); load the uinput module and allow access with a udev rule"),
        }
    }
    for hevc in [false, true] {
        match crate::avdec::Decoder::new(hevc) {
            Ok(d) => println!(
                "viewer decode: {} {}",
                if hevc { "HEVC" } else { "H.264" },
                if d.is_hw() {
                    "VAAPI hardware"
                } else {
                    "software"
                }
            ),
            Err(e) => println!(
                "viewer decode: {} unavailable ({e:#})",
                if hevc { "HEVC" } else { "H.264" }
            ),
        }
    }
    match clipboard::current_files() {
        v if v.is_empty() => println!("clipboard: no copied files"),
        v => println!("clipboard: {} copied file(s)", v.len()),
    }
    Ok(())
}

fn run_host(args: &[String]) -> Result<()> {
    let password = opt(args, "--password")
        .map(String::from)
        .or_else(|| std::env::var("UULAN_HOST_PASSWORD").ok())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow!("--host needs --password PW (or UULAN_HOST_PASSWORD)"))?;
    config::check_password(&password).map_err(|e| anyhow!("{e}"))?;
    let port: u16 = opt(args, "--port")
        .map(|s| s.parse())
        .transpose()
        .context("--port")?
        .unwrap_or(proto::DEFAULT_PORT);
    let max_fps: u32 = opt(args, "--max-fps")
        .map(|s| s.parse())
        .transpose()
        .context("--max-fps")?
        .unwrap_or(240);
    let max_kbps: u32 = opt(args, "--max-kbps")
        .map(|s| s.parse())
        .transpose()
        .context("--max-kbps")?
        .unwrap_or(400_000);
    let web = flag(args, "--web");
    setup_log();
    let host = Arc::new(host::LinuxHost::new()?);
    for d in host.displays() {
        println!(
            "display {}: {} {}x{}{}",
            d.id,
            d.name,
            d.width,
            d.height,
            if d.main { " (main)" } else { "" }
        );
    }
    let opts = Options {
        port,
        password,
        max_fps,
        max_kbps,
        telemetry_log: std::env::var_os("UULAN_TELEMETRY_LOG").map(std::path::PathBuf::from),
        ..Default::default()
    };
    let server = Server::start(host, opts)?;
    server.set_on_status(|s| match s {
        Some(st) => println!(
            "viewer {} connected: {}x{} @ {} fps, {} kbps, display {}",
            st.peer, st.size.0, st.size.1, st.fps, st.kbps, st.display
        ),
        None => println!("viewer disconnected"),
    });
    let mut gateway = None;
    if web {
        let dir =
            config::data_dir().ok_or_else(|| anyhow!("no config directory (HOME not set)"))?;
        let switch = uulan_web::Gateway::start(server.clone(), &dir)?;
        let p = switch.port();
        println!("web viewer: https://127.0.0.1:{p}/  (or the LAN address of this computer)");
        gateway = Some(switch);
    }
    println!(
        "host listening: TCP {port}, UDP {}, discovery {}",
        port + 1,
        port + 2
    );
    println!("press Ctrl+C to stop");
    let _keep = gateway;
    loop {
        std::thread::sleep(Duration::from_secs(3600));
    }
}

fn run_viewer(host: &str, args: &[String]) -> Result<()> {
    let port: u16 = opt(args, "--port")
        .map(|s| s.parse())
        .transpose()
        .context("--port")?
        .unwrap_or(proto::DEFAULT_PORT);
    let password = opt(args, "--password").unwrap_or("").to_string();
    let seconds: Option<u64> = opt(args, "--seconds")
        .map(|s| s.parse())
        .transpose()
        .context("--seconds")?;
    let dump = opt(args, "--dump").map(|s| s.to_string());
    let params = Params {
        width: 0,
        height: 0,
        fps: opt(args, "--fps")
            .map(|s| s.parse())
            .transpose()
            .context("--fps")?
            .unwrap_or(60),
        bitrate_kbps: opt(args, "--bitrate")
            .map(|s| s.parse())
            .transpose()
            .context("--bitrate")?
            .unwrap_or(20_000),
        hevc: flag(args, "--hevc"),
        prefer_hevc: flag(args, "--auto-hevc"),
        chroma_444: flag(args, "--regions-444"),
        cursor_in_video: true,
        audio: !flag(args, "--no-audio"),
        clipboard: flag(args, "--clipboard"),
        display_id: opt(args, "--display")
            .map(|s| s.parse())
            .transpose()
            .context("--display")?
            .unwrap_or(0),
        password,
        keys: KeyMap::DIRECT,
        viewport: None,
        screen: None,
        regions: flag(args, "--regions"),
        sharp_pointer: false,
        resume_privacy: false,
        second_screen: None,
    };
    let client = net::connect(host, port, &params)?;
    client.signal_video_ready();
    let i = &client.info;
    eprintln!(
        "connected to {}: {}x{} @ {} fps, {} kbps ({}){}",
        i.host_name,
        i.width,
        i.height,
        i.fps,
        i.bitrate_kbps,
        net::stream_name(i.hevc, i.chroma_444, i.regions),
        if i.audio { ", audio" } else { "" }
    );
    let again = |resume: bool| {
        let p = Params {
            resume_privacy: resume,
            ..params.clone()
        };
        net::connect(host, port, &p)
    };
    headless::run(
        client,
        &headless::HeadlessOptions {
            dump,
            seconds,
            second_screen: false,
        },
        again,
    )
}
