//! Builds the native pieces against the system's FFmpeg (libavcodec, libavutil, libswscale)
//! and PulseAudio client libraries: `native/vaenc.c` (VAAPI encode + BGRA -> NV12 scaling) and
//! `native/avdec.c` (viewer-side software decode + YUV -> BGRA).

use std::process::Command;

fn pkg(args: &[&str]) -> String {
    let out = Command::new("pkg-config")
        .args(args)
        .output()
        .expect("running pkg-config (install pkgconf and the -dev packages)");
    assert!(
        out.status.success(),
        "pkg-config {} failed: {}",
        args.join(" "),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=native/vaenc.c");
    println!("cargo:rerun-if-changed=native/avdec.c");
    println!("cargo:rerun-if-changed=native/wlpointer.c");
    println!("cargo:rerun-if-changed=native/proto/pointer-constraints-unstable-v1-protocol.c");
    println!("cargo:rerun-if-changed=native/proto/relative-pointer-unstable-v1-protocol.c");
    let cflags = pkg(&[
        "--cflags",
        "libavcodec",
        "libavutil",
        "libswscale",
        "libpulse-simple",
        "libpulse",
    ]);
    let libs = pkg(&[
        "--libs",
        "libavcodec",
        "libavutil",
        "libswscale",
        "libpulse-simple",
        "libpulse",
    ]);
    println!("cargo:rerun-if-changed=build.rs");
    let gtk_cflags = pkg(&["--cflags", "gtk4"]);
    let mut cc = cc::Build::new();
    cc.file("native/vaenc.c")
        .file("native/avdec.c")
        .file("native/wlpointer.c")
        .file("native/proto/pointer-constraints-unstable-v1-protocol.c")
        .file("native/proto/relative-pointer-unstable-v1-protocol.c")
        .include("native")
        .warnings(true);
    for f in cflags
        .split_whitespace()
        .chain(gtk_cflags.split_whitespace())
    {
        // pkg-config gives -I flags; cc has flags() for everything.
        cc.flag(f);
    }
    cc.compile("uulan_linux_native");
    // gtk4-layer-shell must be linked before libwayland-client (its header's linking note).
    println!("cargo:rustc-link-arg=-lgtk4-layer-shell");
    println!("cargo:rustc-link-arg=-lwayland-client");
    for l in libs.split_whitespace() {
        println!("cargo:rustc-link-arg={l}");
    }
    println!("cargo:rustc-link-arg=-lxkbcommon");
    // Identical-code folding (lld) only for the shipped binary: it shrinks the image by a few
    // percent, but the linker may merge functions whose addresses are compared, so dev builds
    // keep every symbol intact.
    if std::env::var("PROFILE").as_deref() == Ok("release") {
        println!("cargo:rustc-link-arg=-Wl,--icf=all");
    }
}
