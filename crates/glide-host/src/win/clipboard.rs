//! Clipboard sync: a message-only window listens for changes; remote items
//! are written on the same thread.

use glide_core::{ClipItem, ClipKind};
use std::cell::RefCell;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::*;
use windows::Win32::System::DataExchange::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Memory::*;
use windows::Win32::System::Ole::{CF_DIB, CF_DIBV5, CF_UNICODETEXT};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{PCWSTR, w};

/// One item, and a whole clipboard: what the Mac sends at most. It stays
/// under the relay's 32 MiB limit on a message.
const MAX: usize = 30 << 20;
/// A bitmap's raw pixels, before they're turned into PNG.
const DIB_MAX: usize = 256 << 20;
const WM_SET: u32 = WM_APP + 1;
/// Apps that flush the clipboard (Snipping Tool, .NET) announce the same
/// content twice in a row; it's sent once.
const REPEAT: Duration = Duration::from_secs(2);

pub struct Clipboard {
    tx: Sender<Vec<ClipItem>>,
    hwnd: isize,
}

impl Clipboard {
    pub fn set(&self, items: Vec<ClipItem>) {
        if self.tx.send(items).is_ok() {
            unsafe {
                let _ = PostMessageW(Some(HWND(self.hwnd as _)), WM_SET, WPARAM(0), LPARAM(0));
            }
        }
    }
}

impl Drop for Clipboard {
    fn drop(&mut self) {
        unsafe {
            let _ = PostMessageW(Some(HWND(self.hwnd as _)), WM_CLOSE, WPARAM(0), LPARAM(0));
        }
    }
}

struct State {
    on_change: Box<dyn Fn(Vec<ClipItem>)>,
    rx: Receiver<Vec<ClipItem>>,
    own_seq: u32,
    /// What was last sent, and when.
    last_sent: Option<(u64, Instant)>,
}

thread_local! {
    static STATE: RefCell<Option<State>> = const { RefCell::new(None) };
}

pub fn spawn(on_change: impl Fn(Vec<ClipItem>) + Send + 'static) -> Option<Clipboard> {
    let (tx, rx) = channel();
    let (htx, hrx) = channel();
    std::thread::Builder::new()
        .name("clipboard".into())
        .spawn(move || unsafe {
            STATE.with(|s| *s.borrow_mut() = Some(State { on_change: Box::new(on_change), rx, own_seq: 0, last_sent: None }));
            let instance = GetModuleHandleW(None).unwrap_or_default();
            let class = WNDCLASSW { lpfnWndProc: Some(wndproc), hInstance: instance.into(), lpszClassName: w!("GlideClipboard"), ..Default::default() };
            RegisterClassW(&class);
            let hwnd = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("GlideClipboard"),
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
            let _ = AddClipboardFormatListener(hwnd);
            let _ = htx.send(Some(hwnd.0 as isize));
            let mut msg = MSG::default();
            while GetMessageW(&mut msg, None, 0, 0).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        })
        .ok()?;
    let hwnd = hrx.recv().ok()??;
    Some(Clipboard { tx, hwnd })
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_CLIPBOARDUPDATE => {
            let items = STATE.with(|s| {
                let st = s.borrow();
                let own = st.as_ref()?.own_seq == unsafe { GetClipboardSequenceNumber() };
                if own { None } else { read(hwnd) }
            });
            if let Some(items) = items.filter(|i| !i.is_empty()) {
                STATE.with(|s| {
                    if let Some(st) = s.borrow_mut().as_mut() {
                        let (key, now) = (digest(&items), Instant::now());
                        let repeat = st.last_sent.is_some_and(|(k, at)| k == key && now.duration_since(at) < REPEAT);
                        st.last_sent = Some((key, now));
                        if !repeat {
                            (st.on_change)(items);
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
                    if let Some(items) = latest {
                        if write(hwnd, &items) {
                            st.own_seq = unsafe { GetClipboardSequenceNumber() };
                            st.last_sent = None;
                        }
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

fn open(hwnd: HWND) -> bool {
    for _ in 0..20 {
        if unsafe { OpenClipboard(Some(hwnd)) }.is_ok() {
            return true;
        }
        std::thread::sleep(std::time::Duration::from_millis(15));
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
        if let Some(raw) = get_bytes(format(w!("HTML Format")), MAX) {
            if let Some(frag) = cf_html_fragment(&raw) {
                items.push(ClipItem { kind: ClipKind::Html, data: frag });
            }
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
            // A picture offered only as a bitmap (Print Screen, Paint, most
            // apps): prefer CF_DIBV5 (keeps alpha), fall back to CF_DIB, and
            // make PNG once the clipboard is free again.
            bitmap = get_bytes(CF_DIBV5.0 as u32, DIB_MAX).or_else(|| get_bytes(CF_DIB.0 as u32, DIB_MAX));
        }
        let _ = CloseClipboard();
    }
    if let Some(png) = bitmap.and_then(|dib| crate::clipimage::dib_to_png(&dib)) {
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
    let valid = items.iter().any(|i| !i.data.is_empty() && i.data.len() <= MAX);
    if !valid {
        return false;
    }
    // Word and most Windows apps paste a bitmap (CF_DIBV5 / CF_DIB) or PNG:
    // decode before taking the clipboard, so it isn't held while that runs.
    let bitmaps: Vec<Option<crate::clipimage::DibPair>> = items
        .iter()
        .map(|i| {
            if i.kind != ClipKind::Png || i.data.len() > MAX {
                return None;
            }
            let pair = crate::clipimage::png_to_dibs(&i.data);
            if pair.is_none() {
                tracing::warn!("clipboard: failed to decode PNG ({} bytes) for DIB formats", i.data.len());
            }
            pair
        })
        .collect();
    if !open(hwnd) {
        return false;
    }
    unsafe {
        let _ = EmptyClipboard();
        for (item, bitmap) in items.iter().zip(&bitmaps) {
            if item.data.is_empty() || item.data.len() > MAX {
                continue;
            }
            match item.kind {
                ClipKind::Text => {
                    let text = String::from_utf8_lossy(&item.data).replace("\r\n", "\n").replace('\n', "\r\n");
                    let mut bytes: Vec<u8> = text.encode_utf16().chain(Some(0)).flat_map(|u| u.to_le_bytes()).collect();
                    bytes.shrink_to_fit();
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
                        // Put CF_DIB before CF_DIBV5 so Windows' automatic CF_BITMAP
                        // synthesis uses the fast 32-bit BI_RGB path, while apps
                        // requesting CF_DIBV5 or PNG directly still get alpha & DPI.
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
