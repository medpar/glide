//! SSH through Glide.
//!
//! `ssh` on the Mac runs Glide as its ProxyCommand, which opens a Glide
//! tunnel (`OpenTunnel`) to the PC instead of a remote desktop. The service
//! then starts `glide --ssh-session` as the user signed in on the PC, and
//! that process is a small SSH server speaking over its stdin and stdout, so
//! no port is opened anywhere. Glide has already checked that the Mac is a
//! trusted device, so the server accepts any SSH sign-in and runs everything
//! as that user: shells and commands in PowerShell, SFTP for files.

mod proc;
mod sftp;
pub mod tunnel;

use anyhow::Result;
use bytes::Bytes;
use russh::server::{Auth, ChannelOpenHandle, Msg, Session};
use russh::{Channel, ChannelId, ChannelMsg, ChannelOpenFailure, ChannelWriteHalf};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tracing::{info, warn};

/// The service name in `OpenTunnel`.
pub const SERVICE: &str = "ssh";

/// Seed of the PC's SSH host key: stable, and tied to its Glide identity.
pub fn host_key_seed(identity: &glide_core::crypto::Identity) -> [u8; 32] {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update(b"glide ssh host key v1");
    h.update(identity.to_bytes());
    h.finalize().into()
}

/// `glide --ssh-session`: an SSH server on stdin and stdout. The first 32
/// bytes of stdin are the host key seed, the rest is the SSH connection.
/// Log lines go to stderr, which the service writes to its own log.
pub fn helper_main() -> Result<()> {
    proc::detach_std_handles();
    let _ = tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_ansi(false)
        .without_time()
        .with_target(false)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info,russh=warn".into()),
        )
        .try_init();
    let (mut input, output) = proc::std_files()?;
    let mut seed = [0u8; 32];
    input.read_exact(&mut seed)?;
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build()?;
    let r = rt.block_on(serve(seed, input, output));
    match &r {
        Err(e) if !closed_by_client(e) => info!("ssh session ended: {e:#}"),
        _ => info!("ssh session ended"),
    }
    // Reader threads may still sit in blocking reads; don't wait for them.
    rt.shutdown_timeout(Duration::from_millis(200));
    Ok(())
}

/// `ssh` usually just closes the connection when it's done.
fn closed_by_client(e: &anyhow::Error) -> bool {
    let eof = |io: &std::io::Error| io.kind() == std::io::ErrorKind::UnexpectedEof;
    e.chain().any(|c| {
        c.downcast_ref::<std::io::Error>().is_some_and(eof)
            || matches!(c.downcast_ref::<russh::Error>(), Some(russh::Error::IO(io)) if eof(io))
    })
}

/// A terminal size from the client; 0 means it doesn't know (stdin isn't a terminal).
fn term_size(cols: u32, rows: u32) -> (u16, u16) {
    let pick = |v: u32, default: u16| if v == 0 { default } else { v.min(1000) as u16 };
    (pick(cols, 80), pick(rows, 24))
}

async fn serve(seed: [u8; 32], input: std::fs::File, output: std::fs::File) -> Result<()> {
    let key = russh::keys::PrivateKey::from(russh::keys::ssh_key::private::Ed25519Keypair::from_seed(&seed));
    let config = russh::server::Config {
        server_id: russh::SshId::Standard(format!("SSH-2.0-Glide_{}", glide_core::VERSION).into()),
        auth_rejection_time: Duration::ZERO,
        auth_rejection_time_initial: Some(Duration::ZERO),
        keys: vec![key],
        // The client's ServerAliveInterval and Glide's own keepalives cover a dead link.
        inactivity_timeout: None,
        ..Default::default()
    };
    let stream = tokio::io::join(tokio::fs::File::from_std(input), tokio::fs::File::from_std(output));
    let home = proc::home_dir();
    info!("ssh session for {} in {}", user_name(), home.display());
    let running = russh::server::run_stream(Arc::new(config), stream, Conn { home, channels: HashMap::new() }).await?;
    running.await?;
    Ok(())
}

fn user_name() -> String {
    std::env::var("USERNAME").or_else(|_| std::env::var("USER")).unwrap_or_default()
}

#[derive(Default)]
struct ChanState {
    channel: Option<Channel<Msg>>,
    term: Option<proc::Term>,
    env: Vec<(String, String)>,
}

struct Conn {
    home: PathBuf,
    channels: HashMap<ChannelId, ChanState>,
}

impl Conn {
    /// Start a shell (`command` None) or a command on the channel.
    fn start(&mut self, id: ChannelId, command: Option<String>, session: &mut Session) -> Result<()> {
        let Some(state) = self.channels.get_mut(&id) else {
            session.channel_failure(id)?;
            return Ok(());
        };
        let Some(channel) = state.channel.take() else {
            session.channel_failure(id)?;
            return Ok(());
        };
        let has_term = state.term.is_some();
        let what = match &command {
            Some(_) => "command",
            None => "shell",
        };
        let spec = proc::Spec { command, term: state.term.clone(), env: std::mem::take(&mut state.env) };
        match proc::spawn(spec, &self.home) {
            Ok(p) => {
                info!("started a {what}{}", if has_term { " on a terminal" } else { "" });
                session.channel_success(id)?;
                tokio::spawn(run_process(channel, p, has_term));
            }
            Err(e) => {
                warn!("couldn't start a {what}: {e:#}");
                session.channel_failure(id)?;
            }
        }
        Ok(())
    }
}

impl russh::server::Handler for Conn {
    type Error = anyhow::Error;

    async fn auth_none(&mut self, _user: &str) -> Result<Auth> {
        Ok(Auth::Accept)
    }

    async fn auth_password(&mut self, _user: &str, _password: &str) -> Result<Auth> {
        Ok(Auth::Accept)
    }

    async fn auth_publickey_offered(&mut self, _user: &str, _key: russh::server::PublicKeyOffer<'_>) -> Result<Auth> {
        Ok(Auth::Accept)
    }

    async fn auth_publickey(&mut self, _user: &str, _key: russh::server::VerifiedPublicKey<'_>) -> Result<Auth> {
        Ok(Auth::Accept)
    }

    async fn channel_open_session(&mut self, channel: Channel<Msg>, reply: ChannelOpenHandle, _session: &mut Session) -> Result<()> {
        self.channels.insert(channel.id(), ChanState { channel: Some(channel), ..Default::default() });
        reply.accept().await;
        Ok(())
    }

    /// `ssh -L` to a port on the PC itself (not to other machines).
    async fn channel_open_direct_tcpip(
        &mut self,
        channel: Channel<Msg>,
        host_to_connect: &str,
        port_to_connect: u32,
        _originator_address: &str,
        _originator_port: u32,
        reply: ChannelOpenHandle,
        _session: &mut Session,
    ) -> Result<()> {
        let host = host_to_connect.trim_start_matches('[').trim_end_matches(']').to_string();
        let local = host.eq_ignore_ascii_case("localhost") || host.parse::<std::net::IpAddr>().is_ok_and(|ip| ip.is_loopback());
        let Ok(port) = u16::try_from(port_to_connect) else {
            reply.reject(ChannelOpenFailure::ConnectFailed).await;
            return Ok(());
        };
        if !local {
            reply.reject(ChannelOpenFailure::AdministrativelyProhibited).await;
            return Ok(());
        }
        match tokio::net::TcpStream::connect((host.as_str(), port)).await {
            Ok(mut tcp) => {
                reply.accept().await;
                tokio::spawn(async move {
                    let mut stream = channel.into_stream();
                    let _ = tokio::io::copy_bidirectional(&mut stream, &mut tcp).await;
                });
            }
            Err(_) => reply.reject(ChannelOpenFailure::ConnectFailed).await,
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    async fn pty_request(
        &mut self,
        channel: ChannelId,
        term: &str,
        col_width: u32,
        row_height: u32,
        _pix_width: u32,
        _pix_height: u32,
        _modes: &[(russh::Pty, u32)],
        session: &mut Session,
    ) -> Result<()> {
        match self.channels.get_mut(&channel) {
            Some(state) => {
                let (cols, rows) = term_size(col_width, row_height);
                state.term = Some(proc::Term {
                    name: if term.is_empty() { "xterm-256color".into() } else { term.to_string() },
                    cols,
                    rows,
                });
                session.channel_success(channel)?;
            }
            None => session.channel_failure(channel)?,
        }
        Ok(())
    }

    async fn env_request(&mut self, channel: ChannelId, name: &str, value: &str, session: &mut Session) -> Result<()> {
        match self.channels.get_mut(&channel) {
            Some(state) if !name.is_empty() && !name.contains('=') => {
                state.env.push((name.to_string(), value.to_string()));
                session.channel_success(channel)?;
            }
            _ => session.channel_failure(channel)?,
        }
        Ok(())
    }

    async fn shell_request(&mut self, channel: ChannelId, session: &mut Session) -> Result<()> {
        self.start(channel, None, session)
    }

    async fn exec_request(&mut self, channel: ChannelId, data: &[u8], session: &mut Session) -> Result<()> {
        self.start(channel, Some(String::from_utf8_lossy(data).into_owned()), session)
    }

    async fn subsystem_request(&mut self, channel: ChannelId, name: &str, session: &mut Session) -> Result<()> {
        if name == "sftp" {
            if let Some(ch) = self.channels.get_mut(&channel).and_then(|s| s.channel.take()) {
                info!("started sftp");
                session.channel_success(channel)?;
                tokio::spawn(run_sftp(ch, self.home.clone()));
                return Ok(());
            }
        }
        session.channel_failure(channel)?;
        Ok(())
    }

    async fn channel_close(&mut self, channel: ChannelId, _session: &mut Session) -> Result<()> {
        self.channels.remove(&channel);
        Ok(())
    }
}

/// Serve SFTP on `channel` until the client is done with it, then report
/// success as OpenSSH's sftp-server does: `scp` fails without it.
async fn run_sftp(channel: Channel<Msg>, home: PathBuf) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let (mut reader, writer) = channel.split();
    let (ours, theirs) = tokio::io::duplex(256 << 10);
    russh_sftp::server::run(theirs, sftp::Sftp::new(home)).await;
    let (mut from_sftp, mut to_sftp) = tokio::io::split(ours);
    let inbound = tokio::spawn(async move {
        while let Some(msg) = reader.wait().await {
            match msg {
                ChannelMsg::Data { data } => {
                    if to_sftp.write_all(&data).await.is_err() {
                        break;
                    }
                }
                ChannelMsg::Eof | ChannelMsg::Close => break,
                _ => {}
            }
        }
        // The SFTP server sees the end of its input and stops.
        let _ = to_sftp.shutdown().await;
    });
    let mut buf = vec![0u8; 64 << 10];
    loop {
        match from_sftp.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                if writer.data_bytes(Bytes::copy_from_slice(&buf[..n])).await.is_err() {
                    break;
                }
            }
        }
    }
    inbound.abort();
    let _ = writer.exit_status(0).await;
    let _ = writer.eof().await;
    let _ = writer.close().await;
}

/// Carry a program's output to the channel, and the channel's data to the
/// program, until the program ends (or the client closes the channel).
async fn run_process(channel: Channel<Msg>, p: proc::Proc, on_term: bool) {
    let (mut reader, writer) = channel.split();
    let writer = Arc::new(writer);
    let control = p.control.clone();

    let (in_tx, mut in_rx) = tokio::sync::mpsc::channel::<Bytes>(64);
    let mut input = p.input;
    std::thread::spawn(move || {
        while let Some(b) = in_rx.blocking_recv() {
            if input.write_all(&b).and_then(|_| input.flush()).is_err() {
                break;
            }
        }
    });
    let out = pump(p.output, writer.clone(), None);
    let err = p.errors.map(|e| pump(e, writer.clone(), Some(1)));
    let (code_tx, mut code_rx) = tokio::sync::oneshot::channel::<u32>();
    let wait = p.wait;
    std::thread::spawn(move || {
        let _ = code_tx.send(wait());
    });
    let outputs = async move {
        let _ = out.await;
        if let Some(e) = err {
            let _ = e.await;
        }
    };
    tokio::pin!(outputs);

    let mut in_tx = Some(in_tx);
    let mut code: Option<u32> = None;
    let mut drained = false;
    // A program can leave its output open after it exits (a child it left
    // running holds it); don't keep the channel open for that.
    let linger = tokio::time::sleep(Duration::from_secs(3600));
    tokio::pin!(linger);
    loop {
        tokio::select! {
            m = reader.wait() => match m {
                Some(ChannelMsg::Data { data }) => {
                    if let Some(tx) = &in_tx {
                        if tx.send(data).await.is_err() {
                            in_tx = None;
                        }
                    }
                }
                // On a terminal, end of input is typed (Ctrl+D); closing the
                // terminal's input would end the terminal itself.
                Some(ChannelMsg::Eof) => {
                    if !on_term {
                        in_tx = None;
                    }
                }
                Some(ChannelMsg::WindowChange { col_width, row_height, .. }) => {
                    let (cols, rows) = term_size(col_width, row_height);
                    control.resize(cols, rows);
                }
                Some(ChannelMsg::Close) | None => {
                    control.kill();
                    return;
                }
                _ => {}
            },
            _ = &mut outputs, if !drained => {
                drained = true;
            }
            c = &mut code_rx, if code.is_none() => {
                code = Some(c.unwrap_or(1));
                linger.as_mut().reset(tokio::time::Instant::now() + Duration::from_secs(2));
            }
            _ = &mut linger, if code.is_some() && !drained => {
                drained = true;
            }
        }
        if drained && code.is_some() {
            break;
        }
    }
    drop(in_tx);
    let _ = writer.exit_status(code.unwrap_or(1)).await;
    let _ = writer.eof().await;
    let _ = writer.close().await;
}

/// Read `r` on a thread and send what it gives to the channel (stderr when `ext` is 1).
fn pump(mut r: Box<dyn Read + Send>, w: Arc<ChannelWriteHalf<Msg>>, ext: Option<u32>) -> tokio::task::JoinHandle<()> {
    let (tx, mut rx) = tokio::sync::mpsc::channel::<Vec<u8>>(16);
    std::thread::spawn(move || {
        let mut buf = vec![0u8; 32 * 1024];
        loop {
            match r.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    if tx.blocking_send(buf[..n].to_vec()).is_err() {
                        break;
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(_) => break,
            }
        }
    });
    tokio::spawn(async move {
        while let Some(chunk) = rx.recv().await {
            let r = match ext {
                None => w.data_bytes(chunk).await,
                Some(x) => w.extended_data_bytes(x, chunk).await,
            };
            if r.is_err() {
                break;
            }
        }
    })
}
