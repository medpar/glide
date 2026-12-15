//! Programs started for SSH channels: a shell or a command, on a terminal
//! (ConPTY on Windows, a pty elsewhere) or on plain pipes.
//!
//! On Windows everything runs in Windows PowerShell, which is always there.
//! Commands go in as `-EncodedCommand`, so no quoting of the client's text
//! can go wrong, and their output is UTF-8.

use anyhow::{Context, Result};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[derive(Clone, Debug)]
pub struct Term {
    pub name: String,
    pub cols: u16,
    pub rows: u16,
}

pub struct Spec {
    /// What to run; `None` is an interactive shell.
    pub command: Option<String>,
    pub term: Option<Term>,
    /// Variables the client sent (`SendEnv`).
    pub env: Vec<(String, String)>,
}

pub struct Proc {
    /// Bytes for the program: its terminal, or its stdin.
    pub input: Box<dyn Write + Send>,
    /// Its terminal, or its stdout. Ends after the program has exited.
    pub output: Box<dyn Read + Send>,
    /// Its stderr, when it runs on pipes.
    pub errors: Option<Box<dyn Read + Send>>,
    /// Blocks until the program exits; returns its exit code.
    pub wait: Box<dyn FnOnce() -> u32 + Send>,
    pub control: Arc<dyn Control>,
}

pub trait Control: Send + Sync {
    fn resize(&self, cols: u16, rows: u16);
    fn kill(&self);
}

/// The signed-in user's home folder: where shells start and SFTP paths are relative to.
pub fn home_dir() -> PathBuf {
    let var = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    std::env::var_os(var).map(PathBuf::from).filter(|p| p.is_dir()).unwrap_or_else(|| PathBuf::from(if cfg!(windows) { r"C:\" } else { "/" }))
}

/// Variables that tell programs they run in an SSH session: `claude` and
/// others then print sign-in links instead of opening a browser on the PC.
fn ssh_env(term: Option<&Term>) -> Vec<(String, String)> {
    let mut v = vec![
        ("SSH_CLIENT".to_string(), "127.0.0.1 0 22".to_string()),
        ("SSH_CONNECTION".to_string(), "127.0.0.1 0 127.0.0.1 22".to_string()),
    ];
    if let Some(t) = term {
        v.push(("TERM".into(), t.name.clone()));
        v.push(("SSH_TTY".into(), if cfg!(windows) { "windows-pty".into() } else { "/dev/tty".into() }));
    }
    v
}

/// A child on pipes, as std runs it. `wait` polls so `kill` can run meanwhile.
fn piped(mut cmd: std::process::Command) -> Result<Proc> {
    use std::process::Stdio;
    cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = cmd.spawn().context("starting the program")?;
    let input = Box::new(child.stdin.take().context("no stdin")?);
    let output = Box::new(child.stdout.take().context("no stdout")?);
    let errors: Box<dyn Read + Send> = Box::new(child.stderr.take().context("no stderr")?);
    let child = Arc::new(Mutex::new(Some(child)));
    let waiter = child.clone();
    let wait = Box::new(move || loop {
        {
            let mut g = waiter.lock().unwrap();
            let Some(c) = g.as_mut() else { return 1 };
            match c.try_wait() {
                Ok(Some(status)) => {
                    *g = None;
                    return exit_code(status);
                }
                Ok(None) => {}
                Err(_) => {
                    *g = None;
                    return 1;
                }
            }
        }
        std::thread::sleep(Duration::from_millis(25));
    });
    struct PipeControl(Arc<Mutex<Option<std::process::Child>>>);
    impl Control for PipeControl {
        fn resize(&self, _: u16, _: u16) {}
        fn kill(&self) {
            if let Some(c) = self.0.lock().unwrap().as_mut() {
                let _ = c.kill();
            }
        }
    }
    Ok(Proc { input, output, errors: Some(errors), wait, control: Arc::new(PipeControl(child)) })
}

fn exit_code(status: std::process::ExitStatus) -> u32 {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(sig) = status.signal() {
            return 128 + sig as u32;
        }
    }
    status.code().map(|c| c as u32).unwrap_or(1)
}

// ---------------------------------------------------------------- Unix ----

#[cfg(unix)]
pub fn spawn(spec: Spec, home: &Path) -> Result<Proc> {
    use std::os::unix::process::CommandExt;
    let shell = std::env::var("SHELL").ok().filter(|s| !s.is_empty()).unwrap_or_else(|| "/bin/sh".into());
    let mut cmd = std::process::Command::new(&shell);
    match &spec.command {
        Some(c) => {
            cmd.arg("-c").arg(c);
        }
        None => {
            cmd.arg("-l");
        }
    }
    cmd.current_dir(home);
    for (k, v) in ssh_env(spec.term.as_ref()).into_iter().chain(spec.env) {
        cmd.env(k, v);
    }
    let Some(term) = spec.term else { return piped(cmd) };

    let (master, slave) = openpty(term.cols, term.rows)?;
    cmd.stdin(slave.try_clone()?).stdout(slave.try_clone()?).stderr(slave);
    unsafe {
        cmd.pre_exec(|| {
            libc::setsid();
            libc::ioctl(0, libc::TIOCSCTTY as _, 0);
            Ok(())
        });
    }
    let child = cmd.spawn().context("starting the shell")?;
    // The parent's copies of the terminal's child side must go, or reading
    // the terminal never ends.
    drop(cmd);
    let pid = child.id() as i32;
    let master = Arc::new(master);
    let child = Arc::new(Mutex::new(Some(child)));
    let waiter = child.clone();
    let wait = Box::new(move || loop {
        {
            let mut g = waiter.lock().unwrap();
            let Some(c) = g.as_mut() else { return 1 };
            match c.try_wait() {
                Ok(Some(status)) => {
                    *g = None;
                    return exit_code(status);
                }
                Ok(None) => {}
                Err(_) => {
                    *g = None;
                    return 1;
                }
            }
        }
        std::thread::sleep(Duration::from_millis(25));
    });
    struct PtyControl {
        master: Arc<std::fs::File>,
        pid: i32,
        child: Arc<Mutex<Option<std::process::Child>>>,
    }
    impl Control for PtyControl {
        fn resize(&self, cols: u16, rows: u16) {
            use std::os::fd::AsRawFd;
            let ws = libc::winsize { ws_row: rows, ws_col: cols, ws_xpixel: 0, ws_ypixel: 0 };
            unsafe {
                libc::ioctl(self.master.as_raw_fd(), libc::TIOCSWINSZ as _, &ws);
            }
        }
        fn kill(&self) {
            if self.child.lock().unwrap().is_some() {
                unsafe {
                    libc::kill(-self.pid, libc::SIGHUP);
                }
            }
        }
    }
    Ok(Proc {
        input: Box::new(SharedFile(master.clone())),
        output: Box::new(SharedFile(master.clone())),
        errors: None,
        wait,
        control: Arc::new(PtyControl { master, pid, child }),
    })
}

#[cfg(unix)]
struct SharedFile(Arc<std::fs::File>);

#[cfg(unix)]
impl Read for SharedFile {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        (&*self.0).read(buf)
    }
}

#[cfg(unix)]
impl Write for SharedFile {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        (&*self.0).write(buf)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[cfg(unix)]
fn openpty(cols: u16, rows: u16) -> Result<(std::fs::File, std::fs::File)> {
    use std::os::fd::FromRawFd;
    let (mut master, mut slave) = (0, 0);
    let mut ws = libc::winsize { ws_row: rows.max(1), ws_col: cols.max(1), ws_xpixel: 0, ws_ypixel: 0 };
    let r = unsafe { libc::openpty(&mut master, &mut slave, std::ptr::null_mut(), std::ptr::null_mut(), &mut ws) };
    if r != 0 {
        return Err(std::io::Error::last_os_error()).context("opening a terminal");
    }
    unsafe {
        libc::fcntl(master, libc::F_SETFD, libc::FD_CLOEXEC);
        libc::fcntl(slave, libc::F_SETFD, libc::FD_CLOEXEC);
        Ok((std::fs::File::from_raw_fd(master), std::fs::File::from_raw_fd(slave)))
    }
}

/// This process's stdin and stdout as plain files (no std buffering).
#[cfg(unix)]
pub fn std_files() -> Result<(std::fs::File, std::fs::File)> {
    use std::os::fd::FromRawFd;
    unsafe { Ok((std::fs::File::from_raw_fd(libc::dup(0)), std::fs::File::from_raw_fd(libc::dup(1)))) }
}

/// Programs started from here must not inherit the SSH stream.
#[cfg(unix)]
pub fn detach_std_handles() {
    // std opens everything else close-on-exec, and children get their own 0-2.
}

// ------------------------------------------------------------- Windows ----

#[cfg(windows)]
fn powershell() -> String {
    let root = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
    format!(r"{root}\System32\WindowsPowerShell\v1.0\powershell.exe")
}

/// Output as UTF-8, like every other SSH server's.
#[cfg(windows)]
const PS_SETUP: &str = "$OutputEncoding = [Text.UTF8Encoding]::new($false)\n\
    try { [Console]::OutputEncoding = $OutputEncoding } catch {}\n\
    try { [Console]::InputEncoding = $OutputEncoding } catch {}\n\
    $global:LASTEXITCODE = 0\n";

#[cfg(windows)]
fn encoded(script: &str) -> String {
    use base64::Engine;
    let utf16: Vec<u8> = script.encode_utf16().flat_map(|u| u.to_le_bytes()).collect();
    base64::engine::general_purpose::STANDARD.encode(utf16)
}

/// Without a terminal, PowerShell writes progress bars to stderr as CLIXML.
#[cfg(windows)]
const QUIET: &str = "$ProgressPreference = 'SilentlyContinue'\n";

/// A command, run the way OpenSSH runs it with PowerShell as the shell, except
/// that a failing native program's own exit code comes back (not just 1).
#[cfg(windows)]
fn command_script(command: &str, quiet: bool) -> String {
    let quiet = if quiet { QUIET } else { "" };
    format!("{PS_SETUP}{quiet}{command}\nif (-not $?) {{ if ($LASTEXITCODE) {{ exit $LASTEXITCODE }}; exit 1 }}\n")
}

#[cfg(windows)]
pub fn spawn(spec: Spec, home: &Path) -> Result<Proc> {
    let ps = powershell();
    let mut env: Vec<(String, String)> = ssh_env(spec.term.as_ref());
    env.extend(spec.env);
    match spec.term {
        None => {
            use std::os::windows::process::CommandExt;
            let mut cmd = std::process::Command::new(&ps);
            match &spec.command {
                // -InputFormat None: stdin goes to the programs the command runs,
                // as with cmd.exe. Otherwise PowerShell reads all of it itself,
                // and waits for its end before exiting.
                Some(c) => cmd.args([
                    "-NoLogo",
                    "-NoProfile",
                    "-InputFormat",
                    "None",
                    "-EncodedCommand",
                    &encoded(&command_script(c, true)),
                ]),
                None => cmd.args(["-NoLogo", "-NoProfile", "-Command", "-"]),
            };
            cmd.current_dir(home).creation_flags(0x0800_0000); // CREATE_NO_WINDOW
            for (k, v) in env {
                cmd.env(k, v);
            }
            let mut p = piped(cmd)?;
            if spec.command.is_none() {
                // The commands come on stdin: the same setup goes first.
                p.input.write_all(format!("{PS_SETUP}{QUIET}").as_bytes())?;
            }
            Ok(p)
        }
        Some(term) => {
            let args = match &spec.command {
                Some(c) => format!("-NoLogo -NoProfile -EncodedCommand {}", encoded(&command_script(c, false))),
                None => format!("-NoLogo -NoExit -EncodedCommand {}", encoded(PS_SETUP)),
            };
            conpty::spawn(&format!("\"{ps}\" {args}"), home, &env, &term)
        }
    }
}

#[cfg(windows)]
pub fn std_files() -> Result<(std::fs::File, std::fs::File)> {
    use std::os::windows::io::FromRawHandle;
    use windows::Win32::System::Console::{GetStdHandle, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE};
    unsafe {
        let i = GetStdHandle(STD_INPUT_HANDLE).context("no stdin")?;
        let o = GetStdHandle(STD_OUTPUT_HANDLE).context("no stdout")?;
        Ok((std::fs::File::from_raw_handle(i.0), std::fs::File::from_raw_handle(o.0)))
    }
}

/// Programs started from here must not inherit the SSH stream: one that
/// outlives the session would keep the service from seeing it end.
#[cfg(windows)]
pub fn detach_std_handles() {
    use windows::Win32::Foundation::{HANDLE_FLAG_INHERIT, HANDLE_FLAGS, SetHandleInformation};
    use windows::Win32::System::Console::{GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE};
    for which in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
        unsafe {
            if let Ok(h) = GetStdHandle(which) {
                let _ = SetHandleInformation(h, HANDLE_FLAG_INHERIT.0, HANDLE_FLAGS(0));
            }
        }
    }
}

#[cfg(windows)]
mod conpty {
    use super::{Control, Proc, Term};
    use anyhow::{Context, Result};
    use std::io::{Read, Write};
    use std::os::windows::io::FromRawHandle;
    use std::path::Path;
    use std::sync::{Arc, Mutex};
    use windows::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE, WAIT_OBJECT_0};
    use windows::Win32::System::Console::{COORD, ClosePseudoConsole, CreatePseudoConsole, HPCON, ResizePseudoConsole};
    use windows::Win32::System::Pipes::CreatePipe;
    use windows::Win32::System::Threading::*;
    use windows::core::{HSTRING, PWSTR};

    struct Shared {
        process: isize,
        hpc: Mutex<Option<isize>>,
    }

    impl Drop for Shared {
        fn drop(&mut self) {
            unsafe {
                if let Some(h) = self.hpc.lock().unwrap().take() {
                    ClosePseudoConsole(HPCON(h));
                }
                let _ = CloseHandle(HANDLE(self.process as _));
            }
        }
    }

    impl Control for Shared {
        fn resize(&self, cols: u16, rows: u16) {
            if let Some(h) = *self.hpc.lock().unwrap() {
                unsafe {
                    let _ = ResizePseudoConsole(HPCON(h), COORD { X: cols.max(1) as i16, Y: rows.max(1) as i16 });
                }
            }
        }
        fn kill(&self) {
            unsafe {
                let _ = TerminateProcess(HANDLE(self.process as _), 1);
            }
        }
    }

    fn env_block(env: &[(String, String)]) -> Vec<u16> {
        let mut vars: std::collections::BTreeMap<String, (String, String)> = std::env::vars_os()
            .map(|(k, v)| (k.to_string_lossy().into_owned(), v.to_string_lossy().into_owned()))
            .map(|(k, v)| (k.to_uppercase(), (k, v)))
            .collect();
        for (k, v) in env {
            vars.insert(k.to_uppercase(), (k.clone(), v.clone()));
        }
        let mut block: Vec<u16> = Vec::new();
        for (_, (k, v)) in vars {
            if k.is_empty() || k.contains('=') && !k.starts_with('=') {
                continue;
            }
            block.extend(format!("{k}={v}").encode_utf16());
            block.push(0);
        }
        block.push(0);
        block
    }

    pub fn spawn(cmdline: &str, cwd: &Path, env: &[(String, String)], term: &Term) -> Result<Proc> {
        unsafe {
            let (mut in_read, mut in_write) = (HANDLE::default(), HANDLE::default());
            CreatePipe(&mut in_read, &mut in_write, None, 0).context("creating a pipe")?;
            let (mut out_read, mut out_write) = (HANDLE::default(), HANDLE::default());
            if let Err(e) = CreatePipe(&mut out_read, &mut out_write, None, 0) {
                let _ = CloseHandle(in_read);
                let _ = CloseHandle(in_write);
                return Err(e).context("creating a pipe");
            }
            let size = COORD { X: term.cols.max(1) as i16, Y: term.rows.max(1) as i16 };
            let hpc = CreatePseudoConsole(size, in_read, out_write, 0);
            // The pseudo console holds its own copies of its ends.
            let _ = CloseHandle(in_read);
            let _ = CloseHandle(out_write);
            let input = std::fs::File::from_raw_handle(in_write.0);
            let output = std::fs::File::from_raw_handle(out_read.0);
            let hpc = hpc.context("starting a pseudo console")?;

            let mut list_size = 0usize;
            let _ = InitializeProcThreadAttributeList(None, 1, None, &mut list_size);
            let mut list_buf = vec![0u8; list_size];
            let list = LPPROC_THREAD_ATTRIBUTE_LIST(list_buf.as_mut_ptr() as _);
            let started = (|| -> Result<PROCESS_INFORMATION> {
                InitializeProcThreadAttributeList(Some(list), 1, None, &mut list_size)?;
                let r = UpdateProcThreadAttribute(
                    list,
                    0,
                    PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE as usize,
                    Some(hpc.0 as *const core::ffi::c_void),
                    std::mem::size_of::<HPCON>(),
                    None,
                    None,
                );
                if let Err(e) = r {
                    DeleteProcThreadAttributeList(list);
                    return Err(e.into());
                }
                let mut si = STARTUPINFOEXW::default();
                si.StartupInfo.cb = std::mem::size_of::<STARTUPINFOEXW>() as u32;
                // Without this, a process whose own stdio is redirected (this
                // one is) can hand those handles to the shell instead of the
                // pseudo console.
                si.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
                si.StartupInfo.hStdInput = INVALID_HANDLE_VALUE;
                si.StartupInfo.hStdOutput = INVALID_HANDLE_VALUE;
                si.StartupInfo.hStdError = INVALID_HANDLE_VALUE;
                si.lpAttributeList = list;
                let mut cmd: Vec<u16> = cmdline.encode_utf16().chain(Some(0)).collect();
                let block = env_block(env);
                let dir = HSTRING::from(cwd.as_os_str());
                let mut pi = PROCESS_INFORMATION::default();
                let r = CreateProcessW(
                    None,
                    Some(PWSTR(cmd.as_mut_ptr())),
                    None,
                    None,
                    false,
                    EXTENDED_STARTUPINFO_PRESENT | CREATE_UNICODE_ENVIRONMENT,
                    Some(block.as_ptr() as *const core::ffi::c_void),
                    &dir,
                    &si.StartupInfo,
                    &mut pi,
                );
                DeleteProcThreadAttributeList(list);
                r.context("starting PowerShell")?;
                Ok(pi)
            })();
            let pi = match started {
                Ok(pi) => pi,
                Err(e) => {
                    ClosePseudoConsole(hpc);
                    return Err(e);
                }
            };
            let _ = CloseHandle(pi.hThread);
            let shared = Arc::new(Shared { process: pi.hProcess.0 as isize, hpc: Mutex::new(Some(hpc.0)) });
            let waiter = shared.clone();
            let wait = Box::new(move || {
                let process = HANDLE(waiter.process as _);
                let mut code = 1u32;
                if WaitForSingleObject(process, INFINITE) == WAIT_OBJECT_0 {
                    let _ = GetExitCodeProcess(process, &mut code);
                }
                // Closing the pseudo console flushes its last output and then
                // ends the output pipe.
                if let Some(h) = waiter.hpc.lock().unwrap().take() {
                    ClosePseudoConsole(HPCON(h));
                }
                code
            });
            let input: Box<dyn Write + Send> = Box::new(input);
            let output: Box<dyn Read + Send> = Box::new(output);
            Ok(Proc { input, output, errors: None, wait, control: shared })
        }
    }
}
