//! Files and folders on the Linux host for the file connection: where received files go, what
//! the viewer may browse.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use uulan_core::files::{self, Browse, EntryKind, Purpose};

pub struct LinuxFiles;

impl LinuxFiles {
    fn home() -> Option<PathBuf> {
        std::env::var_os("HOME").map(PathBuf::from)
    }
}

impl uulan_host_core::Files for LinuxFiles {
    fn save_dir(&self) -> PathBuf {
        files::default_dest(Purpose::Save)
    }

    fn stage_dir(&self) -> PathBuf {
        files::default_dest(Purpose::Paste)
    }

    fn browse(&self) -> Arc<Browse> {
        Arc::new(Browse::plain(|| {
            let mut out = Vec::new();
            if let Some(home) = LinuxFiles::home() {
                let name = home
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "个人".into());
                out.extend(files::place(&name, &home, EntryKind::Place));
                for (label, sub) in [
                    ("桌面", "Desktop"),
                    ("文稿", "Documents"),
                    ("下载", "Downloads"),
                ] {
                    out.extend(files::place(label, &home.join(sub), EntryKind::Place));
                }
                out.extend(files::place("主目录", &home, EntryKind::Place));
            }
            out.extend(files::place("根目录", Path::new("/"), EntryKind::Drive));
            out
        }))
    }

    fn reveal(&self, p: &Path) {
        let dir = if p.is_dir() {
            p
        } else {
            p.parent().unwrap_or(p)
        };
        let _ = std::process::Command::new("xdg-open")
            .arg(dir)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn();
    }
}
