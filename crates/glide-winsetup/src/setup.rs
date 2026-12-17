//! Installs Glide Connect for the person running the setup, with no admin
//! rights: the app in %LOCALAPPDATA%\Programs\Glide Connect, a Start menu
//! shortcut and an entry in Settings > Apps, all their own. Nothing here
//! touches the Glide host (its folder, service, shortcut or registry), and
//! the only process it waits for is the app, through the mutex it holds.
//!
//! GlideConnectSetup.exe               installs, then opens the app
//!   /silent [/relaunch] [/wait PID]   an update: no windows; waits for the
//!                                     app (PID) to quit, opens it again
//! Uninstall.exe /uninstall [/silent]  removes it all but the person's data
//!                                     (%LOCALAPPDATA%\Glide Connect)

use crate::payload;
use anyhow::{Context, Result, bail};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};
use windows::Win32::Foundation::*;
use windows::Win32::System::Com::*;
use windows::Win32::System::Registry::*;
use windows::Win32::System::Threading::*;
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{GUID, HSTRING, Interface, PCWSTR, w};

const APP: &str = "Glide Connect";
const EXE: &str = "GlideConnect.exe";
const UNINSTALLER: &str = "Uninstall.exe";
const UNINSTALL_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Uninstall\GlideConnect";
/// Held by the app while it runs.
const APP_MUTEX: PCWSTR = w!("Local\\GlideConnect");
const SETUP_MUTEX: PCWSTR = w!("Local\\GlideConnectSetup");
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// The release, as glide-core has it (`GLIDE_VERSION` for update tests).
const VERSION: &str = match option_env!("GLIDE_VERSION") {
    Some(v) => v,
    None => env!("CARGO_PKG_VERSION"),
};

#[derive(Default)]
struct Options {
    silent: bool,
    uninstall: bool,
    relaunch: bool,
    wait: Option<u32>,
}

/// The person chose Cancel: no error to show.
#[derive(Debug)]
struct Cancelled;

impl std::fmt::Display for Cancelled {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str("cancelled")
    }
}

impl std::error::Error for Cancelled {}

pub fn run() -> i32 {
    let mut opts = Options::default();
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.to_ascii_lowercase().as_str() {
            "/silent" => opts.silent = true,
            "/uninstall" => opts.uninstall = true,
            "/relaunch" => opts.relaunch = true,
            "/wait" => opts.wait = args.next().and_then(|p| p.parse().ok()),
            _ => {}
        }
    }
    // One setup at a time; a second one leaves it to the first.
    let _single = unsafe { CreateMutexW(None, true, SETUP_MUTEX) };
    if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        return 0;
    }
    // Nothing keeps the app's folder busy from here.
    let _ = std::env::set_current_dir(std::env::temp_dir());
    let r = if opts.uninstall { uninstall(&opts) } else { install(&opts) };
    let what = if opts.uninstall { "uninstall" } else { "install" };
    match r {
        Ok(()) => {
            log(&format!("{what} {VERSION}: done"));
            0
        }
        Err(e) if e.is::<Cancelled>() => 1,
        Err(e) => {
            log(&format!("{what} {VERSION}: {e:#}"));
            if !opts.silent {
                message(&format!("{e:#}"), MB_OK | MB_ICONERROR);
            }
            1
        }
    }
}

fn message(text: &str, style: MESSAGEBOX_STYLE) -> MESSAGEBOX_RESULT {
    unsafe { MessageBoxW(None, &HSTRING::from(text), &HSTRING::from(APP), style) }
}

/// The last runs, for when a silent update goes wrong.
fn log(line: &str) {
    let Ok(base) = known_folder(&FOLDERID_LocalAppData) else { return };
    let path = base.join(APP).join("setup.log");
    let _ = std::fs::create_dir_all(base.join(APP));
    let mut text = std::fs::read_to_string(&path).unwrap_or_default();
    if text.len() > 32 << 10 {
        text.clear();
    }
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
    text.push_str(&format!("{now} {line}\n"));
    let _ = std::fs::write(path, text);
}

fn known_folder(id: &GUID) -> Result<PathBuf> {
    unsafe {
        let p = SHGetKnownFolderPath(id, KF_FLAG_CREATE, None)?;
        let path = PathBuf::from(p.to_string()?);
        CoTaskMemFree(Some(p.0 as *const _));
        Ok(path)
    }
}

fn app_running() -> bool {
    match unsafe { OpenMutexW(SYNCHRONIZATION_SYNCHRONIZE, false, APP_MUTEX) } {
        Ok(h) => {
            unsafe {
                let _ = CloseHandle(h);
            }
            true
        }
        Err(_) => false,
    }
}

/// Waits for Glide Connect to quit: the process that started an update,
/// then the app itself, up to a minute when silent, else as long as the
/// person wants.
fn wait_for_app(opts: &Options) -> Result<()> {
    if let Some(pid) = opts.wait
        && let Ok(h) = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, false, pid) }
    {
        unsafe {
            WaitForSingleObject(h, 60_000);
            let _ = CloseHandle(h);
        }
    }
    let deadline = Instant::now() + Duration::from_secs(60);
    while app_running() {
        if !opts.silent {
            if message("Quit Glide Connect, then try again.", MB_RETRYCANCEL | MB_ICONINFORMATION) != IDRETRY {
                bail!(Cancelled);
            }
        } else if Instant::now() > deadline {
            bail!("Glide Connect is still open");
        } else {
            std::thread::sleep(Duration::from_millis(500));
        }
    }
    Ok(())
}

fn install(opts: &Options) -> Result<()> {
    let exe = std::env::current_exe()?;
    let bytes = std::fs::read(&exe).context("reading the setup")?;
    let (stub, zip) = payload::split(&bytes).context("This setup is incomplete. Download it again.")?;
    let programs = known_folder(&FOLDERID_UserProgramFiles)?;
    let dir = programs.join(APP);
    let new = programs.join(format!("{APP}.new"));
    let old = programs.join(format!("{APP}.old"));
    let _ = std::fs::remove_dir_all(&new);
    let _ = std::fs::remove_dir_all(&old);
    let zip = payload::unpack(zip).context("This setup is damaged. Download it again.")?;
    let size = payload::extract(&zip, &new).context("unpacking Glide Connect")?;
    if !new.join(EXE).is_file() {
        let _ = std::fs::remove_dir_all(&new);
        bail!("This setup is incomplete. Download it again.");
    }
    std::fs::write(new.join(UNINSTALLER), stub)?;
    if let Err(e) = wait_for_app(opts).and_then(|_| replace(&dir, &new, &old)) {
        let _ = std::fs::remove_dir_all(&new);
        return Err(e);
    }
    let _ = std::fs::remove_dir_all(&old);
    register(&dir, size + stub.len() as u64)?;
    shortcut(&dir)?;
    if !opts.silent || opts.relaunch {
        Command::new(dir.join(EXE)).current_dir(&dir).spawn().context("opening Glide Connect")?;
    }
    Ok(())
}

/// Swaps the new version in. The old one is moved aside, not deleted, so a
/// failure leaves it working.
fn replace(dir: &Path, new: &Path, old: &Path) -> Result<()> {
    if dir.exists() {
        retry(|| std::fs::rename(dir, old)).context("Glide Connect's folder is in use. Close what has it open and try again")?;
    }
    if let Err(e) = retry(|| std::fs::rename(new, dir)) {
        let _ = std::fs::rename(old, dir);
        return Err(e).context("installing Glide Connect");
    }
    Ok(())
}

/// A file just closed can stay locked for a moment (antivirus, indexing).
fn retry(f: impl Fn() -> std::io::Result<()>) -> std::io::Result<()> {
    let mut tries = 0;
    loop {
        match f() {
            Err(_) if tries < 20 => {
                tries += 1;
                std::thread::sleep(Duration::from_millis(500));
            }
            r => return r,
        }
    }
}

fn reg_set(name: &str, value: &str) -> Result<()> {
    let data: Vec<u16> = value.encode_utf16().chain(Some(0)).collect();
    unsafe {
        RegSetKeyValueW(
            HKEY_CURRENT_USER,
            &HSTRING::from(UNINSTALL_KEY),
            &HSTRING::from(name),
            REG_SZ.0,
            Some(data.as_ptr() as *const _),
            (data.len() * 2) as u32,
        )
        .ok()?;
    }
    Ok(())
}

fn reg_set_dword(name: &str, value: u32) -> Result<()> {
    unsafe {
        RegSetKeyValueW(
            HKEY_CURRENT_USER,
            &HSTRING::from(UNINSTALL_KEY),
            &HSTRING::from(name),
            REG_DWORD.0,
            Some(&value as *const u32 as *const _),
            4,
        )
        .ok()?;
    }
    Ok(())
}

/// The entry in Settings > Apps > Installed apps.
fn register(dir: &Path, bytes: u64) -> Result<()> {
    let uninstaller = dir.join(UNINSTALLER).display().to_string();
    reg_set("DisplayName", APP)?;
    reg_set("DisplayVersion", VERSION)?;
    reg_set("Publisher", "Glide")?;
    reg_set("DisplayIcon", &dir.join(EXE).display().to_string())?;
    reg_set("InstallLocation", &dir.display().to_string())?;
    reg_set("UninstallString", &format!("\"{uninstaller}\" /uninstall"))?;
    reg_set("QuietUninstallString", &format!("\"{uninstaller}\" /uninstall /silent"))?;
    reg_set_dword("NoModify", 1)?;
    reg_set_dword("NoRepair", 1)?;
    reg_set_dword("EstimatedSize", (bytes / 1024) as u32)?;
    Ok(())
}

fn start_menu_link() -> Result<PathBuf> {
    Ok(known_folder(&FOLDERID_Programs)?.join(format!("{APP}.lnk")))
}

fn shortcut(dir: &Path) -> Result<()> {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)?;
        link.SetPath(&HSTRING::from(dir.join(EXE).as_os_str()))?;
        link.SetWorkingDirectory(&HSTRING::from(dir.as_os_str()))?;
        link.SetDescription(&HSTRING::from(APP))?;
        let file: IPersistFile = link.cast()?;
        file.Save(&HSTRING::from(start_menu_link()?.as_os_str()), true)?;
    }
    Ok(())
}

fn uninstall(opts: &Options) -> Result<()> {
    let dir = known_folder(&FOLDERID_UserProgramFiles)?.join(APP);
    wait_for_app(opts)?;
    let _ = std::fs::remove_file(start_menu_link()?);
    unsafe {
        let _ = RegDeleteTreeW(HKEY_CURRENT_USER, &HSTRING::from(UNINSTALL_KEY));
    }
    // Everything but this program, which can't delete itself while it runs:
    // the folder goes a moment after it has quit.
    let me = std::env::current_exe().ok();
    for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
        let path = entry.path();
        if Some(&path) == me.as_ref() {
            continue;
        }
        let _ = if path.is_dir() { std::fs::remove_dir_all(&path) } else { std::fs::remove_file(&path) };
    }
    Command::new("cmd.exe")
        .raw_arg(format!("/d /c ping -n 3 127.0.0.1 >nul & rmdir /s /q \"{}\"", dir.display()))
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .context("removing Glide Connect's folder")?;
    Ok(())
}
