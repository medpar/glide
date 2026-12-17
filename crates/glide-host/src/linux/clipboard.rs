//! The clipboard through GNOME's remote desktop session: text, HTML and
//! pictures both ways. What the Mac copies is offered as this session's
//! clipboard, written out when a program pastes it; what the PC copies is
//! read when it changes. Copied files are the files helper's (desk.rs), and
//! what a password manager marks as secret stays on the PC.

use super::mutter::{ClipSignal, Session};
use anyhow::{Result, bail};
use glide_core::{ClipItem, ClipKind};
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, OwnedFd};
use std::sync::mpsc::{Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tracing::{debug, info, warn};

const MAX: usize = 30 << 20;
/// Programs that copy twice in a row (some do) send it once.
const REPEAT: Duration = Duration::from_secs(2);

pub const TEXT_TYPES: [&str; 5] = ["text/plain;charset=utf-8", "UTF8_STRING", "text/plain", "STRING", "TEXT"];
pub const FILE_TYPES: [&str; 2] = ["x-special/gnome-copied-files", "text/uri-list"];
/// Marks what a password manager copied: never sent.
const SECRET: &str = "x-kde-passwordManagerHint";

enum Msg {
    Changed(Vec<String>),
    Set(Vec<ClipItem>),
}

/// Follows the clipboard of `session` until dropped.
pub struct Clipboard {
    tx: Sender<Msg>,
}

impl Clipboard {
    pub fn start(session: Arc<Session>, on_change: impl Fn(Vec<ClipItem>) + Send + 'static) -> Result<Clipboard> {
        let (tx, rx) = channel::<Msg>();
        let offer: Arc<Mutex<Vec<ClipItem>>> = Arc::default();
        let news_tx = tx.clone();
        let (s2, offer2) = (Arc::downgrade(&session), offer.clone());
        session.enable_clipboard(move |news| match news {
            ClipSignal::OwnerChanged { ours: true, .. } => {}
            // The offer stays: Mutter asks only the owner for it, and news of
            // an earlier owner can arrive after it was set.
            ClipSignal::OwnerChanged { mime_types, ours: false } => {
                let _ = news_tx.send(Msg::Changed(mime_types));
            }
            ClipSignal::Transfer { mime, serial } => {
                let Some(s) = s2.upgrade() else { return };
                let data = offer2.lock().unwrap().iter().find(|i| kind_types(i.kind).contains(&mime.as_str())).map(|i| i.data.clone());
                serve(s, serial, data);
            }
        })?;
        let weak = Arc::downgrade(&session);
        std::thread::Builder::new().name("clipboard".into()).spawn(move || {
            let mut last_sent: Option<(u64, Instant)> = None;
            while let Ok(msg) = rx.recv() {
                let Some(s) = weak.upgrade() else { break };
                // Only the latest change matters; what the Mac copied is
                // offered in order.
                let mut changed = None;
                for msg in std::iter::once(msg).chain(std::iter::from_fn(|| rx.try_recv().ok())) {
                    match msg {
                        Msg::Set(items) => {
                            offer_items(&s, &offer, items);
                            last_sent = None;
                            changed = None;
                        }
                        Msg::Changed(types) => changed = Some(types),
                    }
                }
                let Some(types) = changed else { continue };
                let items = read_items(&s, &types);
                if items.is_empty() {
                    continue;
                }
                let (key, now) = (digest(&items), Instant::now());
                let repeat = last_sent.is_some_and(|(k, at)| k == key && now.duration_since(at) < REPEAT);
                last_sent = Some((key, now));
                if !repeat {
                    on_change(items);
                }
            }
        })?;
        Ok(Clipboard { tx })
    }

    /// Offers what the Mac copied.
    pub fn set(&self, items: Vec<ClipItem>) {
        let _ = self.tx.send(Msg::Set(items));
    }
}

/// Makes what the Mac copied this session's clipboard.
fn offer_items(s: &Session, offer: &Mutex<Vec<ClipItem>>, items: Vec<ClipItem>) {
    let items: Vec<ClipItem> = items.into_iter().filter(|i| !i.data.is_empty() && i.data.len() <= MAX).collect();
    if items.is_empty() {
        return;
    }
    let types: Vec<&str> = items.iter().flat_map(|i| kind_types(i.kind).iter().copied()).collect();
    *offer.lock().unwrap() = items;
    if let Err(e) = s.set_selection(&types) {
        warn!("clipboard: {e:#}");
    }
}

fn kind_types(kind: ClipKind) -> &'static [&'static str] {
    match kind {
        ClipKind::Text => &TEXT_TYPES,
        ClipKind::Html => &["text/html"],
        ClipKind::Rtf => &["text/rtf", "application/rtf"],
        ClipKind::Png => &["image/png"],
    }
}

/// Reads what another program copied, in the forms the Mac takes.
fn read_items(s: &Session, types: &[String]) -> Vec<ClipItem> {
    let has = |t: &str| types.iter().any(|x| x == t);
    if has(SECRET) {
        debug!("clipboard: a secret, not sent");
        return Vec::new();
    }
    let mut items = Vec::new();
    if !FILE_TYPES.iter().any(|t| has(t)) {
        if let Some(t) = TEXT_TYPES.iter().find(|t| has(t)) {
            if let Some(data) = read(s, t) {
                let text = String::from_utf8(data).unwrap_or_else(|e| e.into_bytes().iter().map(|&b| b as char).collect());
                if !text.is_empty() {
                    items.push(ClipItem { kind: ClipKind::Text, data: text.into_bytes() });
                }
            }
        }
        if has("text/html") {
            if let Some(data) = read(s, "text/html") {
                items.push(ClipItem { kind: ClipKind::Html, data: utf8_html(data) });
            }
        }
    }
    if has("image/png") {
        if let Some(data) = read(s, "image/png") {
            items.push(ClipItem { kind: ClipKind::Png, data });
        }
    }
    if !items.is_empty() {
        info!("clipboard: {} sent to the Mac", items.iter().map(|i| format!("{:?}", i.kind)).collect::<Vec<_>>().join(", "));
    }
    items
}

fn read(s: &Session, mime: &str) -> Option<Vec<u8>> {
    let started = Instant::now();
    match s.selection_read(mime).and_then(|fd| read_fd(fd, MAX, Duration::from_secs(5))) {
        Ok(d) if !d.is_empty() => {
            debug!("clipboard: read {} bytes of {mime} in {:?}", d.len(), started.elapsed());
            Some(d)
        }
        Ok(_) => None,
        Err(e) => {
            debug!("clipboard: {mime}: {e:#}");
            None
        }
    }
}

/// Firefox writes HTML as UTF-16.
fn utf8_html(data: Vec<u8>) -> Vec<u8> {
    if data.len() >= 2 && data[0] == 0xff && data[1] == 0xfe {
        let units: Vec<u16> = data[2..].chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
        return String::from_utf16_lossy(&units).into_bytes();
    }
    data
}

/// Writes what a program pastes, then tells Mutter how it went.
pub fn serve(s: Arc<Session>, serial: u32, data: Option<Vec<u8>>) {
    std::thread::spawn(move || {
        let ok = match data {
            Some(data) => match s.selection_write(serial) {
                Ok(fd) => {
                    let mut f = std::fs::File::from(fd);
                    f.write_all(&data).is_ok()
                }
                Err(e) => {
                    debug!("clipboard: {e:#}");
                    false
                }
            },
            None => false,
        };
        s.selection_write_done(serial, ok);
    });
}

/// Reads a pipe to its end, giving up after `idle` without data.
pub fn read_fd(fd: OwnedFd, max: usize, idle: Duration) -> Result<Vec<u8>> {
    let mut f = std::fs::File::from(fd);
    let mut out = Vec::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let mut p = libc::pollfd { fd: f.as_raw_fd(), events: libc::POLLIN, revents: 0 };
        let r = unsafe { libc::poll(&mut p, 1, idle.as_millis() as i32) };
        if r == 0 {
            bail!("timed out");
        }
        if r < 0 {
            let e = std::io::Error::last_os_error();
            if e.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(e.into());
        }
        let n = match f.read(&mut buf) {
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e.into()),
        };
        if n == 0 {
            return Ok(out);
        }
        if out.len() + n > max {
            bail!("too big");
        }
        out.extend_from_slice(&buf[..n]);
    }
}

fn digest(items: &[ClipItem]) -> u64 {
    let mut h = DefaultHasher::new();
    for i in items {
        (i.kind as u8).hash(&mut h);
        i.data.hash(&mut h);
    }
    h.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_a_pipe() {
        let mut fds = [0; 2];
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        let (r, w) = unsafe { (std::os::fd::OwnedFd::from_raw_fd(fds[0]), std::os::fd::OwnedFd::from_raw_fd(fds[1])) };
        let writer = std::thread::spawn(move || {
            let mut f = std::fs::File::from(w);
            f.write_all(b"hello").unwrap();
        });
        assert_eq!(read_fd(r, 1 << 20, Duration::from_secs(5)).unwrap(), b"hello");
        writer.join().unwrap();
    }

    #[test]
    fn html_from_firefox_becomes_utf8() {
        let mut d = vec![0xff, 0xfe];
        for u in "<b>é</b>".encode_utf16() {
            d.extend_from_slice(&u.to_le_bytes());
        }
        assert_eq!(utf8_html(d), "<b>é</b>".as_bytes());
    }

    use std::os::fd::FromRawFd;
}
