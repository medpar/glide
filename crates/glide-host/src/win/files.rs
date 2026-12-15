//! Windows side of the files helper: the folder under the pointer, files on
//! the clipboard (CF_HDROP), and the Mac's folders as a WebDAV drive.

use anyhow::{Context, Result, bail};
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use windows::Win32::Foundation::{HANDLE, HWND, POINT};
use windows::Win32::System::Com::*;
use windows::Win32::System::DataExchange::*;
use windows::Win32::System::Memory::*;
use windows::Win32::System::Ole::CF_HDROP;
use windows::Win32::System::Variant::VARIANT;
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::Interface;

const NO_WINDOW: u32 = 0x0800_0000;

pub struct WinDesk;

impl WinDesk {
    pub fn new() -> WinDesk {
        // The shell's windows are reached through COM, from this (the main) thread.
        unsafe {
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        }
        WinDesk
    }
}

fn known_folder(id: &windows::core::GUID) -> Option<PathBuf> {
    unsafe {
        let p = SHGetKnownFolderPath(id, KF_FLAG_DEFAULT, None).ok()?;
        let s = p.to_string().ok();
        CoTaskMemFree(Some(p.0 as *const _));
        s.map(PathBuf::from)
    }
}

fn class_of(hwnd: HWND) -> String {
    let mut buf = [0u16; 128];
    let n = unsafe { GetClassNameW(hwnd, &mut buf) };
    String::from_utf16_lossy(&buf[..n.max(0) as usize])
}

/// The folder shown in the Explorer window `top`: its visible tab's.
fn explorer_folder(top: HWND) -> Option<PathBuf> {
    unsafe {
        let windows: IShellWindows = CoCreateInstance(&ShellWindows, None, CLSCTX_ALL).ok()?;
        let count = windows.Count().ok()?;
        let mut fallback = None;
        for i in 0..count {
            let Ok(disp) = windows.Item(&VARIANT::from(i)) else { continue };
            let Ok(browser) = disp.cast::<IWebBrowser2>() else { continue };
            let Ok(h) = browser.HWND() else { continue };
            if h.0 as isize != top.0 as isize {
                continue;
            }
            let Ok(sp) = browser.cast::<IServiceProvider>() else { continue };
            let Ok(shell_browser) = sp.QueryService::<IShellBrowser>(&SID_STopLevelBrowser) else { continue };
            let Some(path) = shell_browser_path(&shell_browser) else { continue };
            // With tabs, every tab is listed; the one on screen is visible.
            let visible = shell_browser.GetWindow().map(|tab| IsWindowVisible(tab).as_bool()).unwrap_or(true);
            if visible {
                return Some(path);
            }
            fallback.get_or_insert(path);
        }
        fallback
    }
}

unsafe fn shell_browser_path(b: &IShellBrowser) -> Option<PathBuf> {
    unsafe {
        let view = b.QueryActiveShellView().ok()?;
        let fv: IFolderView = view.cast().ok()?;
        let pf: IPersistFolder2 = fv.GetFolder().ok()?;
        let pidl = pf.GetCurFolder().ok()?;
        let mut buf = [0u16; 260];
        let ok = SHGetPathFromIDListW(pidl, &mut buf).as_bool();
        CoTaskMemFree(Some(pidl as *const _));
        if !ok {
            return None;
        }
        let n = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        let p = PathBuf::from(String::from_utf16_lossy(&buf[..n]));
        p.is_dir().then_some(p)
    }
}

fn run(cmd: &str, args: &[&str]) -> Result<String> {
    let out = std::process::Command::new(cmd).args(args).creation_flags(NO_WINDOW).output().with_context(|| format!("running {cmd}"))?;
    let text = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    if !out.status.success() {
        bail!("{} failed: {}", cmd, text.trim());
    }
    Ok(text)
}

fn open_clipboard() -> bool {
    for _ in 0..20 {
        if unsafe { OpenClipboard(None) }.is_ok() {
            return true;
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
    false
}

impl crate::files::Desk for WinDesk {
    fn drop_folder(&self) -> (PathBuf, String) {
        let mut pt = POINT::default();
        unsafe {
            if GetCursorPos(&mut pt).is_ok() {
                let hwnd = WindowFromPoint(pt);
                let top = GetAncestor(hwnd, GA_ROOT);
                let class = class_of(top);
                if class == "CabinetWClass" || class == "ExploreWClass" {
                    if let Some(p) = explorer_folder(top) {
                        let place = p.display().to_string();
                        return (p, place);
                    }
                }
                if class == "Progman" || class == "WorkerW" {
                    if let Some(p) = known_folder(&FOLDERID_Desktop) {
                        return (p, "Desktop".into());
                    }
                }
            }
        }
        let p = known_folder(&FOLDERID_Downloads).unwrap_or_else(|| std::env::temp_dir());
        (p, "Downloads".into())
    }

    fn paste_folder(&self) -> PathBuf {
        let base = known_folder(&FOLDERID_LocalAppData).unwrap_or_else(std::env::temp_dir);
        base.join("Glide").join("Pasted").join(format!("{}", glide_core::now_us()))
    }

    fn set_clipboard_files(&self, paths: &[PathBuf]) -> Result<u32> {
        // DROPFILES, then each path NUL-terminated, then one more NUL.
        let mut wide: Vec<u16> = Vec::new();
        for p in paths {
            wide.extend(p.as_os_str().to_string_lossy().encode_utf16());
            wide.push(0);
        }
        wide.push(0);
        let header = std::mem::size_of::<DROPFILES>();
        let size = header + wide.len() * 2;
        unsafe {
            if !open_clipboard() {
                bail!("The PC's clipboard is busy");
            }
            let result = (|| -> Result<()> {
                EmptyClipboard()?;
                let h = GlobalAlloc(GMEM_MOVEABLE, size)?;
                let p = GlobalLock(h) as *mut u8;
                if p.is_null() {
                    bail!("GlobalLock failed");
                }
                let df = DROPFILES { pFiles: header as u32, pt: POINT::default(), fNC: false.into(), fWide: true.into() };
                std::ptr::copy_nonoverlapping(&df as *const DROPFILES as *const u8, p, header);
                std::ptr::copy_nonoverlapping(wide.as_ptr() as *const u8, p.add(header), wide.len() * 2);
                let _ = GlobalUnlock(h);
                SetClipboardData(CF_HDROP.0 as u32, Some(HANDLE(h.0)))?;
                // Paste copies, rather than moves.
                let effect = RegisterClipboardFormatW(windows::core::w!("Preferred DropEffect"));
                if let Ok(h2) = GlobalAlloc(GMEM_MOVEABLE, 4) {
                    let q = GlobalLock(h2) as *mut u32;
                    if !q.is_null() {
                        *q = 1;
                        let _ = GlobalUnlock(h2);
                        let _ = SetClipboardData(effect, Some(HANDLE(h2.0)));
                    }
                }
                Ok(())
            })();
            let _ = CloseClipboard();
            result?;
            Ok(GetClipboardSequenceNumber())
        }
    }

    fn clipboard_files(&self) -> (u32, Option<Vec<PathBuf>>) {
        unsafe {
            let seq = GetClipboardSequenceNumber();
            if IsClipboardFormatAvailable(CF_HDROP.0 as u32).is_err() {
                return (seq, None);
            }
            if !open_clipboard() {
                return (seq, None);
            }
            let mut out = Vec::new();
            if let Ok(h) = GetClipboardData(CF_HDROP.0 as u32) {
                let hdrop = HDROP(h.0);
                let n = DragQueryFileW(hdrop, u32::MAX, None);
                for i in 0..n {
                    let len = DragQueryFileW(hdrop, i, None) as usize;
                    let mut buf = vec![0u16; len + 1];
                    DragQueryFileW(hdrop, i, Some(&mut buf));
                    out.push(PathBuf::from(String::from_utf16_lossy(&buf[..len])));
                }
            }
            let _ = CloseClipboard();
            (seq, Some(out))
        }
    }

    fn map_drive(&self, port: u16, label: &str) -> Result<String> {
        // Drives left behind by an earlier session that ended abruptly.
        if let Ok(list) = run("net", &["use"]) {
            for line in list.lines().filter(|l| l.contains("\\\\localhost@") && l.contains("DavWWWRoot")) {
                if let Some(letter) = line.split_whitespace().find(|w| w.len() == 2 && w.ends_with(':')) {
                    let _ = run("net", &["use", letter, "/delete", "/y"]);
                }
            }
        }
        let used = unsafe { windows::Win32::Storage::FileSystem::GetLogicalDrives() };
        let letter = (b'D'..=b'Z').rev().find(|c| used & (1 << (c - b'A')) == 0).context("No drive letter is free")?;
        let drive = format!("{}:", letter as char);
        let unc = format!("\\\\localhost@{port}\\DavWWWRoot");
        run("net", &["use", &drive, &unc, "/persistent:no"]).map_err(|e| {
            anyhow::anyhow!("{e:#}. The WebClient service has to be running on the PC.")
        })?;
        // The name Explorer shows for the drive.
        let key = format!("HKCU\\Software\\Microsoft\\Windows\\CurrentVersion\\Explorer\\MountPoints2\\##localhost@{port}#DavWWWRoot");
        let _ = run("reg", &["add", &key, "/v", "_LabelFromReg", "/t", "REG_SZ", "/d", label, "/f"]);
        Ok(drive)
    }

    fn unmap_drive(&self, drive: &str) {
        let _ = run("net", &["use", drive, "/delete", "/y"]);
    }
}

/// Run by the service before a files tunnel: lets the WebDAV redirector
/// carry files up to 4 GB (50 MB by default) and starts it.
pub fn prepare_webclient() {
    const KEY: &str = "HKLM\\SYSTEM\\CurrentControlSet\\Services\\WebClient\\Parameters";
    let limit_set = run("reg", &["query", KEY, "/v", "FileSizeLimitInBytes"]).map(|o| o.to_lowercase().contains("0xffffffff")).unwrap_or(false);
    let mut restart = false;
    if !limit_set && run("reg", &["add", KEY, "/v", "FileSizeLimitInBytes", "/t", "REG_DWORD", "/d", "4294967295", "/f"]).is_ok() {
        restart = true;
    }
    let running = run("sc", &["query", "WebClient"]).map(|o| o.contains("RUNNING")).unwrap_or(false);
    if running && restart {
        let _ = run("net", &["stop", "WebClient", "/y"]);
    }
    if !running || restart {
        if let Err(e) = run("net", &["start", "WebClient"]) {
            tracing::warn!("WebClient: {e:#}");
        }
    }
}
