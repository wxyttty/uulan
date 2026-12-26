//! Session file connection worker: lazy FileLink, sending/receiving, browsing the host, clipboard
//! clips and pasting files on older hosts. Commands run on one thread so the GTK main loop never
//! blocks on the file socket.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;
use uulan_core::files::{self, Dir, DirList, EventFn, FileEvent, FileLink, PasteStart, Shelf};
use uulan_core::net::InputSender;

pub enum FileCmd {
    SetShelf(Arc<Shelf>),
    AnnounceClip(uulan_core::files::ClipFiles),
    Send(Vec<PathBuf>),
    Paste { paths: Vec<PathBuf>, key: u64 },
    Download(Vec<String>),
    ListDir { path: String, req: u64 },
    Pull,
    FetchClip { clip: u32, request: u64 },
    Cancel(Dir),
    Close,
}

pub enum FileResult {
    Listing {
        req: u64,
        path: String,
        result: Result<DirList, String>,
    },
    ClipFetched {
        clip: u32,
        request: u64,
        result: Result<Vec<PathBuf>, String>,
    },
    PasteStart(PasteStart),
}

pub struct Files {
    tx: Sender<FileCmd>,
    pub events: Arc<Mutex<Vec<FileEvent>>>,
    pub results: Receiver<FileResult>,
}

impl Files {
    pub fn spawn(addr: SocketAddr, token: u32, input: Arc<InputSender>) -> Files {
        let (tx, rx) = mpsc::channel::<FileCmd>();
        let (rtx, rrx) = mpsc::channel::<FileResult>();
        let events = Arc::new(Mutex::new(Vec::<FileEvent>::new()));
        let evq = events.clone();
        thread::Builder::new()
            .name("gui-files".into())
            .spawn(move || {
                let ev: EventFn = {
                    let evq = evq.clone();
                    Arc::new(move |e: FileEvent| {
                        evq.lock().unwrap().push(e);
                    })
                };
                let dest: files::DestFn = Arc::new(files::default_dest);
                let mut link: Option<FileLink> = None;
                let mut shelf: Option<Arc<Shelf>> = None;
                let ensure = |link: &mut Option<FileLink>,
                              shelf: &Option<Arc<Shelf>>,
                              evq: &Arc<Mutex<Vec<FileEvent>>>|
                 -> Option<FileLink> {
                    if let Some(l) = link.as_ref() {
                        if !l.is_closed() {
                            return Some(l.clone());
                        }
                        *link = None;
                    }
                    match FileLink::connect(addr, token, dest.clone(), ev.clone()) {
                        Ok(l) => {
                            if let Some(s) = shelf {
                                l.set_shelf(s.clone());
                            }
                            *link = Some(l.clone());
                            Some(l)
                        }
                        Err(e) => {
                            evq.lock()
                                .unwrap()
                                .push(FileEvent::Notice(format!("无法连接文件通道：{e:#}")));
                            None
                        }
                    }
                };
                while let Ok(cmd) = rx.recv() {
                    match cmd {
                        FileCmd::SetShelf(new_shelf) => {
                            shelf = Some(new_shelf);
                            let _ = ensure(&mut link, &shelf, &evq);
                        }
                        FileCmd::AnnounceClip(clip) => {
                            if ensure(&mut link, &shelf, &evq).is_some() {
                                input.clipboard_files(&clip);
                            }
                        }
                        FileCmd::Send(paths) => {
                            if let Some(l) = ensure(&mut link, &shelf, &evq) {
                                if !l.send(paths) {
                                    evq.lock()
                                        .unwrap()
                                        .push(FileEvent::Notice("文件通道已关闭，无法发送".into()));
                                }
                            }
                        }
                        FileCmd::Paste { paths, key } => {
                            if let Some(l) = ensure(&mut link, &shelf, &evq) {
                                let start = l.paste(paths, key);
                                let _ = rtx.send(FileResult::PasteStart(start));
                            }
                        }
                        FileCmd::Download(paths) => {
                            if let Some(l) = ensure(&mut link, &shelf, &evq) {
                                if !l.download(paths) {
                                    evq.lock()
                                        .unwrap()
                                        .push(FileEvent::Notice("文件通道已关闭，无法下载".into()));
                                }
                            }
                        }
                        FileCmd::ListDir { path, req } => {
                            let result = match ensure(&mut link, &shelf, &evq) {
                                Some(l) => l.list_dir(&path, false, Duration::from_secs(20)),
                                None => Err("文件通道已关闭".into()),
                            };
                            let _ = rtx.send(FileResult::Listing { req, path, result });
                        }
                        FileCmd::Pull => {
                            if ensure(&mut link, &shelf, &evq).is_some() {
                                input.file_pull();
                            }
                        }
                        FileCmd::FetchClip { clip, request } => {
                            if let Some(l) = ensure(&mut link, &shelf, &evq) {
                                let rtx = rtx.clone();
                                thread::Builder::new()
                                    .name("gui-clip-fetch".into())
                                    .spawn(move || {
                                        let rx = l.fetch_clip(clip);
                                        let result = rx
                                            .recv_timeout(Duration::from_secs(600))
                                            .unwrap_or_else(|_| Err("对方电脑没有回应".into()));
                                        let _ = rtx.send(FileResult::ClipFetched {
                                            clip,
                                            request,
                                            result,
                                        });
                                    })
                                    .ok();
                            } else {
                                let _ = rtx.send(FileResult::ClipFetched {
                                    clip,
                                    request,
                                    result: Err("文件通道已关闭".into()),
                                });
                            }
                        }
                        FileCmd::Cancel(dir) => {
                            if let Some(l) = link.as_ref() {
                                l.cancel(dir);
                            }
                        }
                        FileCmd::Close => break,
                    }
                }
                if let Some(l) = link.take() {
                    l.close();
                }
            })
            .expect("spawn gui-files thread");
        Files {
            tx,
            events,
            results: rrx,
        }
    }

    pub fn send(&self, cmd: FileCmd) {
        let _ = self.tx.send(cmd);
    }

    pub fn close(&self) {
        let _ = self.tx.send(FileCmd::Close);
    }
}
