//! GNOME's side of file transfer, in the files helper: files dropped from
//! the Mac land in Downloads and are shown in Files; files pasted from the
//! Mac go on the clipboard as GNOME Files puts copied files there; files
//! copied on the PC are offered to the Mac; the Mac's shared folders appear
//! in Files through GVfs.

use super::clipboard::{FILE_TYPES, read_fd, serve};
use super::mutter::{ClipSignal, Session};
use crate::files::Desk;
use anyhow::{Context, Result};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tracing::{debug, info, warn};

#[derive(Default)]
struct Clip {
    /// Counts clipboard changes, ours included.
    seq: u32,
    /// The types another program's clipboard has.
    types: Vec<String>,
    /// What was read for `seq`.
    files: Option<(u32, Option<Vec<PathBuf>>)>,
    /// The files we offer, as each file type wants them.
    offer: Vec<(String, Vec<u8>)>,
}

pub struct LinuxDesk {
    session: Mutex<Option<Arc<Session>>>,
    clip: Arc<Mutex<Clip>>,
}

impl LinuxDesk {
    pub fn new() -> LinuxDesk {
        LinuxDesk { session: Mutex::new(None), clip: Arc::default() }
    }

    /// The remote desktop session that holds the clipboard, made when first needed.
    fn session(&self) -> Result<Arc<Session>> {
        let mut slot = self.session.lock().unwrap();
        if let Some(s) = slot.as_ref().filter(|s| !s.closed()) {
            return Ok(s.clone());
        }
        let s = Arc::new(Session::new(false)?);
        let (clip, weak) = (self.clip.clone(), Arc::downgrade(&s));
        s.enable_clipboard(move |news| match news {
            ClipSignal::OwnerChanged { ours: true, .. } => {}
            // The offer stays: Mutter asks only the owner for it, and a new
            // session hears of the owner it found after its first offer.
            ClipSignal::OwnerChanged { mime_types, ours: false } => {
                let mut c = clip.lock().unwrap();
                c.seq = c.seq.wrapping_add(1);
                c.types = mime_types;
            }
            ClipSignal::Transfer { mime, serial } => {
                let Some(s) = weak.upgrade() else { return };
                let data = clip.lock().unwrap().offer.iter().find(|(t, _)| *t == mime).map(|(_, d)| d.clone());
                serve(s, serial, data);
            }
        })?;
        *slot = Some(s.clone());
        Ok(s)
    }
}

impl Desk for LinuxDesk {
    fn drop_folder(&self) -> (PathBuf, String) {
        let dir = downloads();
        let _ = std::fs::create_dir_all(&dir);
        let name = dir.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "Downloads".into());
        (dir, name)
    }

    fn paste_folder(&self) -> PathBuf {
        let cache = std::env::var_os("XDG_CACHE_HOME").map(PathBuf::from).filter(|p| p.is_absolute()).unwrap_or_else(|| home().join(".cache"));
        cache.join("glide").join("paste").join(format!("{}", glide_core::now_us()))
    }

    fn set_clipboard_files(&self, paths: &[PathBuf]) -> Result<u32> {
        let s = self.session()?;
        let uris: Vec<String> = paths.iter().map(|p| file_uri(p)).collect();
        let gnome = format!("copy\n{}", uris.join("\n"));
        let list = uris.iter().map(|u| format!("{u}\r\n")).collect::<String>();
        let seq = {
            let mut c = self.clip.lock().unwrap();
            c.offer = vec![(FILE_TYPES[0].to_string(), gnome.into_bytes()), (FILE_TYPES[1].to_string(), list.into_bytes())];
            c.seq = c.seq.wrapping_add(1);
            c.types.clear();
            c.files = None;
            c.seq
        };
        s.set_selection(&FILE_TYPES)?;
        Ok(seq)
    }

    fn clipboard_files(&self) -> (u32, Option<Vec<PathBuf>>) {
        let Ok(s) = self.session() else { return (0, None) };
        let (seq, types) = {
            let c = self.clip.lock().unwrap();
            if let Some((at, files)) = &c.files {
                if *at == c.seq {
                    return (c.seq, files.clone());
                }
            }
            (c.seq, c.types.clone())
        };
        let files = FILE_TYPES.iter().find(|t| types.iter().any(|x| x == *t)).and_then(|t| {
            let data = s.selection_read(t).and_then(|fd| read_fd(fd, 4 << 20, Duration::from_secs(5)));
            match data {
                Ok(d) => Some(parse_file_list(&String::from_utf8_lossy(&d))),
                Err(e) => {
                    debug!("copied files: {e:#}");
                    None
                }
            }
        });
        let files = files.filter(|f| !f.is_empty());
        let mut c = self.clip.lock().unwrap();
        if c.seq == seq {
            c.files = Some((seq, files.clone()));
        }
        (seq, files)
    }

    fn map_drive(&self, port: u16, label: &str) -> Result<String> {
        let url = format!("dav://127.0.0.1:{port}/");
        // Mounting reads the folder, and the Mac's answers arrive through
        // the loop that called us: waiting here would wait forever.
        let child = std::process::Command::new("gio")
            .args(["mount", &url])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .context("gio isn't installed")?;
        let label = label.to_string();
        std::thread::spawn(move || match child.wait_with_output() {
            Ok(out) if out.status.success() => info!("the Mac's folders ({label}) are in Files"),
            Ok(out) => warn!("can't show the Mac's folders: {}", String::from_utf8_lossy(&out.stderr).trim()),
            Err(e) => warn!("can't show the Mac's folders: {e}"),
        });
        Ok(url)
    }

    fn unmap_drive(&self, drive: &str) {
        let _ = std::process::Command::new("gio").args(["mount", "-u", drive]).output();
    }

    fn reveal(&self, paths: &[PathBuf]) {
        let uris: Vec<String> = paths.iter().map(|p| file_uri(p)).collect();
        let shown = zbus::blocking::Connection::session().and_then(|c| {
            c.call_method(
                Some("org.freedesktop.FileManager1"),
                "/org/freedesktop/FileManager1",
                Some("org.freedesktop.FileManager1"),
                "ShowItems",
                &(uris, ""),
            )
        });
        if let Err(e) = shown {
            warn!("can't show the files: {e}");
        }
    }
}

fn home() -> PathBuf {
    std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(std::env::temp_dir)
}

/// The user's Downloads folder, as user-dirs.dirs names it.
pub fn downloads() -> PathBuf {
    let home = home();
    let config = std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from).filter(|p| p.is_absolute()).unwrap_or_else(|| home.join(".config"));
    let named = std::fs::read_to_string(config.join("user-dirs.dirs")).ok().and_then(|s| user_dir(&s, "XDG_DOWNLOAD_DIR", &home));
    named.unwrap_or_else(|| home.join("Downloads"))
}

fn user_dir(file: &str, key: &str, home: &Path) -> Option<PathBuf> {
    let line = file.lines().map(str::trim).find(|l| l.starts_with(key) && l[key.len()..].trim_start().starts_with('='))?;
    let value = line.split_once('=')?.1.trim().trim_matches('"');
    let path = match value.strip_prefix("$HOME") {
        Some(rest) => home.join(rest.trim_start_matches('/')),
        None if value.starts_with('/') => PathBuf::from(value),
        None => return None,
    };
    // "$HOME/" alone means the folder isn't wanted.
    (path != home).then_some(path)
}

fn file_uri(p: &Path) -> String {
    use percent_encoding::{AsciiSet, CONTROLS, utf8_percent_encode};
    const PATH: &AsciiSet = &CONTROLS.add(b' ').add(b'"').add(b'#').add(b'%').add(b'<').add(b'>').add(b'?').add(b'[').add(b']').add(b'\\').add(b'^').add(b'`').add(b'{').add(b'|').add(b'}');
    format!("file://{}", utf8_percent_encode(&p.to_string_lossy(), PATH))
}

/// Paths from GNOME's copied-files list ("copy" or "cut", then URIs) or a
/// URI list.
fn parse_file_list(text: &str) -> Vec<PathBuf> {
    text.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#') && *l != "copy" && *l != "cut")
        .filter_map(|l| l.strip_prefix("file://"))
        .map(|rest| {
            // file://host/path: only local files count.
            let path = if rest.starts_with('/') { rest } else { rest.split_once('/').map(|(_, p)| p).unwrap_or("") };
            let decoded = percent_encoding::percent_decode_str(path).decode_utf8_lossy().into_owned();
            PathBuf::from(if decoded.starts_with('/') { decoded } else { format!("/{decoded}") })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_lists() {
        let gnome = "copy\nfile:///home/a/My%20File.txt\nfile:///tmp/b";
        assert_eq!(parse_file_list(gnome), vec![PathBuf::from("/home/a/My File.txt"), PathBuf::from("/tmp/b")]);
        let list = "# comment\r\nfile:///x/y%23z\r\n";
        assert_eq!(parse_file_list(list), vec![PathBuf::from("/x/y#z")]);
        assert_eq!(file_uri(Path::new("/home/a/My File#1.txt")), "file:///home/a/My%20File%231.txt");
    }

    #[test]
    fn user_dirs() {
        let home = Path::new("/home/a");
        let file = "# x\nXDG_DESKTOP_DIR=\"$HOME/Desktop\"\nXDG_DOWNLOAD_DIR=\"$HOME/Téléchargements\"\n";
        assert_eq!(user_dir(file, "XDG_DOWNLOAD_DIR", home), Some(PathBuf::from("/home/a/Téléchargements")));
        assert_eq!(user_dir("XDG_DOWNLOAD_DIR=\"$HOME/\"", "XDG_DOWNLOAD_DIR", home), None);
        assert_eq!(user_dir("XDG_DOWNLOAD_DIR=\"/data/dl\"", "XDG_DOWNLOAD_DIR", home), Some(PathBuf::from("/data/dl")));
    }
}
