//! The clipboard both ways, as the session's clipboard mode allows: what is
//! copied here goes to the PC, what is copied on the PC is put here. A
//! message-only window on its own thread listens for changes and writes the
//! PC's items, as the Windows host does. Text, HTML, RTF and pictures (PNG,
//! and bitmaps for the apps that only paste those).

use super::Glide;
use super::clipimage;
use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use glide_client::ffi::{CLIP_HTML, CLIP_PNG, CLIP_RTF, CLIP_TEXT, GlideClipItem, glide_send_clipboard};
use glide_core::{ClipItem, ClipKind};
use std::cell::RefCell;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::Arc;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::*;
use windows::Win32::System::DataExchange::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Memory::*;
use windows::Win32::System::Ole::{CF_DIB, CF_DIBV5, CF_UNICODETEXT};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{PCWSTR, w};

/// One item, and a whole clipboard: under the relay's 32 MiB limit on a
/// message, as on the Mac.
const MAX: usize = 30 << 20;
/// A bitmap's raw pixels, before they're turned into PNG.
const DIB_MAX: usize = 256 << 20;
/// The PC's items are waiting in the channel.
const WM_SET: u32 = WM_APP + 1;
/// Send what the clipboard holds now (the session has just started).
const WM_OFFER: u32 = WM_APP + 2;
/// Apps that flush the clipboard announce the same content twice in a row;
/// it's sent once.
const REPEAT: Duration = Duration::from_secs(2);

/// The session's clipboard; stops when dropped.
pub struct Sync {
    remote: Remote,
    thread: Option<std::thread::JoinHandle<()>>,
}

/// glide-client's side of it: the session started, the PC copied something.
#[derive(Clone)]
pub struct Remote {
    hwnd: isize,
    tx: Sender<Vec<ClipItem>>,
    receives: bool,
}

struct State {
    glide: Arc<Glide>,
    sends: bool,
    rx: Receiver<Vec<ClipItem>>,
    own_seq: u32,
    last_sent: Option<(u64, Instant)>,
}

thread_local! {
    static STATE: RefCell<Option<State>> = const { RefCell::new(None) };
}

impl Sync {
    /// `mode` is the session's ClipboardMode; None when it's "Disabled".
    pub fn start(mode: &str, glide: Arc<Glide>) -> Option<Sync> {
        let (sends, receives) = match mode {
            "LocalToRemote" => (true, false),
            "RemoteToLocal" => (false, true),
            "Disabled" => return None,
            _ => (true, true),
        };
        let (tx, rx) = channel();
        let (htx, hrx) = channel();
        let thread = std::thread::Builder::new()
            .name("glide-clipboard".into())
            .spawn(move || unsafe {
                STATE.with(|s| *s.borrow_mut() = Some(State { glide, sends, rx, own_seq: 0, last_sent: None }));
                let instance = GetModuleHandleW(None).unwrap_or_default();
                let class = WNDCLASSW {
                    lpfnWndProc: Some(wndproc),
                    hInstance: instance.into(),
                    lpszClassName: w!("GlideConnectClipboard"),
                    ..Default::default()
                };
                RegisterClassW(&class);
                let hwnd = CreateWindowExW(
                    WINDOW_EX_STYLE(0),
                    w!("GlideConnectClipboard"),
                    w!(""),
                    WINDOW_STYLE(0),
                    0,
                    0,
                    0,
                    0,
                    Some(HWND_MESSAGE),
                    None,
                    Some(instance.into()),
                    None,
                );
                let Ok(hwnd) = hwnd else {
                    let _ = htx.send(None);
                    return;
                };
                if sends {
                    let _ = AddClipboardFormatListener(hwnd);
                }
                let _ = htx.send(Some(hwnd.0 as isize));
                let mut msg = MSG::default();
                while GetMessageW(&mut msg, None, 0, 0).as_bool() {
                    DispatchMessageW(&msg);
                }
            })
            .ok()?;
        let hwnd = hrx.recv().ok()??;
        Some(Sync { remote: Remote { hwnd, tx, receives }, thread: Some(thread) })
    }

    pub fn remote(&self) -> Remote {
        self.remote.clone()
    }
}

impl Drop for Sync {
    fn drop(&mut self) {
        unsafe {
            let _ = PostMessageW(Some(HWND(self.remote.hwnd as _)), WM_CLOSE, WPARAM(0), LPARAM(0));
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl Remote {
    fn post(&self, msg: u32) {
        unsafe {
            let _ = PostMessageW(Some(HWND(self.hwnd as _)), msg, WPARAM(0), LPARAM(0));
        }
    }

    /// The session is up: offer what the clipboard holds, as the Mac does.
    pub fn connected(&self) {
        self.post(WM_OFFER);
    }

    /// The PC's clipboard, as glide-client's EV_CLIPBOARD JSON.
    pub fn apply(&self, json: &str) {
        if !self.receives {
            return;
        }
        let Ok(v) = serde_json::from_str::<serde_json::Value>(json) else { return };
        let items: Vec<ClipItem> = v["items"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|i| {
                let kind = match i["kind"].as_str()? {
                    "text" => ClipKind::Text,
                    "html" => ClipKind::Html,
                    "rtf" => ClipKind::Rtf,
                    "png" => ClipKind::Png,
                    _ => return None,
                };
                Some(ClipItem { kind, data: B64.decode(i["data"].as_str()?).ok()? })
            })
            .collect();
        if !items.is_empty() && self.tx.send(items).is_ok() {
            self.post(WM_SET);
        }
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_CLIPBOARDUPDATE | WM_OFFER => {
            let offer = msg == WM_OFFER;
            let items = STATE.with(|s| {
                let st = s.borrow();
                let st = st.as_ref()?;
                let own = !offer && st.own_seq == unsafe { GetClipboardSequenceNumber() };
                if !st.sends || own || concealed() { None } else { read(hwnd) }
            });
            if let Some(items) = items.filter(|i| !i.is_empty()) {
                STATE.with(|s| {
                    if let Some(st) = s.borrow_mut().as_mut() {
                        let (key, now) = (digest(&items), Instant::now());
                        let repeat = st.last_sent.is_some_and(|(k, at)| k == key && now.duration_since(at) < REPEAT);
                        st.last_sent = Some((key, now));
                        if offer || !repeat {
                            send(&st.glide, &items);
                        }
                    }
                });
            }
            LRESULT(0)
        }
        WM_SET => {
            STATE.with(|s| {
                if let Some(st) = s.borrow_mut().as_mut() {
                    let mut latest = None;
                    while let Ok(items) = st.rx.try_recv() {
                        latest = Some(items);
                    }
                    if let Some(items) = latest
                        && write(hwnd, &items)
                    {
                        st.own_seq = unsafe { GetClipboardSequenceNumber() };
                        st.last_sent = None;
                    }
                }
            });
            LRESULT(0)
        }
        WM_CLOSE => {
            unsafe {
                let _ = RemoveClipboardFormatListener(hwnd);
                let _ = DestroyWindow(hwnd);
                PostQuitMessage(0);
            }
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

fn send(glide: &Glide, items: &[ClipItem]) {
    let s = glide.get();
    if s.is_null() {
        return;
    }
    let list: Vec<GlideClipItem> = items
        .iter()
        .map(|i| GlideClipItem {
            kind: match i.kind {
                ClipKind::Text => CLIP_TEXT,
                ClipKind::Html => CLIP_HTML,
                ClipKind::Rtf => CLIP_RTF,
                ClipKind::Png => CLIP_PNG,
            },
            data: i.data.as_ptr(),
            len: i.data.len(),
        })
        .collect();
    unsafe { glide_send_clipboard(s, list.as_ptr(), list.len()) };
}

fn digest(items: &[ClipItem]) -> u64 {
    let mut h = DefaultHasher::new();
    for i in items {
        (i.kind as u8).hash(&mut h);
        i.data.hash(&mut h);
    }
    h.finish()
}

fn format(name: PCWSTR) -> u32 {
    unsafe { RegisterClipboardFormatW(name) }
}

/// Passwords and the like: password managers mark what they copy as not
/// for clipboard viewers or history, and it never leaves this computer.
fn concealed() -> bool {
    let has = |name: PCWSTR| unsafe { IsClipboardFormatAvailable(format(name)) }.is_ok();
    has(w!("ExcludeClipboardContentFromMonitorProcessing"))
        || has(w!("Clipboard Viewer Ignore"))
        || has(w!("CanIncludeInClipboardHistory")) && no_history()
}

/// "CanIncludeInClipboardHistory" holds a DWORD; 0 keeps it out of history.
fn no_history() -> bool {
    unsafe {
        if OpenClipboard(None).is_err() {
            return true;
        }
        let zero = get_bytes(format(w!("CanIncludeInClipboardHistory")), 4).is_some_and(|b| b.iter().all(|&x| x == 0));
        let _ = CloseClipboard();
        zero
    }
}

fn open(hwnd: HWND) -> bool {
    for _ in 0..20 {
        if unsafe { OpenClipboard(Some(hwnd)) }.is_ok() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(15));
    }
    tracing::warn!("clipboard: OpenClipboard timed out");
    false
}

unsafe fn get_bytes(fmt: u32, max: usize) -> Option<Vec<u8>> {
    unsafe {
        let h = GetClipboardData(fmt).ok()?;
        let g = HGLOBAL(h.0);
        let size = GlobalSize(g);
        if size == 0 || size > max {
            return None;
        }
        let p = GlobalLock(g) as *const u8;
        if p.is_null() {
            return None;
        }
        let v = std::slice::from_raw_parts(p, size).to_vec();
        let _ = GlobalUnlock(g);
        Some(v)
    }
}

fn read(hwnd: HWND) -> Option<Vec<ClipItem>> {
    if !open(hwnd) {
        return None;
    }
    let mut items = Vec::new();
    let mut bitmap = None;
    unsafe {
        if let Some(raw) = get_bytes(CF_UNICODETEXT.0 as u32, MAX) {
            let units: Vec<u16> = raw.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).take_while(|&u| u != 0).collect();
            let text = String::from_utf16_lossy(&units).replace("\r\n", "\n");
            items.push(ClipItem { kind: ClipKind::Text, data: text.into_bytes() });
        }
        if let Some(frag) = get_bytes(format(w!("HTML Format")), MAX).and_then(|raw| cf_html_fragment(&raw)) {
            items.push(ClipItem { kind: ClipKind::Html, data: frag });
        }
        if let Some(mut raw) = get_bytes(format(w!("Rich Text Format")), MAX) {
            while raw.last() == Some(&0) {
                raw.pop();
            }
            items.push(ClipItem { kind: ClipKind::Rtf, data: raw });
        }
        if let Some(raw) = get_bytes(format(w!("PNG")), MAX) {
            items.push(ClipItem { kind: ClipKind::Png, data: raw });
        } else if items.is_empty() {
            // A picture offered only as a bitmap (Print Screen, Paint):
            // CF_DIBV5 keeps alpha; PNG is made once the clipboard is free.
            bitmap = get_bytes(CF_DIBV5.0 as u32, DIB_MAX).or_else(|| get_bytes(CF_DIB.0 as u32, DIB_MAX));
        }
        let _ = CloseClipboard();
    }
    if let Some(png) = bitmap.and_then(|dib| clipimage::dib_to_png(&dib)) {
        items.push(ClipItem { kind: ClipKind::Png, data: png });
    }
    let mut total = 0;
    items.retain(|i| {
        total += i.data.len();
        total <= MAX
    });
    Some(items)
}

unsafe fn put(fmt: u32, data: &[u8]) {
    unsafe {
        let Ok(g) = GlobalAlloc(GMEM_MOVEABLE, data.len()) else { return };
        let p = GlobalLock(g) as *mut u8;
        if p.is_null() {
            return;
        }
        std::ptr::copy_nonoverlapping(data.as_ptr(), p, data.len());
        let _ = GlobalUnlock(g);
        if SetClipboardData(fmt, Some(HANDLE(g.0))).is_err() {
            let _ = GlobalFree(Some(g));
        }
    }
}

fn write(hwnd: HWND, items: &[ClipItem]) -> bool {
    let items: Vec<&ClipItem> = items.iter().filter(|i| !i.data.is_empty() && i.data.len() <= MAX).collect();
    if items.is_empty() {
        return false;
    }
    // Decode pictures before taking the clipboard, so it isn't held meanwhile.
    let bitmaps: Vec<Option<clipimage::DibPair>> =
        items.iter().map(|i| if i.kind == ClipKind::Png { clipimage::png_to_dibs(&i.data) } else { None }).collect();
    if !open(hwnd) {
        return false;
    }
    unsafe {
        let _ = EmptyClipboard();
        for (item, bitmap) in items.iter().zip(&bitmaps) {
            match item.kind {
                ClipKind::Text => {
                    let text = String::from_utf8_lossy(&item.data).replace("\r\n", "\n").replace('\n', "\r\n");
                    let bytes: Vec<u8> = text.encode_utf16().chain(Some(0)).flat_map(|u| u.to_le_bytes()).collect();
                    put(CF_UNICODETEXT.0 as u32, &bytes);
                }
                ClipKind::Html => put(format(w!("HTML Format")), &make_cf_html(&item.data)),
                ClipKind::Rtf => {
                    let mut v = item.data.clone();
                    v.push(0);
                    put(format(w!("Rich Text Format")), &v);
                }
                ClipKind::Png => {
                    put(format(w!("PNG")), &item.data);
                    if let Some(pair) = bitmap {
                        // CF_DIB first, so Windows makes CF_BITMAP from it.
                        put(CF_DIB.0 as u32, &pair.dib);
                        put(CF_DIBV5.0 as u32, &pair.dibv5);
                    }
                }
            }
        }
        let _ = CloseClipboard();
    }
    true
}

fn header_value(raw: &str, key: &str) -> Option<usize> {
    let i = raw.find(key)? + key.len();
    raw[i..].split(|c: char| !c.is_ascii_digit()).next()?.parse().ok()
}

fn cf_html_fragment(raw: &[u8]) -> Option<Vec<u8>> {
    let head = String::from_utf8_lossy(&raw[..raw.len().min(400)]).to_string();
    let start = header_value(&head, "StartFragment:")?;
    let end = header_value(&head, "EndFragment:")?;
    (start <= end && end <= raw.len()).then(|| raw[start..end].to_vec())
}

fn make_cf_html(fragment: &[u8]) -> Vec<u8> {
    let pre = b"<html><body>\r\n<!--StartFragment-->";
    let post = b"<!--EndFragment-->\r\n</body></html>";
    let header_len = "Version:0.9\r\nStartHTML:0000000000\r\nEndHTML:0000000000\r\nStartFragment:0000000000\r\nEndFragment:0000000000\r\n".len();
    let start_html = header_len;
    let start_frag = start_html + pre.len();
    let end_frag = start_frag + fragment.len();
    let end_html = end_frag + post.len();
    let mut out = format!(
        "Version:0.9\r\nStartHTML:{start_html:010}\r\nEndHTML:{end_html:010}\r\nStartFragment:{start_frag:010}\r\nEndFragment:{end_frag:010}\r\n"
    )
    .into_bytes();
    out.extend_from_slice(pre);
    out.extend_from_slice(fragment);
    out.extend_from_slice(post);
    out.push(0);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cf_html_round_trips() {
        let made = make_cf_html(b"<b>hi</b>");
        assert_eq!(cf_html_fragment(&made).unwrap(), b"<b>hi</b>");
    }
}
