//! Clipboard both ways while the session window is in front: text, HTML,
//! RTF and pictures (PNG). Items a password manager marks as secret are
//! never sent, nor anything over 30 MiB.

use glide_core::{ClipItem, ClipKind};
use gtk::gio::prelude::*;
use gtk::prelude::*;
use gtk::{gdk, gio, glib};
use std::cell::{Cell, RefCell};
use std::rc::Rc;

const MAX_BYTES: usize = 30 * 1024 * 1024;

fn digest(items: &[ClipItem]) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    for i in items {
        (i.kind as u8).hash(&mut h);
        i.data.hash(&mut h);
    }
    h.finish()
}

fn text_digest(text: &str) -> u64 {
    digest(&[ClipItem { kind: ClipKind::Text, data: text.as_bytes().to_vec() }])
}

pub struct ClipboardSync {
    clipboard: gdk::Clipboard,
    pub to_remote: Cell<bool>,
    pub to_local: Cell<bool>,
    /// Sending works only while this says the window is in front.
    pub focused: Box<dyn Fn() -> bool>,
    send: Box<dyn Fn(Vec<ClipItem>)>,
    handler: RefCell<Option<glib::SignalHandlerId>>,
    last_sent: Cell<u64>,
    /// Text the PC sent last; this computer doesn't send it back.
    last_received: Cell<u64>,
    /// The PC's clipboard, put here once the window is in front again.
    waiting: RefCell<Option<Vec<ClipItem>>>,
    reading: Cell<bool>,
    /// The PC's last text, for test runs.
    remote_text: RefCell<Option<String>>,
}

impl ClipboardSync {
    pub fn new(focused: Box<dyn Fn() -> bool>, send: Box<dyn Fn(Vec<ClipItem>)>) -> Rc<ClipboardSync> {
        let clipboard = gdk::Display::default().expect("a display").clipboard();
        Rc::new(ClipboardSync {
            clipboard,
            to_remote: Cell::new(false),
            to_local: Cell::new(false),
            focused,
            send,
            handler: RefCell::new(None),
            last_sent: Cell::new(0),
            last_received: Cell::new(0),
            waiting: RefCell::new(None),
            reading: Cell::new(false),
            remote_text: RefCell::new(None),
        })
    }

    pub fn start(self: &Rc<Self>, mode: crate::store::ClipboardMode) {
        self.to_remote.set(mode.wire().to_remote());
        self.to_local.set(mode.wire().to_local());
        if self.handler.borrow().is_none() {
            let weak = Rc::downgrade(self);
            let id = self.clipboard.connect_changed(move |_| {
                if let Some(me) = weak.upgrade() {
                    me.local_changed();
                }
            });
            self.handler.replace(Some(id));
        }
        // What was copied before connecting counts too.
        self.local_changed();
    }

    pub fn stop(&self) {
        if let Some(id) = self.handler.take() {
            self.clipboard.disconnect(id);
        }
        self.waiting.take();
    }

    /// The window came to the front.
    pub fn focus_in(self: &Rc<Self>) {
        if let Some(items) = self.waiting.take() {
            self.put_local(items);
        } else {
            self.local_changed();
        }
    }

    fn local_changed(self: &Rc<Self>) {
        if !self.to_remote.get() || !(self.focused)() || self.clipboard.is_local() || self.reading.get() {
            return;
        }
        let formats = self.clipboard.formats();
        // KeePassXC, KDE and others mark passwords this way.
        if formats.contain_mime_type("x-kde-passwordManagerHint") {
            return;
        }
        let me = self.clone();
        self.reading.set(true);
        glib::spawn_future_local(async move {
            let items = read_items(&me.clipboard, &formats).await;
            me.reading.set(false);
            if items.is_empty() {
                return;
            }
            let d = digest(&items);
            let text_only = items.iter().find(|i| i.kind == ClipKind::Text).map(|i| digest(std::slice::from_ref(i)));
            if d == me.last_sent.get() || text_only == Some(me.last_received.get()) {
                return;
            }
            me.last_sent.set(d);
            (me.send)(items);
        });
    }

    /// The PC's clipboard changed.
    pub fn remote(self: &Rc<Self>, items: Vec<ClipItem>) {
        if !self.to_local.get() || items.is_empty() {
            return;
        }
        if let Some(t) = items.iter().find(|i| i.kind == ClipKind::Text) {
            self.remote_text.replace(Some(String::from_utf8_lossy(&t.data).to_string()));
        }
        if (self.focused)() {
            self.put_local(items);
        } else {
            self.waiting.replace(Some(items));
        }
    }

    fn put_local(&self, items: Vec<ClipItem>) {
        let mut providers = Vec::new();
        for item in &items {
            match item.kind {
                ClipKind::Text => {
                    let text = String::from_utf8_lossy(&item.data).to_string();
                    self.last_received.set(text_digest(&text));
                    providers.push(gdk::ContentProvider::for_value(&text.to_value()));
                }
                ClipKind::Html => {
                    providers.push(gdk::ContentProvider::for_bytes("text/html", &glib::Bytes::from(&item.data)));
                }
                ClipKind::Rtf => {
                    let b = glib::Bytes::from(&item.data);
                    providers.push(gdk::ContentProvider::for_bytes("text/rtf", &b));
                    providers.push(gdk::ContentProvider::for_bytes("application/rtf", &b));
                }
                ClipKind::Png => match gdk::Texture::from_bytes(&glib::Bytes::from(&item.data)) {
                    Ok(t) => providers.push(gdk::ContentProvider::for_value(&t.to_value())),
                    Err(_) => providers.push(gdk::ContentProvider::for_bytes("image/png", &glib::Bytes::from(&item.data))),
                },
            }
        }
        if providers.is_empty() {
            return;
        }
        self.last_sent.set(digest(&items));
        let union = gdk::ContentProvider::new_union(&providers);
        if let Err(e) = self.clipboard.set_content(Some(&union)) {
            eprintln!("glide: clipboard: {e}");
        }
    }

    /// The text on this computer's clipboard (test runs).
    pub async fn local_text(&self) -> Option<String> {
        self.clipboard.read_text_future().await.ok().flatten().map(|s| s.to_string())
    }

    /// The text the PC sent last (test runs).
    pub fn remote_text(&self) -> Option<String> {
        self.remote_text.borrow().clone()
    }

    /// Sends text as if it had been copied here (test runs).
    pub fn send_text(&self, text: &str) {
        let items = vec![ClipItem { kind: ClipKind::Text, data: text.as_bytes().to_vec() }];
        self.last_sent.set(digest(&items));
        (self.send)(items);
    }
}

async fn read_bytes(clipboard: &gdk::Clipboard, mime: &str) -> Option<Vec<u8>> {
    let (stream, _) = clipboard.read_future(&[mime], glib::Priority::DEFAULT).await.ok()?;
    let out = gio::MemoryOutputStream::new_resizable();
    out.splice_future(
        &stream,
        gio::OutputStreamSpliceFlags::CLOSE_SOURCE | gio::OutputStreamSpliceFlags::CLOSE_TARGET,
        glib::Priority::DEFAULT,
    )
    .await
    .ok()?;
    let bytes = out.steal_as_bytes();
    (bytes.len() <= MAX_BYTES).then(|| bytes.to_vec())
}

async fn read_items(clipboard: &gdk::Clipboard, formats: &gdk::ContentFormats) -> Vec<ClipItem> {
    let mut items = Vec::new();
    let mut total = 0usize;
    let mut add = |items: &mut Vec<ClipItem>, kind: ClipKind, data: Vec<u8>| {
        if !data.is_empty() && total + data.len() <= MAX_BYTES {
            total += data.len();
            items.push(ClipItem { kind, data });
        }
    };
    if formats.contain_mime_type("text/plain;charset=utf-8")
        || formats.contain_mime_type("text/plain")
        || formats.contain_mime_type("UTF8_STRING")
        || formats.contains_type(glib::Type::STRING)
    {
        if let Ok(Some(text)) = clipboard.read_text_future().await {
            add(&mut items, ClipKind::Text, text.as_bytes().to_vec());
        }
    }
    if formats.contain_mime_type("text/html") {
        if let Some(html) = read_bytes(clipboard, "text/html").await {
            add(&mut items, ClipKind::Html, html);
        }
    }
    for rtf in ["text/rtf", "application/rtf"] {
        if formats.contain_mime_type(rtf) {
            if let Some(data) = read_bytes(clipboard, rtf).await {
                add(&mut items, ClipKind::Rtf, data);
            }
            break;
        }
    }
    if formats.contain_mime_type("image/png") {
        if let Some(png) = read_bytes(clipboard, "image/png").await {
            add(&mut items, ClipKind::Png, png);
        }
    } else if formats.contains_type(gdk::Texture::static_type())
        || formats.mime_types().iter().any(|m| m.starts_with("image/"))
    {
        if let Ok(t) = clipboard.read_texture_future().await {
            if let Some(t) = t {
                add(&mut items, ClipKind::Png, t.save_to_png_bytes().to_vec());
            }
        }
    }
    items
}
