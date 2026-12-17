//! Agent side: runs in the console session as SYSTEM, talks to the service
//! over a private pipe. Also the service side that launches it.

use super::pipe::{Pipe, SDDL_SYSTEM};
use crate::engine::{AgentCmd, AgentEvent, Backend, CmdSink, EngineLink};
use anyhow::{Context, Result, bail};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tracing::{info, warn};
use windows::Win32::Foundation::*;
use windows::Win32::Security::*;
use windows::Win32::System::Environment::{CreateEnvironmentBlock, DestroyEnvironmentBlock};
use windows::Win32::System::RemoteDesktop::{WTSGetActiveConsoleSessionId, WTSQueryUserToken};
use windows::Win32::System::Threading::*;
use windows::core::{PWSTR, w};

/// Trailing 1-byte tag on the agent → service pipe so video/audio payloads stay
/// at offset 0 of the received buffer (zero postcard, zero memmove).
const PIPE_TAG_POSTCARD: u8 = 0;
const PIPE_TAG_VIDEO: u8 = 1;
const PIPE_TAG_AUDIO: u8 = 2;

fn write_agent_event(pipe: &Pipe, ev: AgentEvent) -> Result<()> {
    match ev {
        AgentEvent::Video { header, data } => {
            let mut tail = [0u8; glide_core::VideoHeader::LEN + 1];
            tail[..glide_core::VideoHeader::LEN].copy_from_slice(&header);
            tail[glide_core::VideoHeader::LEN] = PIPE_TAG_VIDEO;
            pipe.write_frame_parts(&[&data, &tail])
        }
        AgentEvent::Audio { seq, data } => {
            let mut tail = [0u8; 5];
            tail[..4].copy_from_slice(&seq.to_le_bytes());
            tail[4] = PIPE_TAG_AUDIO;
            pipe.write_frame_parts(&[&data, &tail])
        }
        other => {
            let b = postcard::to_allocvec(&other)?;
            pipe.write_frame_parts(&[&b, &[PIPE_TAG_POSTCARD]])
        }
    }
}

fn decode_agent_event(mut b: Vec<u8>) -> Result<AgentEvent> {
    let Some(tag) = b.pop() else { bail!("empty agent frame") };
    match tag {
        PIPE_TAG_VIDEO => {
            let hlen = glide_core::VideoHeader::LEN;
            if b.len() < hlen {
                bail!("short video pipe frame");
            }
            let split = b.len() - hlen;
            let mut header = [0u8; glide_core::VideoHeader::LEN];
            header.copy_from_slice(&b[split..]);
            b.truncate(split);
            Ok(AgentEvent::Video { header, data: b })
        }
        PIPE_TAG_AUDIO => {
            if b.len() < 4 {
                bail!("short audio pipe frame");
            }
            let split = b.len() - 4;
            let seq = u32::from_le_bytes(b[split..].try_into().unwrap());
            b.truncate(split);
            Ok(AgentEvent::Audio { seq, data: b })
        }
        PIPE_TAG_POSTCARD => Ok(postcard::from_bytes::<AgentEvent>(&b)?),
        t => bail!("unknown agent frame tag {t}"),
    }
}

/// Agent process entry: `glide.exe --agent <pipe>`.
pub fn run(pipe_name: &str) -> Result<()> {
    let pipe = Arc::new(Pipe::connect(pipe_name)?);
    let (cmd_tx, cmd_rx) = std::sync::mpsc::channel::<AgentCmd>();
    let reader = pipe.clone();
    // Dedicated outbound pipe writer so the capture/encode thread never waits
    // on pipe I/O or a large clipboard write.
    let (out_tx, out_rx) = std::sync::mpsc::channel::<AgentEvent>();
    let emit: super::engine::Emit = Arc::new(move |e: AgentEvent| {
        let _ = out_tx.send(e);
    });
    let device_emit = emit.clone();
    std::thread::Builder::new().name("agent-pipe".into()).spawn(move || {
        unsafe {
            let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST);
        }
        loop {
            match reader.read_frame() {
                Ok(b) => match postcard::from_bytes::<AgentCmd>(&b) {
                    // Keys and mouse go straight to the injector.
                    Ok(AgentCmd::Input(e)) if super::engine::send_input_direct(&e) => {}
                    Ok(cmd) => {
                        // The Mac's microphone and camera never wait behind the picture.
                        let mut cmd = Some(cmd);
                        if super::devices::handle(&mut cmd, &device_emit) {
                            continue;
                        }
                        let Some(cmd) = cmd else { continue };
                        if matches!(cmd, AgentCmd::Shutdown) {
                            super::devices::stop();
                        }
                        if cmd_tx.send(cmd).is_err() {
                            break;
                        }
                    }
                    Err(e) => warn!("bad command: {e}"),
                },
                Err(_) => {
                    super::devices::stop();
                    let _ = cmd_tx.send(AgentCmd::Shutdown);
                    break;
                }
            }
        }
    })?;
    let writer = pipe.clone();
    std::thread::Builder::new().name("agent-pipe-out".into()).spawn(move || {
        unsafe {
            let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_ABOVE_NORMAL);
        }
        while let Ok(ev) = out_rx.recv() {
            if write_agent_event(&writer, ev).is_err() {
                break;
            }
        }
    })?;
    info!("agent running in session {}", super::desktop::current_session());
    let r = super::engine::run(cmd_rx, emit);
    super::devices::stop();
    r
}

struct PipeSink(Arc<Pipe>);

/// Bumped for every agent started, so a late clean-up never touches the next session.
static GENERATION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

impl CmdSink for PipeSink {
    fn send(&self, cmd: AgentCmd) {
        // Windows only accepts a simulated Ctrl+Alt+Del from a service, so it is
        // sent from here: the agent in the user's session would be ignored.
        let cmd = match cmd {
            AgentCmd::SecureAttention => {
                super::desktop::send_sas();
                return;
            }
            AgentCmd::Unlock(secret) => {
                let session = unsafe { WTSGetActiveConsoleSessionId() };
                let state = super::desktop::state_for(session);
                info!("unlock requested; session {session} is {state:?}");
                // Locked, or the sign-in screen after a restart.
                if matches!(state, glide_core::DesktopState::Locked | glide_core::DesktopState::SignedOut) {
                    super::desktop::send_sas();
                }
                AgentCmd::Unlock(secret)
            }
            other => other,
        };
        if let Ok(b) = postcard::to_allocvec(&cmd) {
            let _ = self.0.write_frame(&b);
        }
    }
}

/// Service-side backend: one agent process per remote session, always in
/// the session currently attached to the physical console.
pub struct AgentBackend {
    current: Arc<Mutex<Option<(u32, isize)>>>,
    /// Display layout last reported by an agent (session 0 can't see it).
    last_info: Arc<Mutex<Option<glide_core::HostInfo>>>,
}


impl AgentBackend {
    pub fn new() -> AgentBackend {
        let current: Arc<Mutex<Option<(u32, isize)>>> = Arc::new(Mutex::new(None));
        let watch = current.clone();
        // When the console moves to another session (log off, user switch),
        // end the agent; the session layer reopens it in the new one.
        std::thread::Builder::new()
            .name("console-watch".into())
            .spawn(move || loop {
                std::thread::sleep(Duration::from_millis(500));
                let console = unsafe { WTSGetActiveConsoleSessionId() };
                let mut g = watch.lock().unwrap();
                if let Some((sid, h)) = *g {
                    let h = HANDLE(h as _);
                    let alive = unsafe { WaitForSingleObject(h, 0) } == WAIT_TIMEOUT;
                    if !alive || (console != 0xFFFF_FFFF && console != sid) {
                        if alive {
                            info!("console moved to session {console}; restarting agent");
                            unsafe {
                                let _ = TerminateProcess(h, 0);
                            }
                        }
                        unsafe {
                            let _ = CloseHandle(h);
                        }
                        *g = None;
                    }
                }
            })
            .ok();
        AgentBackend { current, last_info: Arc::new(Mutex::new(None)) }
    }
}

impl Backend for AgentBackend {
    /// The PC's own screens come back a moment after the Mac leaves, unless
    /// it reconnects first (a network hiccup shouldn't make them flash).
    fn session_ended(&self) {
        let generation = GENERATION.load(std::sync::atomic::Ordering::SeqCst);
        let _ = std::thread::Builder::new().name("display-off".into()).spawn(move || {
            std::thread::sleep(Duration::from_millis(3000));
            if GENERATION.load(std::sync::atomic::Ordering::SeqCst) == generation {
                super::vdisplay::hide();
            }
        });
    }

    fn host_info(&self) -> glide_core::HostInfo {
        // The service lives in session 0; describe the console session instead.
        let console = unsafe { WTSGetActiveConsoleSessionId() };
        let cached = self.last_info.lock().unwrap().clone();
        let mut info = match cached {
            Some(i) if !i.displays.is_empty() => i,
            _ => super::engine::host_info(),
        };
        info.user = super::desktop::session_user(console);
        info.desktop = super::desktop::state_for(console);
        info
    }

    /// SSH runs as the user signed in on the PC's screen.
    fn spawn_ssh(&self) -> Result<crate::ssh::tunnel::Helper> {
        let session = unsafe { WTSGetActiveConsoleSessionId() };
        if session == 0xFFFF_FFFF {
            bail!("Nobody is signed in on the PC. Sign in to Windows with Glide first.");
        }
        let exe = std::env::current_exe()?;
        spawn_user_with_pipes(session, &format!("\"{}\" --ssh-session", exe.display()))
    }

    /// The files helper runs as the user signed in on the PC, too.
    fn spawn_files(&self) -> Result<crate::ssh::tunnel::Helper> {
        let session = unsafe { WTSGetActiveConsoleSessionId() };
        if session == 0xFFFF_FFFF {
            bail!("Nobody is signed in on the PC.");
        }
        super::files::prepare_webclient();
        let exe = std::env::current_exe()?;
        spawn_user_with_pipes(session, &format!("\"{}\" --files-session", exe.display()))
    }

    fn open(&self) -> Result<EngineLink> {
        let session = unsafe { WTSGetActiveConsoleSessionId() };
        if session == 0xFFFF_FFFF {
            bail!("no console session");
        }
        GENERATION.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let name = format!(r"\\.\pipe\glide-agent-{:016x}", rand::random::<u64>());
        let pipe = Arc::new(Pipe::server(&name, SDDL_SYSTEM, true)?);
        let exe = std::env::current_exe()?;
        let cmdline = format!("\"{}\" --agent {name}", exe.display());
        let process = spawn_system_in_session(session, &cmdline)?;
        if let Err(e) = pipe.accept(Some(Duration::from_secs(10))) {
            unsafe {
                let _ = TerminateProcess(process, 1);
                let _ = CloseHandle(process);
            }
            return Err(e).context("agent did not connect");
        }
        if let Some((_, old)) = self.current.lock().unwrap().replace((session, process.0 as isize)) {
            let old = HANDLE(old as _);
            unsafe {
                let _ = TerminateProcess(old, 0);
                let _ = CloseHandle(old);
            }
        }
        let (ev_tx, ev_rx) = tokio::sync::mpsc::unbounded_channel();
        let reader = pipe.clone();
        let cache = self.last_info.clone();
        std::thread::Builder::new().name("agent-events".into()).spawn(move || {
            unsafe {
                let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_ABOVE_NORMAL);
            }
            while let Ok(b) = reader.read_frame() {
                match decode_agent_event(b) {
                    Ok(e) => {
                        if let AgentEvent::HostInfo(i) = &e {
                            *cache.lock().unwrap() = Some(i.clone());
                        }
                        if ev_tx.send(e).is_err() {
                            break;
                        }
                    }
                    Err(e) => warn!("bad agent event: {e}"),
                }
            }
        })?;
        Ok(EngineLink { cmd: Box::new(PipeSink(pipe)), events: ev_rx })
    }
}

/// Start a process as SYSTEM inside `session` (on the interactive desktop).
pub fn spawn_system_in_session(session: u32, cmdline: &str) -> Result<HANDLE> {
    unsafe {
        let mut token = HANDLE::default();
        OpenProcessToken(GetCurrentProcess(), TOKEN_ALL_ACCESS, &mut token)?;
        let mut dup = HANDLE::default();
        let r = DuplicateTokenEx(token, TOKEN_ALL_ACCESS, None, SecurityIdentification, TokenPrimary, &mut dup);
        let _ = CloseHandle(token);
        r?;
        SetTokenInformation(dup, TokenSessionId, &session as *const u32 as *const _, 4)?;
        let r = create_with_token(dup, cmdline, None);
        let _ = CloseHandle(dup);
        r
    }
}

/// Start a process as the user logged on to `session` (not elevated).
pub fn spawn_user_in_session(session: u32, cmdline: &str) -> Result<HANDLE> {
    unsafe {
        let mut token = HANDLE::default();
        WTSQueryUserToken(session, &mut token).context("no user signed in")?;
        let mut env: *mut core::ffi::c_void = std::ptr::null_mut();
        let have_env = CreateEnvironmentBlock(&mut env, Some(token), false).is_ok();
        let r = create_with_token(token, cmdline, if have_env { Some(env) } else { None });
        if have_env {
            let _ = DestroyEnvironmentBlock(env);
        }
        let _ = CloseHandle(token);
        r
    }
}

struct OwnedHandle(isize);

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(HANDLE(self.0 as _));
        }
    }
}

/// Start a process as the user signed in to `session`, with its stdin,
/// stdout and stderr on pipes to this process (and no other handle of ours).
pub fn spawn_user_with_pipes(session: u32, cmdline: &str) -> Result<crate::ssh::tunnel::Helper> {
    use std::os::windows::io::FromRawHandle;
    use windows::Win32::System::Pipes::CreatePipe;
    unsafe {
        let mut token = HANDLE::default();
        if WTSQueryUserToken(session, &mut token).is_err() {
            bail!("Nobody is signed in on the PC. Sign in to Windows with Glide first.");
        }
        let token = OwnedHandle(token.0 as isize);
        let sa = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: std::ptr::null_mut(),
            bInheritHandle: true.into(),
        };
        // (child's end, our end) for stdin, stdout, stderr.
        let mut ends: Vec<(OwnedHandle, OwnedHandle)> = Vec::new();
        for child_reads in [true, false, false] {
            let (mut r, mut w) = (HANDLE::default(), HANDLE::default());
            CreatePipe(&mut r, &mut w, Some(&sa), 64 << 10).context("creating a pipe")?;
            let (child, ours) = if child_reads { (r, w) } else { (w, r) };
            let pair = (OwnedHandle(child.0 as isize), OwnedHandle(ours.0 as isize));
            SetHandleInformation(ours, HANDLE_FLAG_INHERIT.0, HANDLE_FLAGS(0))?;
            ends.push(pair);
        }
        let inherit: [HANDLE; 3] = [HANDLE(ends[0].0.0 as _), HANDLE(ends[1].0.0 as _), HANDLE(ends[2].0.0 as _)];
        let mut size = 0usize;
        let _ = InitializeProcThreadAttributeList(None, 1, None, &mut size);
        let mut list_buf = vec![0u8; size];
        let list = LPPROC_THREAD_ATTRIBUTE_LIST(list_buf.as_mut_ptr() as _);
        InitializeProcThreadAttributeList(Some(list), 1, None, &mut size)?;
        let r = UpdateProcThreadAttribute(
            list,
            0,
            PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize,
            Some(inherit.as_ptr() as *const core::ffi::c_void),
            std::mem::size_of_val(&inherit),
            None,
            None,
        );
        if let Err(e) = r {
            DeleteProcThreadAttributeList(list);
            return Err(e.into());
        }
        let mut env: *mut core::ffi::c_void = std::ptr::null_mut();
        let have_env = CreateEnvironmentBlock(&mut env, Some(HANDLE(token.0 as _)), false).is_ok();
        let mut desktop: Vec<u16> = "winsta0\\default".encode_utf16().chain(Some(0)).collect();
        let mut si = STARTUPINFOEXW::default();
        si.StartupInfo.cb = std::mem::size_of::<STARTUPINFOEXW>() as u32;
        si.StartupInfo.lpDesktop = PWSTR(desktop.as_mut_ptr());
        si.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
        si.StartupInfo.hStdInput = inherit[0];
        si.StartupInfo.hStdOutput = inherit[1];
        si.StartupInfo.hStdError = inherit[2];
        si.lpAttributeList = list;
        let mut pi = PROCESS_INFORMATION::default();
        let mut cmd: Vec<u16> = cmdline.encode_utf16().chain(Some(0)).collect();
        let r = CreateProcessAsUserW(
            Some(HANDLE(token.0 as _)),
            None,
            Some(PWSTR(cmd.as_mut_ptr())),
            None,
            None,
            true,
            CREATE_NO_WINDOW | CREATE_UNICODE_ENVIRONMENT | EXTENDED_STARTUPINFO_PRESENT,
            if have_env { Some(env as *const _) } else { None },
            None,
            &si.StartupInfo,
            &mut pi,
        );
        DeleteProcThreadAttributeList(list);
        if have_env {
            let _ = DestroyEnvironmentBlock(env);
        }
        r.context("starting the SSH server as the signed-in user")?;
        let _ = CloseHandle(pi.hThread);
        let process = std::sync::Arc::new(OwnedHandle(pi.hProcess.0 as isize));
        // Hand our ends over as files; the child's ends close with `ends`.
        let mut files = ends.into_iter().map(|(_child, ours)| {
            let h = ours.0;
            std::mem::forget(ours);
            std::fs::File::from_raw_handle(h as _)
        });
        let stdin = files.next().context("stdin")?;
        let stdout = files.next().context("stdout")?;
        let stderr = files.next().context("stderr")?;
        let kill = Box::new(move || {
            let _ = TerminateProcess(HANDLE(process.0 as _), 1);
        });
        Ok(crate::ssh::tunnel::Helper { stdin: Box::new(stdin), stdout: Box::new(stdout), stderr: Box::new(stderr), kill })
    }
}

unsafe fn create_with_token(token: HANDLE, cmdline: &str, env: Option<*mut core::ffi::c_void>) -> Result<HANDLE> {
    let mut desktop: Vec<u16> = "winsta0\\default".encode_utf16().chain(Some(0)).collect();
    let si = STARTUPINFOW {
        cb: std::mem::size_of::<STARTUPINFOW>() as u32,
        lpDesktop: PWSTR(desktop.as_mut_ptr()),
        ..Default::default()
    };
    let mut pi = PROCESS_INFORMATION::default();
    let mut cmd: Vec<u16> = cmdline.encode_utf16().chain(Some(0)).collect();
    unsafe {
        CreateProcessAsUserW(
            Some(token),
            None,
            Some(PWSTR(cmd.as_mut_ptr())),
            None,
            None,
            false,
            CREATE_NO_WINDOW | CREATE_UNICODE_ENVIRONMENT,
            env.map(|e| e as *const _),
            None,
            &si,
            &mut pi,
        )?;
        let _ = CloseHandle(pi.hThread);
    }
    let _ = w!("");
    Ok(pi.hProcess)
}
