//! Installs Glide, the Windows app, for the person running the setup, with
//! no admin rights: the app in %LOCALAPPDATA%\Programs\Glide Connect (its
//! folder from when it was called Glide Connect), a Start menu shortcut and
//! an entry in Settings > Apps, all their own. The app carries glide.exe,
//! which shares the PC: Settings > Sharing installs it as a service, with
//! the administrator's consent. The only process this waits for is the app,
//! through the mutex it holds.
//!
//! GlideSetup.exe                      installs, then opens the app; updates
//!                                     sharing too if it's older (one prompt)
//!   /silent [/relaunch] [/wait PID]   an update: no windows; waits for the
//!                                     app (PID) to quit, opens it again
//!   --install                         shares the PC, without the app: the
//!                                     service only, as glide.exe --install
//! Uninstall.exe /uninstall [/silent]  removes it all but the person's data
//!                                     (%LOCALAPPDATA%\Glide Connect), and
//!                                     sharing if the app turned it on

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
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{GUID, HSTRING, Interface, PCWSTR, w};

/// What people see: the window, Start, Installed apps.
const NAME: &str = "Glide";
/// The app's folders and files, named when it was Glide Connect.
const APP: &str = "Glide Connect";
const EXE: &str = "GlideConnect.exe";
/// glide.exe, which shares the PC, inside the app's folder.
const HOST_EXE: &str = "glide.exe";
/// The shared PC's service and its entry in Installed apps (glide.exe's install.rs).
const HOST_SERVICE_KEY: &str = r"SYSTEM\CurrentControlSet\Services\Glide";
const HOST_UNINSTALL_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Uninstall\Glide";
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
    /// Only the service that shares the PC.
    host_only: bool,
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
            "--install" | "/install" => opts.host_only = true,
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
    let r = if opts.uninstall {
        uninstall(&opts)
    } else if opts.host_only {
        install_host_only()
    } else {
        install(&opts)
    };
    let what = if opts.uninstall { "uninstall" } else if opts.host_only { "install sharing" } else { "install" };
    match r {
        Ok(()) => {
            log(&format!("{what} {VERSION}: done"));
            0
        }
        Err(e) if e.is::<Cancelled>() => 1,
        // glide.exe has shown what went wrong.
        Err(e) if e.is::<Failed>() => {
            log(&format!("{what} {VERSION}: {e:#}"));
            e.downcast_ref::<Failed>().map_or(1, |f| f.0 as i32)
        }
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
    unsafe { MessageBoxW(None, &HSTRING::from(text), &HSTRING::from(NAME), style) }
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

/// Waits for the app to quit: the process that started an update,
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
            if message("Quit Glide, then try again.", MB_RETRYCANCEL | MB_ICONINFORMATION) != IDRETRY {
                bail!(Cancelled);
            }
        } else if Instant::now() > deadline {
            bail!("Glide is still open");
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
    let size = payload::extract(&zip, &new).context("unpacking Glide")?;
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
    if !opts.silent {
        update_sharing(&dir);
    }
    if !opts.silent || opts.relaunch {
        Command::new(dir.join(EXE)).current_dir(&dir).spawn().context("opening Glide")?;
    }
    Ok(())
}

/// `GlideSetup.exe --install`: the service that shares the PC, as
/// `glide.exe --install` installs it, from a copy of the glide.exe inside.
fn install_host_only() -> Result<()> {
    let exe = std::env::current_exe()?;
    let bytes = std::fs::read(&exe).context("reading the setup")?;
    let (_, zip) = payload::split(&bytes).context("This setup is incomplete. Download it again.")?;
    let zip = payload::unpack(zip).context("This setup is damaged. Download it again.")?;
    let dir = std::env::temp_dir().join(format!("GlideSetup-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    payload::extract_matching(&zip, &dir, &|name| name == HOST_EXE).context("unpacking glide.exe")?;
    let host = dir.join(HOST_EXE);
    let r = if host.is_file() { run_host(&host, "--install") } else { Err(anyhow::anyhow!("This setup has no glide.exe.")) };
    let _ = std::fs::remove_dir_all(&dir);
    match r? {
        0 => Ok(()),
        code => bail!(Failed(code)),
    }
}

/// glide.exe said what went wrong itself.
#[derive(Debug)]
struct Failed(u32);

impl std::fmt::Display for Failed {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "glide.exe exited with {}", self.0)
    }
}

impl std::error::Error for Failed {}

/// Runs glide.exe with administrator rights (asking for them if needed)
/// and waits for it: its exit code.
fn run_host(exe: &Path, args: &str) -> Result<u32> {
    let file = HSTRING::from(exe.as_os_str());
    let params = HSTRING::from(args);
    let mut info = SHELLEXECUTEINFOW {
        cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS,
        lpVerb: if unsafe { IsUserAnAdmin().as_bool() } { PCWSTR::null() } else { w!("runas") },
        lpFile: PCWSTR(file.as_ptr()),
        lpParameters: PCWSTR(params.as_ptr()),
        nShow: SW_SHOWNORMAL.0,
        ..Default::default()
    };
    unsafe {
        ShellExecuteExW(&mut info).map_err(|_| Cancelled)?;
        WaitForSingleObject(info.hProcess, INFINITE);
        let mut code = 1u32;
        let _ = GetExitCodeProcess(info.hProcess, &mut code);
        let _ = CloseHandle(info.hProcess);
        Ok(code)
    }
}

fn host_installed() -> bool {
    let mut key = HKEY::default();
    let ok = unsafe { RegOpenKeyExW(HKEY_LOCAL_MACHINE, &HSTRING::from(HOST_SERVICE_KEY), None, KEY_READ, &mut key) }.is_ok();
    if ok {
        unsafe {
            let _ = RegCloseKey(key);
        }
    }
    ok
}

/// Sharing was turned on in the app, not with a glide.exe of its own.
fn host_with_app() -> bool {
    let mut v = 0u32;
    let mut size = 4u32;
    unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            &HSTRING::from(HOST_UNINSTALL_KEY),
            w!("SystemComponent"),
            RRF_RT_REG_DWORD,
            None,
            Some(&mut v as *mut u32 as *mut _),
            Some(&mut size),
        )
        .is_ok()
            && v == 1
    }
}

fn installed_host_exe() -> PathBuf {
    PathBuf::from(std::env::var("ProgramFiles").unwrap_or_else(|_| r"C:\Program Files".into())).join("Glide").join(HOST_EXE)
}

/// The version glide.exe prints, as glide.exe reads its own.
fn host_version(exe: &Path) -> Option<String> {
    let out = Command::new(exe).arg("--version").creation_flags(CREATE_NO_WINDOW).output().ok()?;
    Some(String::from_utf8_lossy(&out.stdout).trim().to_string()).filter(|v| !v.is_empty())
}

/// 1.4.0 < 1.10.0.
fn older(a: &str, b: &str) -> bool {
    let parts = |v: &str| v.split('.').map(|p| p.parse::<u32>().unwrap_or(0)).collect::<Vec<_>>();
    parts(a) < parts(b)
}

/// An installed sharing service older than the glide.exe in this setup
/// gets this one, with one prompt for administrator rights: a download
/// from GitHub has no relay to update it from. Declining leaves it as it is.
fn update_sharing(dir: &Path) {
    let host = dir.join(HOST_EXE);
    if !host.is_file() || !host_installed() {
        return;
    }
    let Some(installed) = host_version(&installed_host_exe()) else { return };
    if !older(&installed, VERSION) {
        return;
    }
    let args = if host_with_app() { "--install --with-app" } else { "--install" };
    match run_host(&host, args) {
        Ok(0) => log(&format!("sharing {installed} -> {VERSION}")),
        Ok(code) => log(&format!("sharing {installed} -> {VERSION}: glide.exe exited with {code}")),
        Err(e) => log(&format!("sharing {installed} -> {VERSION}: {e:#}")),
    }
}

/// Swaps the new version in. The old one is moved aside, not deleted, so a
/// failure leaves it working.
fn replace(dir: &Path, new: &Path, old: &Path) -> Result<()> {
    if dir.exists() {
        retry(|| std::fs::rename(dir, old)).context("Glide's folder is in use. Close what has it open and try again")?;
    }
    if let Err(e) = retry(|| std::fs::rename(new, dir)) {
        let _ = std::fs::rename(old, dir);
        return Err(e).context("installing Glide");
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
    reg_set("DisplayName", NAME)?;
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
    Ok(known_folder(&FOLDERID_Programs)?.join(format!("{NAME}.lnk")))
}

/// The shortcut from when the app was called Glide Connect.
fn old_start_menu_link() -> Result<PathBuf> {
    Ok(known_folder(&FOLDERID_Programs)?.join(format!("{APP}.lnk")))
}

fn shortcut(dir: &Path) -> Result<()> {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)?;
        link.SetPath(&HSTRING::from(dir.join(EXE).as_os_str()))?;
        link.SetWorkingDirectory(&HSTRING::from(dir.as_os_str()))?;
        link.SetDescription(&HSTRING::from(NAME))?;
        let file: IPersistFile = link.cast()?;
        file.Save(&HSTRING::from(start_menu_link()?.as_os_str()), true)?;
    }
    let _ = std::fs::remove_file(old_start_menu_link()?);
    Ok(())
}

fn uninstall(opts: &Options) -> Result<()> {
    let dir = known_folder(&FOLDERID_UserProgramFiles)?.join(APP);
    wait_for_app(opts)?;
    // Sharing the app turned on goes with it, as on the Mac; one set up
    // with glide.exe on its own stays (it has its own entry in Apps).
    if host_installed() && host_with_app() {
        let host = installed_host_exe();
        match run_host(&host, "--uninstall --quiet") {
            Ok(0) => log("sharing removed"),
            Ok(code) => log(&format!("removing sharing: glide.exe exited with {code}")),
            Err(e) => log(&format!("removing sharing: {e:#}")),
        }
    }
    let _ = std::fs::remove_file(start_menu_link()?);
    let _ = std::fs::remove_file(old_start_menu_link()?);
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
        .context("removing Glide's folder")?;
    Ok(())
}
