//! Service side of an SSH tunnel: start the SSH server process as the
//! signed-in user and carry bytes between it and the Mac.

use anyhow::{Context, Result};
use glide_core::session::{Incoming, Session};
use glide_core::{Msg, now_us};
use std::io::{BufRead, Read, Write};
use std::time::Duration;
use tokio::sync::mpsc;
use tracing::info;

/// Tunnel data goes in pieces of at most this many bytes.
pub const CHUNK: usize = 32 * 1024;

/// A running `glide --ssh-session`.
pub struct Helper {
    pub stdin: Box<dyn Write + Send>,
    pub stdout: Box<dyn Read + Send>,
    pub stderr: Box<dyn Read + Send>,
    /// Ends it now (harmless once it has exited).
    pub kill: Box<dyn Fn() + Send + Sync>,
}

/// Start a helper (`role`: "--ssh-session", "--files-session") as the user
/// running this process (console hosts and tests).
pub fn spawn_here(role: &str) -> Result<Helper> {
    use std::process::Stdio;
    let mut cmd = std::process::Command::new(std::env::current_exe()?);
    cmd.arg(role).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    let mut child = cmd.spawn().context("starting the SSH server")?;
    let stdin = Box::new(child.stdin.take().context("no stdin")?);
    let stdout = Box::new(child.stdout.take().context("no stdout")?);
    let stderr = Box::new(child.stderr.take().context("no stderr")?);
    let child = std::sync::Arc::new(std::sync::Mutex::new(Some(child)));
    let reaper = child.clone();
    std::thread::spawn(move || loop {
        {
            let mut g = reaper.lock().unwrap();
            match g.as_mut().map(|c| c.try_wait()) {
                Some(Ok(None)) => {}
                _ => {
                    *g = None;
                    return;
                }
            }
        }
        std::thread::sleep(Duration::from_millis(250));
    });
    let kill = Box::new(move || {
        if let Some(c) = child.lock().unwrap().as_mut() {
            let _ = c.kill();
        }
    });
    Ok(Helper { stdin, stdout, stderr, kill })
}

/// Run an open tunnel until either side ends it; returns why it ended.
pub async fn run(session: &Session, incoming: &mut mpsc::UnboundedReceiver<Incoming>, helper: Helper, seed: [u8; 32], label: &'static str) -> String {
    let Helper { mut stdin, mut stdout, stderr, kill } = helper;

    std::thread::spawn(move || {
        for line in std::io::BufReader::new(stderr).lines() {
            match line {
                Ok(l) if !l.trim().is_empty() => info!("{label}: {}", l.trim_end()),
                Ok(_) => {}
                Err(_) => break,
            }
        }
    });

    // Mac → SSH server. Dropping the sender ends its input.
    let (in_tx, mut in_rx) = mpsc::channel::<Vec<u8>>(256);
    std::thread::spawn(move || {
        if stdin.write_all(&seed).and_then(|_| stdin.flush()).is_err() {
            return;
        }
        while let Some(b) = in_rx.blocking_recv() {
            if stdin.write_all(&b).and_then(|_| stdin.flush()).is_err() {
                break;
            }
        }
    });

    // SSH server → Mac.
    let (out_tx, mut out_rx) = mpsc::channel::<Vec<u8>>(16);
    std::thread::spawn(move || {
        let mut buf = vec![0u8; CHUNK];
        loop {
            match stdout.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    if out_tx.blocking_send(buf[..n].to_vec()).is_err() {
                        break;
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(_) => break,
            }
        }
    });
    let out_session = session.clone();
    let mut outbound = tokio::spawn(async move {
        while let Some(b) = out_rx.recv().await {
            out_session.send(&Msg::TunnelData(b));
        }
        out_session.send(&Msg::TunnelEof);
    });

    let mut in_tx = Some(in_tx);
    let mut server_done = false;
    // Once the server has ended, the Mac closes the session after taking the
    // last bytes; this is how long it gets.
    let grace = tokio::time::sleep(Duration::from_secs(3600));
    tokio::pin!(grace);
    let reason = loop {
        tokio::select! {
            m = incoming.recv() => match m {
                Some(Incoming::Msg(Msg::TunnelData(b))) => {
                    if let Some(tx) = &in_tx {
                        if tx.send(b).await.is_err() {
                            in_tx = None;
                        }
                    }
                }
                Some(Incoming::Msg(Msg::TunnelEof)) => in_tx = None,
                Some(Incoming::Msg(Msg::Ping { t_us })) => session.send_dgram(&Msg::Pong { t_us, host_us: now_us() }),
                Some(Incoming::Path(p)) => info!("{label} path is now {p:?}"),
                Some(Incoming::Closed(r)) => break r,
                None => break "Connection closed".to_string(),
                Some(_) => {}
            },
            _ = &mut outbound, if !server_done => {
                server_done = true;
                grace.as_mut().reset(tokio::time::Instant::now() + Duration::from_secs(20));
            }
            _ = &mut grace, if server_done => break format!("The {label} session ended"),
        }
    };
    drop(in_tx);
    outbound.abort();
    // The server ends by itself once its input closes; make sure it does.
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(5)).await;
        kill();
    });
    reason
}
