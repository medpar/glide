//! Install / uninstall: copies the executable to Program Files, registers
//! the service, the tray autostart, a Start menu entry and the firewall rule.

use super::service::SERVICE_NAME;
use anyhow::{Context, Result};
use std::ffi::OsString;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};
use windows::Win32::Foundation::*;
use windows::Win32::System::Registry::*;
use windows::Win32::System::Threading::{GetExitCodeProcess, INFINITE, WaitForSingleObject};
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
use windows::core::{HSTRING, PCWSTR, w};
use windows_service::service::*;
use windows_service::service_manager::{ServiceManager, ServiceManagerAccess};

const UNINSTALL_KEY: &str = r"SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\Glide";
const RUN_KEY: &str = r"SOFTWARE\Microsoft\Windows\CurrentVersion\Run";
const POLICY_KEY: &str = r"SOFTWARE\Microsoft\Windows\CurrentVersion\Policies\System";

pub fn install_dir() -> PathBuf {
    PathBuf::from(std::env::var("ProgramFiles").unwrap_or_else(|_| r"C:\Program Files".into())).join("Glide")
}

pub fn installed_exe() -> PathBuf {
    install_dir().join("glide.exe")
}

pub fn is_elevated() -> bool {
    unsafe { IsUserAnAdmin().as_bool() }
}

pub fn is_installed() -> bool {
    let Ok(m) = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT) else { return false };
    m.open_service(SERVICE_NAME, ServiceAccess::QUERY_STATUS).is_ok()
}

pub fn installed_version() -> Option<String> {
    let out = Command::new(installed_exe()).arg("--version").output().ok()?;
    Some(String::from_utf8_lossy(&out.stdout).trim().to_string()).filter(|s| !s.is_empty())
}

/// Sharing was turned on in the Glide app, which is then the one entry in
/// Start and in Installed apps: the service's own entry is hidden.
pub fn with_app() -> bool {
    reg_get_dword(HKEY_LOCAL_MACHINE, UNINSTALL_KEY, "SystemComponent") == Some(1)
}

/// Run this executable elevated with `args` and wait for it. Returns its exit code.
pub fn run_elevated(args: &str) -> Result<u32> {
    let exe = HSTRING::from(std::env::current_exe()?.as_os_str());
    let params = HSTRING::from(args);
    let mut info = SHELLEXECUTEINFOW {
        cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS,
        lpVerb: w!("runas"),
        lpFile: PCWSTR(exe.as_ptr()),
        lpParameters: PCWSTR(params.as_ptr()),
        nShow: SW_SHOWNORMAL.0,
        ..Default::default()
    };
    unsafe {
        ShellExecuteExW(&mut info).context("elevation was cancelled")?;
        WaitForSingleObject(info.hProcess, INFINITE);
        let mut code = 1u32;
        let _ = GetExitCodeProcess(info.hProcess, &mut code);
        let _ = CloseHandle(info.hProcess);
        Ok(code)
    }
}

fn reg_set(root: HKEY, key: &str, name: &str, value: &str) -> Result<()> {
    let data: Vec<u16> = value.encode_utf16().chain(Some(0)).collect();
    unsafe {
        RegSetKeyValueW(
            root,
            &HSTRING::from(key),
            &HSTRING::from(name),
            REG_SZ.0,
            Some(data.as_ptr() as *const _),
            (data.len() * 2) as u32,
        )
        .ok()?;
    }
    Ok(())
}

fn reg_set_dword(root: HKEY, key: &str, name: &str, value: u32) -> Result<()> {
    unsafe {
        RegSetKeyValueW(root, &HSTRING::from(key), &HSTRING::from(name), REG_DWORD.0, Some(&value as *const u32 as *const _), 4).ok()?;
    }
    Ok(())
}

fn reg_get_dword(root: HKEY, key: &str, name: &str) -> Option<u32> {
    let mut v = 0u32;
    let mut size = 4u32;
    unsafe {
        RegGetValueW(root, &HSTRING::from(key), &HSTRING::from(name), RRF_RT_REG_DWORD, None, Some(&mut v as *mut u32 as *mut _), Some(&mut size))
            .ok()
            .ok()?;
    }
    Some(v)
}

fn reg_delete_value(root: HKEY, key: &str, name: &str) {
    unsafe {
        let _ = RegDeleteKeyValueW(root, &HSTRING::from(key), &HSTRING::from(name));
    }
}

fn hidden(cmd: &mut Command) -> &mut Command {
    cmd.creation_flags(0x0800_0000) // CREATE_NO_WINDOW
}

fn stop_service(m: &ServiceManager) {
    if let Ok(s) = m.open_service(SERVICE_NAME, ServiceAccess::STOP | ServiceAccess::QUERY_STATUS) {
        let _ = s.stop();
        let deadline = Instant::now() + Duration::from_secs(15);
        while Instant::now() < deadline {
            match s.query_status() {
                Ok(st) if st.current_state == ServiceState::Stopped => break,
                Err(_) => break,
                _ => std::thread::sleep(Duration::from_millis(200)),
            }
        }
    }
}

fn copy_with_retry(src: &Path, dst: &Path) -> Result<()> {
    let mut last = None;
    for _ in 0..30 {
        match std::fs::copy(src, dst) {
            Ok(_) => return Ok(()),
            Err(e) => {
                last = Some(e);
                std::thread::sleep(Duration::from_millis(200));
            }
        }
    }
    Err(last.unwrap()).context("copying glide.exe")
}

/// Elevated installation (also used to upgrade in place). `with_app`: from
/// the Glide app, which stands in for this program in Start and Installed apps.
pub fn install(with_app: bool) -> Result<()> {
    let src = std::env::current_exe()?;
    let dir = install_dir();
    let exe = installed_exe();
    std::fs::create_dir_all(&dir)?;
    let manager = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT | ServiceManagerAccess::CREATE_SERVICE)?;
    stop_service(&manager);
    // Trays from an older version hold the file open; move it aside first.
    let same = src.canonicalize().ok() == exe.canonicalize().ok();
    if !same {
        let _ = hidden(Command::new("taskkill").args(["/F", "/IM", "glide.exe", "/FI", &format!("PID ne {}", std::process::id())])).status();
        if exe.exists() {
            let old = dir.join("glide.old.exe");
            let _ = std::fs::remove_file(&old);
            let _ = std::fs::rename(&exe, &old);
        }
        copy_with_retry(&src, &exe)?;
    }

    let data = super::data_dir();
    std::fs::create_dir_all(data.join("logs"))?;
    let _ = hidden(Command::new("icacls").arg(&data).args([
        "/inheritance:r",
        "/grant:r",
        "*S-1-5-18:(OI)(CI)F",
        "*S-1-5-32-544:(OI)(CI)F",
        "/Q",
    ]))
    .status();

    let info = ServiceInfo {
        name: OsString::from(SERVICE_NAME),
        display_name: OsString::from("Glide"),
        service_type: ServiceType::OWN_PROCESS,
        start_type: ServiceStartType::AutoStart,
        error_control: ServiceErrorControl::Normal,
        executable_path: exe.clone(),
        launch_arguments: vec![OsString::from("--service")],
        dependencies: vec![],
        account_name: None,
        account_password: None,
    };
    let access = ServiceAccess::CHANGE_CONFIG | ServiceAccess::START | ServiceAccess::QUERY_STATUS;
    let service = match manager.open_service(SERVICE_NAME, access) {
        Ok(s) => {
            s.change_config(&info)?;
            s
        }
        Err(_) => manager.create_service(&info, access)?,
    };
    let _ = service.set_description("Lets your Mac connect to this PC with Glide.");
    let restart = ServiceAction { action_type: ServiceActionType::Restart, delay: Duration::from_secs(2) };
    let _ = service.update_failure_actions(ServiceFailureActions {
        reset_period: ServiceFailureResetPeriod::After(Duration::from_secs(3600)),
        reboot_msg: None,
        command: None,
        actions: Some(vec![restart.clone(), restart.clone(), restart]),
    });
    let _ = service.set_failure_actions_on_non_crash_failures(true);

    let exe_s = exe.display().to_string();
    reg_set(HKEY_LOCAL_MACHINE, RUN_KEY, "Glide", &format!("\"{exe_s}\" --tray"))?;
    reg_set(HKEY_LOCAL_MACHINE, UNINSTALL_KEY, "DisplayName", "Glide")?;
    reg_set(HKEY_LOCAL_MACHINE, UNINSTALL_KEY, "DisplayVersion", glide_core::VERSION)?;
    reg_set(HKEY_LOCAL_MACHINE, UNINSTALL_KEY, "Publisher", "Glide")?;
    reg_set(HKEY_LOCAL_MACHINE, UNINSTALL_KEY, "DisplayIcon", &exe_s)?;
    reg_set(HKEY_LOCAL_MACHINE, UNINSTALL_KEY, "UninstallString", &format!("\"{exe_s}\" --uninstall"))?;
    reg_set(HKEY_LOCAL_MACHINE, UNINSTALL_KEY, "InstallLocation", &dir.display().to_string())?;
    let _ = reg_set_dword(HKEY_LOCAL_MACHINE, UNINSTALL_KEY, "NoModify", 1);
    let _ = reg_set_dword(HKEY_LOCAL_MACHINE, UNINSTALL_KEY, "NoRepair", 1);
    if with_app {
        let _ = reg_set_dword(HKEY_LOCAL_MACHINE, UNINSTALL_KEY, "SystemComponent", 1);
    } else {
        reg_delete_value(HKEY_LOCAL_MACHINE, UNINSTALL_KEY, "SystemComponent");
    }
    // Allow a service to send Ctrl+Alt+Del (keeps a stricter policy if one is set).
    if reg_get_dword(HKEY_LOCAL_MACHINE, POLICY_KEY, "SoftwareSASGeneration").unwrap_or(0) == 0 {
        let _ = reg_set_dword(HKEY_LOCAL_MACHINE, POLICY_KEY, "SoftwareSASGeneration", 1);
    }

    let _ = hidden(Command::new("netsh").args(["advfirewall", "firewall", "delete", "rule", "name=Glide"])).status();
    let _ = hidden(Command::new("netsh").args([
        "advfirewall",
        "firewall",
        "add",
        "rule",
        "name=Glide",
        "dir=in",
        "action=allow",
        &format!("program={exe_s}"),
        "enable=yes",
        "profile=any",
    ]))
    .status();
    if with_app {
        let _ = std::fs::remove_file(start_menu_link());
    } else {
        let _ = shortcut(&exe);
    }

    service.start::<&str>(&[]).or_else(|e| {
        // Already running is fine.
        if service.query_status().map(|s| s.current_state == ServiceState::Running).unwrap_or(false) { Ok(()) } else { Err(e) }
    })?;
    Ok(())
}

fn start_menu_link() -> PathBuf {
    PathBuf::from(std::env::var("ProgramData").unwrap_or_else(|_| r"C:\ProgramData".into()))
        .join(r"Microsoft\Windows\Start Menu\Programs\Glide.lnk")
}

fn shortcut(exe: &Path) -> Result<()> {
    use windows::Win32::System::Com::*;
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)?;
        link.SetPath(&HSTRING::from(exe.as_os_str()))?;
        link.SetDescription(w!("Glide"))?;
        let file: IPersistFile = windows::core::Interface::cast(&link)?;
        file.Save(&HSTRING::from(start_menu_link().as_os_str()), true)?;
    }
    Ok(())
}

/// `keep_data`: the configuration (ID, password, paired devices) stays, as
/// when sharing is turned off in the app.
pub fn uninstall(keep_data: bool) -> Result<()> {
    if let Ok(m) = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT) {
        stop_service(&m);
        if let Ok(s) = m.open_service(SERVICE_NAME, ServiceAccess::DELETE) {
            let _ = s.delete();
        }
    }
    reg_delete_value(HKEY_LOCAL_MACHINE, RUN_KEY, "Glide");
    super::vdisplay::uninstall();
    super::vaudio::uninstall();
    super::power::restore_lid();
    // Glide Camera: a separate process, as when it was set up.
    if let Ok(exe) = std::env::current_exe() {
        let _ = hidden(Command::new(exe).args(["--camera", "remove"])).status();
    }
    unsafe {
        let _ = RegDeleteTreeW(HKEY_LOCAL_MACHINE, w!("SOFTWARE\\Glide"));
        let _ = RegDeleteTreeW(HKEY_LOCAL_MACHINE, &HSTRING::from(UNINSTALL_KEY));
    }
    let _ = std::fs::remove_file(start_menu_link());
    let _ = hidden(Command::new("netsh").args(["advfirewall", "firewall", "delete", "rule", "name=Glide"])).status();
    let _ = hidden(Command::new("taskkill").args(["/F", "/IM", "glide.exe", "/FI", &format!("PID ne {}", std::process::id())])).status();
    if !keep_data {
        let _ = std::fs::remove_dir_all(super::data_dir());
    }
    // Remove the program folder once this process has exited.
    let dir = install_dir();
    let _ = hidden(Command::new("cmd").raw_arg(format!("/C ping 127.0.0.1 -n 3 > nul & rmdir /S /Q \"{}\"", dir.display())))
        .spawn();
    Ok(())
}
