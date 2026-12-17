//! Clipboard sync. macOS doesn't announce clipboard changes; its change
//! count is cheap to read, so it's polled, as the Mac app does. What a
//! password manager marks as concealed or transient is never sent; copied
//! files go by the files tunnel instead (desk.rs).

use glide_core::{ClipItem, ClipKind};
use objc2::rc::autoreleasepool;
use objc2_app_kit::{
    NSBitmapImageFileType, NSBitmapImageRep, NSPasteboard, NSPasteboardType, NSPasteboardTypeFileURL, NSPasteboardTypeHTML, NSPasteboardTypePNG,
    NSPasteboardTypeRTF, NSPasteboardTypeString, NSPasteboardTypeTIFF,
};
use objc2_foundation::{NSArray, NSData, NSDictionary, NSString};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::mpsc::{RecvTimeoutError, Sender, channel};
use std::time::{Duration, Instant};

/// One item, and a whole clipboard: under the relay's 32 MiB limit on a message.
const MAX: usize = 30 << 20;
/// Apps that write the clipboard twice in a row send it once.
const REPEAT: Duration = Duration::from_secs(2);
const POLL: Duration = Duration::from_millis(250);
/// Marked by password managers and apps that don't want the item kept or synced
/// (nspasteboard.org).
const PRIVATE_TYPES: [&str; 3] = ["org.nspasteboard.ConcealedType", "org.nspasteboard.TransientType", "com.agilebits.onepassword"];

pub struct Clipboard {
    tx: Sender<Vec<ClipItem>>,
}

impl Clipboard {
    /// Puts the viewer's clipboard on this Mac's.
    pub fn set(&self, items: Vec<ClipItem>) {
        let _ = self.tx.send(items);
    }
}

/// Watches the clipboard until the returned handle is dropped.
pub fn spawn(on_change: impl Fn(Vec<ClipItem>) + Send + 'static) -> Option<Clipboard> {
    let (tx, rx) = channel::<Vec<ClipItem>>();
    std::thread::Builder::new()
        .name("clipboard".into())
        .spawn(move || {
            let pb = NSPasteboard::generalPasteboard();
            // Only what's copied from now on goes to the viewer, as on Windows:
            // the viewer's own clipboard arrives at the start and must win.
            let mut seen = pb.changeCount();
            let mut last_sent: Option<(u64, Instant)> = None;
            loop {
                match rx.recv_timeout(POLL) {
                    Ok(first) => {
                        let latest = std::iter::once(first).chain(rx.try_iter()).last().unwrap_or_default();
                        if autoreleasepool(|_| write(&pb, &latest)) {
                            seen = pb.changeCount();
                            last_sent = None;
                        }
                        continue;
                    }
                    Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => break,
                }
                let count = pb.changeCount();
                if count == seen {
                    continue;
                }
                seen = count;
                let items = autoreleasepool(|_| read(&pb));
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
        })
        .ok()?;
    Some(Clipboard { tx })
}

fn digest(items: &[ClipItem]) -> u64 {
    let mut h = DefaultHasher::new();
    for i in items {
        (i.kind as u8).hash(&mut h);
        i.data.hash(&mut h);
    }
    h.finish()
}

fn has_type(types: &NSArray<NSPasteboardType>, name: &NSString) -> bool {
    types.iter().any(|t| &*t == name)
}

/// What the clipboard holds, as the viewer takes it: text with its HTML and
/// RTF, or a picture as PNG.
fn read(pb: &NSPasteboard) -> Vec<ClipItem> {
    let Some(types) = pb.types() else { return Vec::new() };
    if PRIVATE_TYPES.iter().any(|t| has_type(&types, &NSString::from_str(t))) {
        return Vec::new();
    }
    // SAFETY: AppKit's pasteboard type constants.
    let (string, html, rtf, png, tiff, file) = unsafe { (NSPasteboardTypeString, NSPasteboardTypeHTML, NSPasteboardTypeRTF, NSPasteboardTypePNG, NSPasteboardTypeTIFF, NSPasteboardTypeFileURL) };
    if has_type(&types, file) {
        return Vec::new();
    }
    let mut items = Vec::new();
    let mut total = 0;
    let mut add = |kind: ClipKind, data: Option<Vec<u8>>| {
        if let Some(data) = data.filter(|d| !d.is_empty() && total + d.len() <= MAX) {
            total += data.len();
            items.push(ClipItem { kind, data });
        }
    };
    let bytes = |t: &NSString| pb.dataForType(t).map(|d| d.to_vec());
    // Screenshots and copied images: some apps put a file name or URL in the
    // text beside the picture, which isn't what's being copied.
    if !has_type(&types, rtf) && has_type(&types, png) {
        add(ClipKind::Png, bytes(png));
        return items;
    }
    if let Some(s) = pb.stringForType(string) {
        add(ClipKind::Text, Some(s.to_string().into_bytes()));
        add(ClipKind::Html, bytes(html));
        add(ClipKind::Rtf, bytes(rtf));
        return items;
    }
    if has_type(&types, png) {
        add(ClipKind::Png, bytes(png));
    } else if has_type(&types, tiff) {
        add(ClipKind::Png, pb.dataForType(tiff).and_then(|d| tiff_to_png(&d)));
    } else {
        add(ClipKind::Html, bytes(html));
        add(ClipKind::Rtf, bytes(rtf));
    }
    items
}

fn tiff_to_png(data: &NSData) -> Option<Vec<u8>> {
    let rep = NSBitmapImageRep::imageRepWithData(data)?;
    // SAFETY: an empty properties dictionary.
    let png = unsafe { rep.representationUsingType_properties(NSBitmapImageFileType::PNG, &NSDictionary::new()) }?;
    Some(png.to_vec())
}

/// Replaces this Mac's clipboard with the viewer's items.
fn write(pb: &NSPasteboard, items: &[ClipItem]) -> bool {
    // SAFETY: AppKit's pasteboard type constants.
    let (string, html, rtf, png) = unsafe { (NSPasteboardTypeString, NSPasteboardTypeHTML, NSPasteboardTypeRTF, NSPasteboardTypePNG) };
    let valid: Vec<(&NSString, &ClipItem)> = items
        .iter()
        .filter(|i| !i.data.is_empty() && i.data.len() <= MAX)
        .map(|i| {
            let t = match i.kind {
                ClipKind::Text => string,
                ClipKind::Html => html,
                ClipKind::Rtf => rtf,
                ClipKind::Png => png,
            };
            (t, i)
        })
        .collect();
    if valid.is_empty() {
        return false;
    }
    let types: Vec<&NSString> = valid.iter().map(|(t, _)| *t).collect();
    pb.clearContents();
    // SAFETY: no owner; the types are pasteboard type strings.
    unsafe { pb.declareTypes_owner(&NSArray::from_slice(&types), None) };
    for (t, item) in valid {
        if item.kind == ClipKind::Text {
            pb.setString_forType(&NSString::from_str(&String::from_utf8_lossy(&item.data)), t);
        } else {
            pb.setData_forType(Some(&NSData::with_bytes(&item.data)), t);
        }
    }
    true
}
