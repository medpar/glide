//! `glide --files-session`: the PC's end of the "files" tunnel, run as the
//! user signed in on the PC (as SSH is). Its stdin and stdout carry
//! `FileMsg` frames from and to the Mac; the first 32 bytes of stdin are
//! the tunnel's seed, which it doesn't need.
//!
//! - Files dropped from the Mac go into the folder under the pointer (an
//!   Explorer window or the desktop), or else Downloads.
//! - Files pasted from the Mac go into a staging folder and onto the
//!   clipboard, so Ctrl+V pastes them anywhere.
//! - Files copied on the PC are announced to the Mac, which fetches them
//!   when someone pastes there.
//! - Mac folders appear as a drive through a WebDAV server on 127.0.0.1.

mod dav;

use anyhow::Result;
use glide_core::files::*;
use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use tracing::{info, warn};

/// Writes frames to the Mac.
#[derive(Clone)]
pub struct Out(Arc<Mutex<Box<dyn Write + Send>>>);

impl Out {
    pub fn send(&self, m: &FileMsg) {
        let mut w = self.0.lock().unwrap();
        let _ = w.write_all(&m.frame()).and_then(|_| w.flush());
    }
}

/// Requests about the shared Mac folders waiting for the Mac's answer.
#[derive(Clone, Default)]
pub struct Pending {
    next: Arc<std::sync::atomic::AtomicU32>,
    waiting: Arc<Mutex<HashMap<u32, tokio::sync::oneshot::Sender<std::result::Result<DriveOk, DriveError>>>>>,
}

/// Asks the Mac about its shared folders.
#[derive(Clone)]
pub struct DriveClient {
    out: Out,
    pending: Pending,
}

impl DriveClient {
    pub async fn call(&self, op: DriveOp) -> std::result::Result<DriveOk, DriveError> {
        let req = self.pending.next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.pending.waiting.lock().unwrap().insert(req, tx);
        self.out.send(&FileMsg::Drive { req, op });
        match tokio::time::timeout(std::time::Duration::from_secs(60), rx).await {
            Ok(Ok(r)) => r,
            _ => {
                self.pending.waiting.lock().unwrap().remove(&req);
                Err(DriveError::Other("the Mac didn't answer".into()))
            }
        }
    }
}

/// Where dropped and pasted files go, and the PC's clipboard.
pub trait Desk: Send + Sync {
    /// The folder under the pointer, else Downloads; and how to name it for people.
    fn drop_folder(&self) -> (PathBuf, String);
    /// A new, empty folder for files pasted from the Mac.
    fn paste_folder(&self) -> PathBuf;
    /// Put files on the clipboard. Returns the clipboard's sequence number after.
    fn set_clipboard_files(&self, paths: &[PathBuf]) -> Result<u32>;
    /// The clipboard's sequence number, and its files if it holds some.
    fn clipboard_files(&self) -> (u32, Option<Vec<PathBuf>>);
    /// Shows `url` (a WebDAV server) as a drive named `label`; returns the drive ("Z:").
    fn map_drive(&self, url_port: u16, label: &str) -> Result<String>;
    fn unmap_drive(&self, drive: &str);
    /// Shows the files to the person at the PC (selects them in Explorer).
    fn reveal(&self, _paths: &[PathBuf]) {}
}

#[cfg(not(windows))]
struct PlainDesk;

#[cfg(not(windows))]
impl Desk for PlainDesk {
    fn drop_folder(&self) -> (PathBuf, String) {
        let dir = std::env::var_os("GLIDE_DROP_DIR").map(PathBuf::from).unwrap_or_else(|| std::env::temp_dir().join("glide-drop"));
        let place = dir.display().to_string();
        (dir, place)
    }
    fn paste_folder(&self) -> PathBuf {
        std::env::temp_dir().join("glide-paste").join(format!("{}", glide_core::now_us()))
    }
    fn set_clipboard_files(&self, _paths: &[PathBuf]) -> Result<u32> {
        Ok(0)
    }
    fn clipboard_files(&self) -> (u32, Option<Vec<PathBuf>>) {
        // A test can offer files with GLIDE_CLIPBOARD_FILES.
        match std::env::var("GLIDE_CLIPBOARD_FILES") {
            Ok(v) if !v.is_empty() => (1, Some(v.split(':').map(PathBuf::from).collect())),
            _ => (0, None),
        }
    }
    fn map_drive(&self, port: u16, _label: &str) -> Result<String> {
        Ok(format!("http://127.0.0.1:{port}/"))
    }
    fn unmap_drive(&self, _drive: &str) {}
}

fn desk() -> Arc<dyn Desk> {
    #[cfg(windows)]
    return Arc::new(crate::win::files::WinDesk::new());
    // The Mac and Linux hosts use their desktop's clipboard and file manager;
    // the synthetic host, and tests, use plain folders.
    #[cfg(target_os = "macos")]
    if let Some(desk) = crate::mac::desk() {
        return desk;
    }
    #[cfg(target_os = "linux")]
    if let Some(desk) = crate::linux::desk() {
        return desk;
    }
    #[cfg(not(windows))]
    return Arc::new(PlainDesk);
}

struct Incoming {
    rx: Receiver,
    purpose: Purpose,
    place: String,
}

pub fn helper_main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_ansi(false)
        .without_time()
        .with_target(false)
        .with_level(false)
        .with_env_filter(tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .init();
    let mut stdin = std::io::stdin().lock();
    let mut seed = [0u8; 32];
    stdin.read_exact(&mut seed)?;
    let out = Out(Arc::new(Mutex::new(Box::new(std::io::stdout()))));
    out.send(&FileMsg::Hello { proto: PROTO, version: env!("CARGO_PKG_VERSION").into() });

    let desk = desk();
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build()?;
    let pending = Pending::default();
    let gates: Arc<Mutex<HashMap<u32, Arc<AckGate>>>> = Default::default();
    let clip: Arc<Mutex<(u64, HashMap<u64, Vec<PathBuf>>, u32)>> = Default::default();
    let mut incoming: HashMap<u32, Incoming> = HashMap::new();
    let mut drive: Option<(String, tokio::task::JoinHandle<()>)> = None;
    cleanup_paste_folders(&*desk);

    // Files copied on the PC: told to the Mac as they change.
    {
        let (out, desk, clip) = (out.clone(), desk.clone(), clip.clone());
        std::thread::spawn(move || {
            let mut seen = u32::MAX;
            let mut announced = false;
            loop {
                let (seq, files) = desk.clipboard_files();
                let own = clip.lock().unwrap().2;
                if seq != seen && seq != own {
                    seen = seq;
                    match files {
                        Some(paths) if !paths.is_empty() => {
                            let entries = top_entries(&paths);
                            let token = {
                                let mut c = clip.lock().unwrap();
                                c.0 += 1;
                                let t = c.0;
                                c.1.clear();
                                c.1.insert(t, paths);
                                t
                            };
                            info!("clipboard: {} file(s) offered to the Mac", entries.len());
                            out.send(&FileMsg::Clipboard { token, entries });
                            announced = true;
                        }
                        _ if announced => {
                            out.send(&FileMsg::Clipboard { token: 0, entries: Vec::new() });
                            announced = false;
                        }
                        _ => {}
                    }
                }
                std::thread::sleep(std::time::Duration::from_millis(400));
            }
        });
    }

    let mut deframer = Deframer::default();
    let mut buf = vec![0u8; 256 * 1024];
    loop {
        let n = match stdin.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };
        deframer.push(&buf[..n]);
        loop {
            let msg = match deframer.next() {
                Ok(Some(Ok(m))) => m,
                Ok(Some(Err(_))) => continue,
                Ok(None) => break,
                Err(e) => {
                    warn!("{e:#}");
                    return Ok(());
                }
            };
            match msg {
                FileMsg::Hello { version, .. } => info!("Mac has Glide {version}"),
                FileMsg::Begin { xfer, purpose, entries } => {
                    let (root, place) = match purpose {
                        Purpose::Paste => (desk.paste_folder(), "clipboard".to_string()),
                        _ => desk.drop_folder(),
                    };
                    let count = entries.iter().filter(|e| !e.path.contains('/')).count();
                    let size: u64 = entries.iter().map(|e| e.size).sum();
                    info!("receiving {count} item(s), {size} bytes, for {purpose:?}");
                    match Receiver::new(&root, entries) {
                        Ok(rx) => {
                            incoming.insert(xfer, Incoming { rx, purpose, place });
                        }
                        Err(e) => out.send(&FileMsg::Cancel { xfer, reason: format!("{e:#}") }),
                    }
                }
                FileMsg::Data { xfer, data } => {
                    let Some(inc) = incoming.get_mut(&xfer) else { continue };
                    match inc.rx.data(&data) {
                        Ok(Some(bytes)) => out.send(&FileMsg::Ack { xfer, bytes }),
                        Ok(None) => {}
                        Err(e) => {
                            if let Some(mut inc) = incoming.remove(&xfer) {
                                inc.rx.abort();
                            }
                            warn!("transfer {xfer} failed: {e:#}");
                            out.send(&FileMsg::Cancel { xfer, reason: format!("{e:#}") });
                        }
                    }
                }
                FileMsg::End { xfer } => {
                    let Some(inc) = incoming.remove(&xfer) else { continue };
                    match inc.rx.finish() {
                        Ok(paths) => {
                            if inc.purpose == Purpose::Paste {
                                match desk.set_clipboard_files(&paths) {
                                    Ok(seq) => clip.lock().unwrap().2 = seq,
                                    Err(e) => {
                                        out.send(&FileMsg::Cancel { xfer, reason: format!("{e:#}") });
                                        continue;
                                    }
                                }
                            } else {
                                desk.reveal(&paths);
                            }
                            info!("transfer {xfer} placed in {}", inc.place);
                            out.send(&FileMsg::Done { xfer, place: inc.place });
                        }
                        Err(e) => out.send(&FileMsg::Cancel { xfer, reason: format!("{e:#}") }),
                    }
                }
                FileMsg::Cancel { xfer, reason } => {
                    if let Some(mut inc) = incoming.remove(&xfer) {
                        inc.rx.abort();
                        info!("the Mac cancelled transfer {xfer}: {reason}");
                    }
                    if let Some(g) = gates.lock().unwrap().remove(&xfer) {
                        g.cancel();
                    }
                }
                FileMsg::Ack { xfer, bytes } => {
                    if let Some(g) = gates.lock().unwrap().get(&xfer) {
                        g.ack(bytes);
                    }
                }
                FileMsg::Done { xfer, .. } => {
                    gates.lock().unwrap().remove(&xfer);
                }
                FileMsg::Fetch { xfer, token } => {
                    let paths = clip.lock().unwrap().1.get(&token).cloned();
                    let Some(paths) = paths else {
                        out.send(&FileMsg::Cancel { xfer, reason: "The PC's clipboard changed".into() });
                        continue;
                    };
                    let gate = Arc::new(AckGate::default());
                    gates.lock().unwrap().insert(xfer, gate.clone());
                    let (out, gates) = (out.clone(), gates.clone());
                    std::thread::spawn(move || {
                        let r = list_sources(&paths)
                            .and_then(|s| send_transfer(xfer, Purpose::Fetched, s, &gate, &mut |m| out.send(&m), &mut |_, _| {}));
                        if let Err(e) = r {
                            gates.lock().unwrap().remove(&xfer);
                            out.send(&FileMsg::Cancel { xfer, reason: format!("{e:#}") });
                        }
                    });
                }
                FileMsg::Share { label, .. } => {
                    if let Some((d, task)) = drive.take() {
                        desk.unmap_drive(&d);
                        task.abort();
                    }
                    let Some(label) = label else {
                        out.send(&FileMsg::Shared { drive: None, error: None });
                        continue;
                    };
                    let client = DriveClient { out: out.clone(), pending: pending.clone() };
                    match rt.block_on(dav::start(client)) {
                        Ok((port, task)) => match desk.map_drive(port, &label) {
                            Ok(d) => {
                                info!("Mac folders shown as {d}");
                                out.send(&FileMsg::Shared { drive: Some(d.clone()), error: None });
                                drive = Some((d, task));
                            }
                            Err(e) => {
                                task.abort();
                                warn!("can't show the Mac's folders: {e:#}");
                                out.send(&FileMsg::Shared { drive: None, error: Some(format!("{e:#}")) });
                            }
                        },
                        Err(e) => out.send(&FileMsg::Shared { drive: None, error: Some(format!("{e:#}")) }),
                    }
                }
                FileMsg::DriveReply { req, result } => {
                    if let Some(tx) = pending.waiting.lock().unwrap().remove(&req) {
                        let _ = tx.send(result);
                    }
                }
                FileMsg::Clipboard { .. } | FileMsg::Shared { .. } | FileMsg::Drive { .. } => {}
            }
        }
    }
    // The Mac has gone.
    if let Some((d, _)) = drive.take() {
        desk.unmap_drive(&d);
    }
    for (_, mut inc) in incoming.drain() {
        inc.rx.abort();
    }
    Ok(())
}

/// The clipboard's files and folders for the Mac to show: top level only,
/// folders with their total size (counted for at most a second).
fn top_entries(paths: &[PathBuf]) -> Vec<Entry> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(1);
    fn total(p: &std::path::Path, deadline: std::time::Instant) -> u64 {
        let Ok(rd) = std::fs::read_dir(p) else { return 0 };
        let mut sum = 0;
        for e in rd.flatten() {
            if std::time::Instant::now() > deadline {
                break;
            }
            match e.metadata() {
                Ok(m) if m.is_dir() => sum += total(&e.path(), deadline),
                Ok(m) => sum += m.len(),
                Err(_) => {}
            }
        }
        sum
    }
    paths
        .iter()
        .filter_map(|p| {
            let m = std::fs::metadata(p).ok()?;
            let name = p.file_name()?.to_string_lossy().to_string();
            let modified = m.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_secs()).unwrap_or(0);
            Some(Entry { path: name, dir: m.is_dir(), size: if m.is_dir() { total(p, deadline) } else { m.len() }, modified })
        })
        .collect()
}

/// Staging folders of pastes more than a day old.
fn cleanup_paste_folders(desk: &dyn Desk) {
    let Some(parent) = desk.paste_folder().parent().map(|p| p.to_path_buf()) else { return };
    let Ok(rd) = std::fs::read_dir(&parent) else { return };
    for e in rd.flatten() {
        let old = e.metadata().and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok()).is_some_and(|age| age.as_secs() > 86_400);
        if old {
            let _ = std::fs::remove_dir_all(e.path());
        }
    }
}
