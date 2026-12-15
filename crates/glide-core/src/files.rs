//! The "files" tunnel (1.3.0): files dropped or pasted from the Mac onto the
//! PC, files copied on the PC and pasted on the Mac, and a Mac folder shared
//! with the PC as a drive.
//!
//! It runs in its own tunnel (`Msg::OpenTunnel { service: "files" }`), so a
//! big copy never sits in front of the picture or a key press. Inside the
//! tunnel, both ends send `FileMsg` frames: a little-endian u32 length, then
//! the message in postcard. Unknown messages are skipped, so either end may
//! add new ones later.

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};

pub const SERVICE: &str = "files";

/// Bumped when this protocol changes in a way the other end must know about.
pub const PROTO: u16 = 1;

/// Bytes of file data per `Data` message.
pub const CHUNK: usize = 256 * 1024;

/// A sender keeps at most this many bytes unacknowledged, so a large copy
/// never piles up in memory or in front of the other end's replies.
pub const WINDOW: u64 = 8 << 20;

/// The receiver acknowledges after taking this many bytes.
pub const ACK_EVERY: u64 = 1 << 20;

/// Largest frame either end accepts.
pub const MAX_FRAME: usize = 4 << 20;

/// One file or folder of a transfer. Folders come before what they hold.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// Relative path with '/' between parts, e.g. "Photos/IMG_0001.jpg".
    pub path: String,
    pub dir: bool,
    pub size: u64,
    /// Last change, seconds since 1970.
    pub modified: u64,
}

/// What the receiving PC does with a transfer from the Mac.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub enum Purpose {
    /// Dropped on the PC's screen: into the folder under the pointer (an
    /// Explorer window or the desktop), into the app under the pointer, or
    /// else into Downloads.
    Drop,
    /// ⌘V on the PC: put the files on the PC's clipboard, then paste.
    Paste,
    /// Files the Mac asked for (`Fetch`): kept where the Mac wants them.
    Fetched,
}

/// Facts about a file or folder of the shared folder.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Meta {
    pub dir: bool,
    pub size: u64,
    pub modified: u64,
    pub created: u64,
    pub read_only: bool,
}

/// A request from the PC about the shared Mac folder. Paths are relative to
/// the shared folder, '/' between parts, "" for the folder itself.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub enum DriveOp {
    Stat { path: String },
    List { path: String },
    Read { path: String, offset: u64, len: u32 },
    /// Writes at `offset`, creating the file if needed; `truncate` empties it first.
    Write { path: String, offset: u64, data: Vec<u8>, truncate: bool },
    SetLen { path: String, len: u64 },
    MakeDir { path: String },
    Delete { path: String },
    Rename { from: String, to: String, replace: bool },
    SetModified { path: String, modified: u64 },
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub enum DriveOk {
    Done,
    Meta(Meta),
    List(Vec<(String, Meta)>),
    Data(Vec<u8>),
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub enum DriveError {
    NotFound,
    Exists,
    Denied,
    NotEmpty,
    ReadOnly,
    Other(String),
}

impl std::fmt::Display for DriveError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DriveError::NotFound => write!(f, "not found"),
            DriveError::Exists => write!(f, "already exists"),
            DriveError::Denied => write!(f, "permission denied"),
            DriveError::NotEmpty => write!(f, "folder not empty"),
            DriveError::ReadOnly => write!(f, "the folder is shared read-only"),
            DriveError::Other(s) => write!(f, "{s}"),
        }
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub enum FileMsg {
    /// First message from each end.
    Hello { proto: u16, version: String },

    // ---- transfers, either way ----
    /// The sender starts transfer `xfer`: its entries, then their bytes in order.
    Begin { xfer: u32, purpose: Purpose, entries: Vec<Entry> },
    /// The next bytes of the transfer.
    Data { xfer: u32, data: Vec<u8> },
    /// Every byte has been sent.
    End { xfer: u32 },
    /// Receiver → sender: bytes taken so far.
    Ack { xfer: u32, bytes: u64 },
    /// Either end gives up on the transfer.
    Cancel { xfer: u32, reason: String },
    /// Receiver → sender: the files are in place; `place` says where, for people.
    Done { xfer: u32, place: String },

    // ---- files copied on the PC ----
    /// PC → Mac: the PC's clipboard holds these files and folders (top level
    /// only, sizes of folders are their totals), or none.
    Clipboard { token: u64, entries: Vec<Entry> },
    /// Mac → PC: send clipboard `token`'s files as transfer `xfer`.
    Fetch { xfer: u32, token: u64 },

    // ---- the shared Mac folder ----
    /// Mac → PC: show this Mac folder on the PC as a drive named `label`, or
    /// stop (`None`).
    Share { label: Option<String>, read_only: bool },
    /// PC → Mac: where the shared folder appears ("Z:"), or why it doesn't.
    Shared { drive: Option<String>, error: Option<String> },
    /// PC → Mac: a request about the shared folder.
    Drive { req: u32, op: DriveOp },
    /// Mac → PC: its answer.
    DriveReply { req: u32, result: Result<DriveOk, DriveError> },
}

impl FileMsg {
    /// The frame for this message: length, then postcard.
    pub fn frame(&self) -> Vec<u8> {
        let body = postcard::to_allocvec(self).expect("FileMsg serialises");
        let mut out = Vec::with_capacity(4 + body.len());
        out.extend_from_slice(&(body.len() as u32).to_le_bytes());
        out.extend_from_slice(&body);
        out
    }

    pub fn decode(b: &[u8]) -> Result<FileMsg> {
        Ok(postcard::from_bytes(b)?)
    }
}

/// Splits a byte stream into frames.
#[derive(Default)]
pub struct Deframer {
    buf: Vec<u8>,
}

impl Deframer {
    pub fn push(&mut self, b: &[u8]) {
        self.buf.extend_from_slice(b);
    }

    /// The next complete frame's message. `Ok(None)` while incomplete; an
    /// unknown message comes back as `Some(Err)` and is skipped.
    pub fn next(&mut self) -> Result<Option<Result<FileMsg>>> {
        if self.buf.len() < 4 {
            return Ok(None);
        }
        let n = u32::from_le_bytes(self.buf[..4].try_into().unwrap()) as usize;
        if n > MAX_FRAME {
            bail!("file message of {n} bytes is too large");
        }
        if self.buf.len() < 4 + n {
            return Ok(None);
        }
        let m = FileMsg::decode(&self.buf[4..4 + n]);
        self.buf.drain(..4 + n);
        Ok(Some(m))
    }
}

/// A relative path from the other end, checked: no absolute paths, no "..",
/// no empty or "." parts, no characters Windows can't store. Returns its parts.
pub fn safe_parts(path: &str) -> Result<Vec<String>> {
    if path.is_empty() {
        return Ok(Vec::new());
    }
    let mut parts = Vec::new();
    for p in path.split('/') {
        if p.is_empty() || p == "." || p == ".." {
            bail!("unsafe path {path:?}");
        }
        if p.chars().any(|c| matches!(c, '\\' | ':' | '\0') || (c as u32) < 32) {
            bail!("unsafe path {path:?}");
        }
        parts.push(p.to_string());
    }
    Ok(parts)
}

/// A name the PC can store: characters Windows refuses become "_", and names
/// Windows reserves get a "_" in front.
pub fn windows_name(name: &str) -> String {
    let mut s: String = name.chars().map(|c| if matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') || (c as u32) < 32 { '_' } else { c }).collect();
    while s.ends_with(' ') || s.ends_with('.') {
        s.pop();
    }
    if s.is_empty() {
        s = "_".into();
    }
    let stem = s.split('.').next().unwrap_or("").to_ascii_uppercase();
    let reserved = ["CON", "PRN", "AUX", "NUL"].contains(&stem.as_str())
        || ((stem.starts_with("COM") || stem.starts_with("LPT")) && stem.len() == 4 && stem.as_bytes()[3].is_ascii_digit());
    if reserved { format!("_{s}") } else { s }
}

/// "name.ext", "name (2).ext", "name (3).ext"…: the first that `taken` says is free.
pub fn unique_name(name: &str, mut taken: impl FnMut(&str) -> bool) -> String {
    if !taken(name) {
        return name.to_string();
    }
    let (stem, ext) = match name.rfind('.') {
        Some(i) if i > 0 => (&name[..i], &name[i..]),
        _ => (name, ""),
    };
    for n in 2.. {
        let candidate = format!("{stem} ({n}){ext}");
        if !taken(&candidate) {
            return candidate;
        }
    }
    unreachable!()
}

/// Sends a transfer's bytes no faster than the receiver takes them.
#[derive(Debug, Default)]
pub struct Window {
    pub sent: u64,
    pub acked: u64,
}

impl Window {
    pub fn may_send(&self) -> bool {
        self.sent.saturating_sub(self.acked) < WINDOW
    }
}

/// Lets a sender wait for the receiver's acknowledgements.
#[derive(Default)]
pub struct AckGate {
    acked: std::sync::Mutex<u64>,
    cv: std::sync::Condvar,
    cancelled: std::sync::atomic::AtomicBool,
}

impl AckGate {
    pub fn ack(&self, bytes: u64) {
        let mut a = self.acked.lock().unwrap();
        *a = (*a).max(bytes);
        self.cv.notify_all();
    }

    pub fn cancel(&self) {
        self.cancelled.store(true, std::sync::atomic::Ordering::SeqCst);
        self.cv.notify_all();
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Blocks until `sent` bytes leave room in the window. Fails when
    /// cancelled, or when the receiver takes nothing for a minute.
    pub fn wait(&self, sent: u64) -> Result<()> {
        let mut a = self.acked.lock().unwrap();
        let mut last = *a;
        let mut since = std::time::Instant::now();
        while sent.saturating_sub(*a) >= WINDOW {
            if self.is_cancelled() {
                bail!("cancelled");
            }
            if *a != last {
                last = *a;
                since = std::time::Instant::now();
            }
            if since.elapsed() > std::time::Duration::from_secs(60) {
                bail!("the other computer stopped taking the files");
            }
            a = self.cv.wait_timeout(a, std::time::Duration::from_millis(500)).unwrap().0;
        }
        if self.is_cancelled() {
            bail!("cancelled");
        }
        Ok(())
    }
}

fn unix_secs(t: std::io::Result<std::time::SystemTime>) -> u64 {
    t.ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_secs()).unwrap_or(0)
}

/// The entries of a transfer of `paths` (files and folders, each at the top
/// level), each file with where its bytes come from. Folders come before
/// what they hold; links to folders are skipped.
pub fn list_sources(paths: &[std::path::PathBuf]) -> Result<Vec<(Entry, Option<std::path::PathBuf>)>> {
    fn walk(path: &std::path::Path, rel: String, out: &mut Vec<(Entry, Option<std::path::PathBuf>)>) -> Result<()> {
        let meta = std::fs::metadata(path)?;
        let modified = unix_secs(meta.modified());
        if meta.is_dir() {
            if std::fs::symlink_metadata(path)?.file_type().is_symlink() {
                return Ok(());
            }
            out.push((Entry { path: rel.clone(), dir: true, size: 0, modified }, None));
            let mut children: Vec<_> = std::fs::read_dir(path)?.filter_map(|e| e.ok()).collect();
            children.sort_by_key(|e| e.file_name());
            for c in children {
                let name = c.file_name().to_string_lossy().to_string();
                if name == ".DS_Store" || name.starts_with("._") {
                    continue;
                }
                walk(&c.path(), format!("{rel}/{name}"), out)?;
            }
        } else if meta.is_file() {
            out.push((Entry { path: rel, dir: false, size: meta.len(), modified }, Some(path.to_path_buf())));
        }
        Ok(())
    }
    let mut out = Vec::new();
    for p in paths {
        let name = p.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
        if name.is_empty() {
            continue;
        }
        walk(p, name, &mut out)?;
    }
    Ok(out)
}

/// Sends transfer `xfer`: `Begin`, every file's bytes, `End`. `out` sends one
/// message; `progress` hears (bytes sent, bytes in all).
pub fn send_transfer(
    xfer: u32,
    purpose: Purpose,
    sources: Vec<(Entry, Option<std::path::PathBuf>)>,
    gate: &AckGate,
    out: &mut dyn FnMut(FileMsg),
    progress: &mut dyn FnMut(u64, u64),
) -> Result<()> {
    use std::io::Read;
    let total: u64 = sources.iter().map(|(e, _)| e.size).sum();
    out(FileMsg::Begin { xfer, purpose, entries: sources.iter().map(|(e, _)| e.clone()).collect() });
    let mut sent = 0u64;
    let mut buf = vec![0u8; CHUNK];
    let mut last_progress = std::time::Instant::now();
    for (entry, source) in &sources {
        let Some(source) = source else { continue };
        let mut f = std::fs::File::open(source)?;
        let mut left = entry.size;
        while left > 0 {
            gate.wait(sent)?;
            let want = (left as usize).min(CHUNK);
            let n = f.read(&mut buf[..want])?;
            if n == 0 {
                bail!("{} got shorter while it was sent", entry.path);
            }
            left -= n as u64;
            sent += n as u64;
            out(FileMsg::Data { xfer, data: buf[..n].to_vec() });
            if last_progress.elapsed().as_millis() >= 200 {
                last_progress = std::time::Instant::now();
                progress(sent, total);
            }
        }
    }
    out(FileMsg::End { xfer });
    progress(sent, total);
    Ok(())
}

/// Writes a transfer's files under a folder as their bytes arrive.
pub struct Receiver {
    root: std::path::PathBuf,
    entries: Vec<Entry>,
    next: usize,
    file: Option<(std::fs::File, u64, std::path::PathBuf, u64)>,
    /// Top-level name sent → name used (when the sent one was taken).
    renamed: std::collections::HashMap<String, String>,
    received: u64,
    acked: u64,
    /// Top-level files and folders written, in order.
    pub placed: Vec<std::path::PathBuf>,
}

impl Receiver {
    /// Checks every path, and picks free names for the top-level ones in `root`.
    pub fn new(root: &std::path::Path, entries: Vec<Entry>) -> Result<Receiver> {
        std::fs::create_dir_all(root)?;
        let mut renamed = std::collections::HashMap::new();
        for e in &entries {
            let parts = safe_parts(&e.path)?;
            if parts.is_empty() {
                bail!("empty path");
            }
            if parts.len() == 1 {
                let name = windows_name(&parts[0]);
                let chosen = unique_name(&name, |n| {
                    root.join(n).exists() || renamed.values().any(|v: &String| v.eq_ignore_ascii_case(n))
                });
                renamed.insert(parts[0].clone(), chosen);
            } else if !renamed.contains_key(&parts[0]) {
                bail!("{} comes before its folder", e.path);
            }
        }
        Ok(Receiver {
            root: root.to_path_buf(),
            entries,
            next: 0,
            file: None,
            renamed,
            received: 0,
            acked: 0,
            placed: Vec::new(),
        })
    }

    fn local(&self, path: &str) -> std::path::PathBuf {
        let parts = safe_parts(path).unwrap_or_default();
        let mut p = self.root.clone();
        for (i, part) in parts.iter().enumerate() {
            if i == 0 {
                p.push(self.renamed.get(part).cloned().unwrap_or_else(|| windows_name(part)));
            } else {
                p.push(windows_name(part));
            }
        }
        p
    }

    /// Opens the next file that has bytes coming, making folders and empty files on the way.
    fn advance(&mut self) -> Result<()> {
        while self.file.is_none() && self.next < self.entries.len() {
            let e = self.entries[self.next].clone();
            self.next += 1;
            let local = self.local(&e.path);
            if !e.path.contains('/') {
                self.placed.push(local.clone());
            }
            if e.dir {
                std::fs::create_dir_all(&local)?;
                continue;
            }
            if let Some(parent) = local.parent() {
                std::fs::create_dir_all(parent)?;
            }
            let f = std::fs::File::create(&local)?;
            if e.size == 0 {
                set_modified(&f, e.modified);
                continue;
            }
            self.file = Some((f, e.size, local, e.modified));
        }
        Ok(())
    }

    /// Takes the next bytes. Returns the count to acknowledge when one is due.
    pub fn data(&mut self, mut data: &[u8]) -> Result<Option<u64>> {
        use std::io::Write;
        while !data.is_empty() {
            self.advance()?;
            let Some((f, left, _, modified)) = self.file.as_mut() else { bail!("more bytes than the files hold") };
            let n = (*left as usize).min(data.len());
            f.write_all(&data[..n])?;
            *left -= n as u64;
            self.received += n as u64;
            data = &data[n..];
            if *left == 0 {
                set_modified(f, *modified);
                self.file = None;
            }
        }
        if self.received - self.acked >= ACK_EVERY {
            self.acked = self.received;
            return Ok(Some(self.received));
        }
        Ok(None)
    }

    pub fn received(&self) -> u64 {
        self.received
    }

    /// Every byte arrived: makes what's left (empty files, folders) and
    /// returns the top-level paths.
    pub fn finish(mut self) -> Result<Vec<std::path::PathBuf>> {
        self.advance()?;
        if self.file.is_some() {
            let path = self.file.as_ref().map(|f| f.2.clone()).unwrap_or_default();
            self.abort();
            bail!("{} arrived incomplete", path.display());
        }
        Ok(std::mem::take(&mut self.placed))
    }

    /// Gives up: removes the file being written.
    pub fn abort(&mut self) {
        if let Some((f, _, path, _)) = self.file.take() {
            drop(f);
            let _ = std::fs::remove_file(path);
        }
    }
}

fn set_modified(f: &std::fs::File, secs: u64) {
    if secs > 0 {
        let _ = f.set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(secs));
    }
}

/// Carries out one request about a shared folder at `root`.
pub fn drive_op(root: &std::path::Path, read_only: bool, op: DriveOp) -> std::result::Result<DriveOk, DriveError> {
    use std::io::{Read, Seek, SeekFrom, Write};
    fn err(e: std::io::Error) -> DriveError {
        use std::io::ErrorKind::*;
        match e.kind() {
            NotFound => DriveError::NotFound,
            PermissionDenied => DriveError::Denied,
            AlreadyExists => DriveError::Exists,
            _ if e.raw_os_error() == Some(66) || e.raw_os_error() == Some(39) || e.raw_os_error() == Some(145) => DriveError::NotEmpty,
            _ => DriveError::Other(e.to_string()),
        }
    }
    let path = |p: &str| -> std::result::Result<std::path::PathBuf, DriveError> {
        let parts = safe_parts(p).map_err(|_| DriveError::Denied)?;
        let mut out = root.to_path_buf();
        for part in parts {
            out.push(part);
        }
        Ok(out)
    };
    let meta = |m: &std::fs::Metadata| Meta {
        dir: m.is_dir(),
        size: if m.is_dir() { 0 } else { m.len() },
        modified: unix_secs(m.modified()),
        created: unix_secs(m.created()),
        read_only: read_only || m.permissions().readonly(),
    };
    let writes = matches!(
        op,
        DriveOp::Write { .. } | DriveOp::SetLen { .. } | DriveOp::MakeDir { .. } | DriveOp::Delete { .. } | DriveOp::Rename { .. } | DriveOp::SetModified { .. }
    );
    if read_only && writes {
        return Err(DriveError::ReadOnly);
    }
    match op {
        DriveOp::Stat { path: p } => Ok(DriveOk::Meta(meta(&std::fs::metadata(path(&p)?).map_err(err)?))),
        DriveOp::List { path: p } => {
            let mut out = Vec::new();
            for e in std::fs::read_dir(path(&p)?).map_err(err)?.flatten() {
                let name = e.file_name().to_string_lossy().to_string();
                if name == ".DS_Store" || name.starts_with("._") {
                    continue;
                }
                if let Ok(m) = std::fs::metadata(e.path()) {
                    out.push((name, meta(&m)));
                }
            }
            out.sort_by(|a, b| a.0.cmp(&b.0));
            Ok(DriveOk::List(out))
        }
        DriveOp::Read { path: p, offset, len } => {
            let mut f = std::fs::File::open(path(&p)?).map_err(err)?;
            f.seek(SeekFrom::Start(offset)).map_err(err)?;
            let mut buf = vec![0u8; (len as usize).min(MAX_FRAME - 1024)];
            let mut n = 0;
            while n < buf.len() {
                match f.read(&mut buf[n..]).map_err(err)? {
                    0 => break,
                    k => n += k,
                }
            }
            buf.truncate(n);
            Ok(DriveOk::Data(buf))
        }
        DriveOp::Write { path: p, offset, data, truncate } => {
            let mut f = std::fs::OpenOptions::new().create(true).write(true).truncate(truncate).open(path(&p)?).map_err(err)?;
            f.seek(SeekFrom::Start(offset)).map_err(err)?;
            f.write_all(&data).map_err(err)?;
            Ok(DriveOk::Done)
        }
        DriveOp::SetLen { path: p, len } => {
            std::fs::OpenOptions::new().write(true).open(path(&p)?).and_then(|f| f.set_len(len)).map_err(err)?;
            Ok(DriveOk::Done)
        }
        DriveOp::MakeDir { path: p } => std::fs::create_dir(path(&p)?).map(|_| DriveOk::Done).map_err(err),
        DriveOp::Delete { path: p } => {
            let p = path(&p)?;
            if p == root {
                return Err(DriveError::Denied);
            }
            let m = std::fs::symlink_metadata(&p).map_err(err)?;
            if m.is_dir() { std::fs::remove_dir_all(&p) } else { std::fs::remove_file(&p) }.map(|_| DriveOk::Done).map_err(err)
        }
        DriveOp::Rename { from, to, replace } => {
            let (from, to) = (path(&from)?, path(&to)?);
            if from == root || to == root {
                return Err(DriveError::Denied);
            }
            if !replace && std::fs::symlink_metadata(&to).is_ok() && !from.to_string_lossy().eq_ignore_ascii_case(&to.to_string_lossy()) {
                return Err(DriveError::Exists);
            }
            if replace {
                if let Ok(m) = std::fs::symlink_metadata(&to) {
                    if m.is_dir() && from != to {
                        std::fs::remove_dir_all(&to).map_err(err)?;
                    }
                }
            }
            std::fs::rename(&from, &to).map(|_| DriveOk::Done).map_err(err)
        }
        DriveOp::SetModified { path: p, modified } => {
            let f = std::fs::OpenOptions::new().write(true).open(path(&p)?).map_err(err)?;
            set_modified(&f, modified);
            Ok(DriveOk::Done)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_round_trip_and_split() {
        let msgs = vec![
            FileMsg::Hello { proto: PROTO, version: "1.3.0".into() },
            FileMsg::Begin {
                xfer: 7,
                purpose: Purpose::Drop,
                entries: vec![
                    Entry { path: "Photos".into(), dir: true, size: 0, modified: 1 },
                    Entry { path: "Photos/a.jpg".into(), dir: false, size: 3, modified: 2 },
                ],
            },
            FileMsg::Data { xfer: 7, data: vec![1, 2, 3] },
            FileMsg::End { xfer: 7 },
            FileMsg::DriveReply { req: 1, result: Err(DriveError::NotFound) },
        ];
        let mut stream = Vec::new();
        for m in &msgs {
            stream.extend(m.frame());
        }
        let mut d = Deframer::default();
        let mut out = Vec::new();
        // Feed it a byte at a time: frames still come out whole.
        for b in stream {
            d.push(&[b]);
            while let Some(m) = d.next().unwrap() {
                out.push(m.unwrap());
            }
        }
        assert_eq!(out, msgs);
    }

    #[test]
    fn unsafe_paths_are_refused() {
        assert!(safe_parts("../etc/passwd").is_err());
        assert!(safe_parts("a/../../b").is_err());
        assert!(safe_parts("/abs").is_err());
        assert!(safe_parts("C:/Windows").is_err());
        assert!(safe_parts("a\\b").is_err());
        assert!(safe_parts("a//b").is_err());
        assert_eq!(safe_parts("Photos/a.jpg").unwrap(), vec!["Photos", "a.jpg"]);
        assert!(safe_parts("").unwrap().is_empty());
    }

    #[test]
    fn names_windows_can_store() {
        assert_eq!(windows_name("a:b?.txt"), "a_b_.txt");
        assert_eq!(windows_name("con.txt"), "_con.txt");
        assert_eq!(windows_name("COM1"), "_COM1");
        assert_eq!(windows_name("notes. "), "notes");
        assert_eq!(windows_name("COMMENTS.md"), "COMMENTS.md");
    }

    #[test]
    fn a_folder_arrives_whole() {
        let base = std::env::temp_dir().join(format!("glide-files-test-{}", std::process::id()));
        let src = base.join("src");
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(src.join("Photos/Trip")).unwrap();
        std::fs::write(src.join("Photos/a.jpg"), vec![7u8; CHUNK * 2 + 5]).unwrap();
        std::fs::write(src.join("Photos/Trip/empty.txt"), b"").unwrap();
        std::fs::write(src.join("Photos/.DS_Store"), b"x").unwrap();
        std::fs::write(src.join("notes.txt"), b"hello").unwrap();
        let dst = base.join("dst");
        std::fs::create_dir_all(&dst).unwrap();
        std::fs::write(dst.join("notes.txt"), b"already here").unwrap();

        let sources = list_sources(&[src.join("Photos"), src.join("notes.txt")]).unwrap();
        let gate = AckGate::default();
        let mut msgs = Vec::new();
        send_transfer(1, Purpose::Drop, sources, &gate, &mut |m| msgs.push(m), &mut |_, _| {}).unwrap();
        let mut rx = None;
        let mut done = None;
        for m in msgs {
            match m {
                FileMsg::Begin { entries, .. } => rx = Some(Receiver::new(&dst, entries).unwrap()),
                FileMsg::Data { data, .. } => {
                    rx.as_mut().unwrap().data(&data).unwrap();
                }
                FileMsg::End { .. } => done = Some(rx.take().unwrap().finish().unwrap()),
                _ => {}
            }
        }
        let placed = done.unwrap();
        assert_eq!(placed, vec![dst.join("Photos"), dst.join("notes (2).txt")]);
        assert_eq!(std::fs::read(dst.join("Photos/a.jpg")).unwrap().len(), CHUNK * 2 + 5);
        assert!(dst.join("Photos/Trip/empty.txt").exists());
        assert!(!dst.join("Photos/.DS_Store").exists());
        assert_eq!(std::fs::read(dst.join("notes (2).txt")).unwrap(), b"hello");
        assert_eq!(std::fs::read(dst.join("notes.txt")).unwrap(), b"already here");

        // The same folder, shared as a drive.
        let ok = |op| drive_op(&dst, false, op).unwrap();
        assert!(matches!(ok(DriveOp::Stat { path: "Photos".into() }), DriveOk::Meta(Meta { dir: true, .. })));
        ok(DriveOp::Write { path: "Photos/new.txt".into(), offset: 0, data: b"abc".to_vec(), truncate: true });
        ok(DriveOp::Write { path: "Photos/new.txt".into(), offset: 3, data: b"def".to_vec(), truncate: false });
        assert_eq!(ok(DriveOp::Read { path: "Photos/new.txt".into(), offset: 2, len: 10 }), DriveOk::Data(b"cdef".to_vec()));
        assert_eq!(drive_op(&dst, false, DriveOp::Rename { from: "Photos/new.txt".into(), to: "notes.txt".into(), replace: false }), Err(DriveError::Exists));
        ok(DriveOp::Rename { from: "Photos/new.txt".into(), to: "Photos/Trip/renamed.txt".into(), replace: false });
        let DriveOk::List(l) = ok(DriveOp::List { path: "Photos/Trip".into() }) else { panic!() };
        assert_eq!(l.iter().map(|e| e.0.as_str()).collect::<Vec<_>>(), vec!["empty.txt", "renamed.txt"]);
        assert_eq!(drive_op(&dst, false, DriveOp::Stat { path: "../src".into() }), Err(DriveError::Denied));
        assert_eq!(drive_op(&dst, true, DriveOp::MakeDir { path: "x".into() }), Err(DriveError::ReadOnly));
        assert_eq!(drive_op(&dst, false, DriveOp::Delete { path: "".into() }), Err(DriveError::Denied));
        ok(DriveOp::Delete { path: "Photos".into() });
        assert!(!dst.join("Photos").exists());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn unique_names() {
        let taken = ["a.txt", "a (2).txt", "folder"];
        assert_eq!(unique_name("b.txt", |n| taken.contains(&n)), "b.txt");
        assert_eq!(unique_name("a.txt", |n| taken.contains(&n)), "a (3).txt");
        assert_eq!(unique_name("folder", |n| taken.contains(&n)), "folder (2)");
    }
}
