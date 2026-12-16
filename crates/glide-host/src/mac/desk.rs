//! Files on the Mac's side: dropped files land in Downloads and are shown in
//! Finder, files go through the clipboard as Finder copies them, and the
//! viewer's shared folders appear as a network volume in Finder.

use crate::files::Desk;
use anyhow::{Context, Result, bail};
use objc2::rc::autoreleasepool;
use objc2::runtime::ProtocolObject;
use objc2_app_kit::{NSPasteboard, NSPasteboardTypeFileURL, NSPasteboardWriting, NSWorkspace};
use objc2_foundation::{NSArray, NSURL};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use tracing::warn;

pub struct MacDesk {
    home: PathBuf,
    /// mount_webdav while it mounts the shared folders.
    mounting: Arc<Mutex<Option<Child>>>,
}

impl MacDesk {
    pub fn new() -> MacDesk {
        MacDesk { home: std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("/tmp")), mounting: Arc::default() }
    }

    /// Where shared folders are mounted: a folder of the user's (/Volumes
    /// is root's). Finder lists the volume by its name wherever it's mounted.
    fn mounts(&self) -> PathBuf {
        self.home.join("Library/Application Support/Glide/Host/Shared")
    }
}

impl Desk for MacDesk {
    fn drop_folder(&self) -> (PathBuf, String) {
        (self.home.join("Downloads"), "Downloads".into())
    }

    fn paste_folder(&self) -> PathBuf {
        self.home.join("Library/Application Support/Glide/Host/Pasted").join(glide_core::now_us().to_string())
    }

    fn set_clipboard_files(&self, paths: &[PathBuf]) -> Result<u32> {
        autoreleasepool(|_| {
            let urls: Vec<_> = paths.iter().filter_map(NSURL::from_file_path).map(ProtocolObject::<dyn NSPasteboardWriting>::from_retained).collect();
            let pb = NSPasteboard::generalPasteboard();
            pb.clearContents();
            if !pb.writeObjects(&NSArray::from_retained_slice(&urls)) {
                bail!("The files couldn't be put on the clipboard");
            }
            Ok(pb.changeCount() as u32)
        })
    }

    fn clipboard_files(&self) -> (u32, Option<Vec<PathBuf>>) {
        autoreleasepool(|_| {
            let pb = NSPasteboard::generalPasteboard();
            let count = pb.changeCount() as u32;
            // SAFETY: AppKit's pasteboard type constant.
            let file = unsafe { NSPasteboardTypeFileURL };
            let paths: Vec<PathBuf> = pb
                .pasteboardItems()
                .map(|items| {
                    items
                        .iter()
                        .filter_map(|item| item.stringForType(file))
                        .filter_map(|s| NSURL::URLWithString(&s))
                        // Finder copies file reference URLs (file:///.file/id=…).
                        .filter_map(|u| u.filePathURL())
                        .filter_map(|u| u.to_file_path())
                        .collect()
                })
                .unwrap_or_default();
            (count, (!paths.is_empty()).then_some(paths))
        })
    }

    fn map_drive(&self, port: u16, label: &str) -> Result<String> {
        let root = self.mounts();
        unmount_leftovers(&root);
        // Finder shows the volume's name; it can't hold a slash or colon.
        let name: String = label.chars().map(|c| if c == '/' || c == ':' { '-' } else { c }).collect();
        let name = if name.trim().is_empty() { "Glide".to_string() } else { name };
        let point = root.join(format!("{port}"));
        std::fs::create_dir_all(&point).with_context(|| format!("creating {}", point.display()))?;
        // Mounting asks the WebDAV server for the folders, whose answers come
        // from the viewer through this same helper: so it isn't waited for
        // here. -S: never ask anything (the server has no password).
        let child = Command::new("/sbin/mount_webdav")
            .args(["-S", "-v", &name, &format!("http://127.0.0.1:{port}/")])
            .arg(&point)
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .context("starting mount_webdav")?;
        *self.mounting.lock().unwrap() = Some(child);
        let mounting = self.mounting.clone();
        std::thread::spawn(move || {
            loop {
                let mut slot = mounting.lock().unwrap();
                let Some(child) = slot.as_mut() else { return };
                match child.try_wait() {
                    Ok(None) => {}
                    Ok(Some(status)) => {
                        if !status.success() {
                            let mut err = String::new();
                            if let Some(mut e) = child.stderr.take() {
                                let _ = std::io::Read::read_to_string(&mut e, &mut err);
                            }
                            warn!("the shared folders couldn't be mounted: {}", err.trim());
                        }
                        *slot = None;
                        return;
                    }
                    Err(_) => return,
                }
                drop(slot);
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
        });
        Ok(point.display().to_string())
    }

    fn unmap_drive(&self, drive: &str) {
        if let Some(mut child) = self.mounting.lock().unwrap().take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        unmount(Path::new(drive));
    }

    fn reveal(&self, paths: &[PathBuf]) {
        autoreleasepool(|_| {
            let urls: Vec<_> = paths.iter().filter_map(NSURL::from_file_path).collect();
            if !urls.is_empty() {
                NSWorkspace::sharedWorkspace().activateFileViewerSelectingURLs(&NSArray::from_retained_slice(&urls));
            }
        })
    }
}

fn unmount(point: &Path) {
    let ok = Command::new("/sbin/umount").arg(point).output().is_ok_and(|o| o.status.success());
    if !ok {
        // Open files keep a plain unmount from working; the server is going away anyway.
        let _ = Command::new("/usr/sbin/diskutil").args(["unmount", "force"]).arg(point).output();
    }
    let _ = std::fs::remove_dir(point);
}

/// Mounts left by a session that ended without unmounting: their server is
/// gone, and Finder would stall on them.
fn unmount_leftovers(root: &Path) {
    let Ok(rd) = std::fs::read_dir(root) else { return };
    for e in rd.flatten() {
        unmount(&e.path());
    }
}
