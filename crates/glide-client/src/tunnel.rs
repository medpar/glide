//! `ssh`'s ProxyCommand: carry the SSH connection on stdin and stdout to
//! the SSH server on the PC, through a Glide tunnel.
//!
//! Nothing but SSH bytes may go to stdout; messages go to stderr, which
//! `ssh` shows.

use crate::client::ConnectConfig;
use anyhow::{Result, anyhow, bail};
use glide_core::auth::{ClientParams, ConnectError, client_connect};
use glide_core::crypto::{Identity, b64, unb64};
use glide_core::relay::Relay;
use glide_core::session::Incoming;
use glide_core::*;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::mpsc;

const CHUNK: usize = 32 * 1024;

/// What a finished tunnel learned: the PC's key, for pinning on first use.
pub struct Opened {
    pub host_key: String,
}

/// `ssh` reads a bare 9-digit host such as 615914444 as an IPv4 address in
/// integer form, and hands `%h` over as "36.182.27.204": turn that back
/// into the PC ID.
fn host_to_id(host: &str) -> String {
    match host.parse::<std::net::Ipv4Addr>().map(u32::from) {
        Ok(n) if (100_000_000..1_000_000_000).contains(&n) => n.to_string(),
        _ => host.to_string(),
    }
}

fn explain(e: anyhow::Error) -> anyhow::Error {
    match e.downcast_ref::<ConnectError>() {
        Some(ConnectError::Cancelled) | Some(ConnectError::WrongPassword) => {
            anyhow!("This Mac isn't paired with the PC yet. Connect to it once in Glide, then try again.")
        }
        _ => e,
    }
}

/// Connect to the PC in `cfg` and open a tunnel to `service`, which needs
/// Glide `since` on the PC; `what` names it in messages ("SSH").
pub async fn open(
    cfg: &ConnectConfig,
    service: &str,
    since: &str,
    what: &str,
) -> Result<(glide_core::session::Session, mpsc::UnboundedReceiver<Incoming>, Opened)> {
    glide_core::install_crypto_provider();
    let identity = Identity::from_bytes(&unb64(&cfg.identity)?)?;
    let pinned = match &cfg.pinned_host_key {
        Some(k) if !k.is_empty() => {
            let v = unb64(k)?;
            Some(<[u8; 32]>::try_from(v.as_slice()).map_err(|_| anyhow!("bad pinned key"))?)
        }
        _ => None,
    };
    let params = ClientParams {
        relay: Relay::new(&cfg.relay),
        host_id: normalize_id(&host_to_id(&cfg.host_id))
            .ok_or_else(|| anyhow!("{} isn't a PC ID: use the 9-digit ID shown on the PC.", cfg.host_id))?,
        identity,
        name: cfg.name.clone(),
        os: cfg.os.clone(),
        pinned_host_key: pinned,
        password: cfg.password.clone().filter(|p| !p.is_empty()),
    };
    // There's no way to ask for a password here: a Mac that isn't paired yet stops.
    let (_, no_passwords) = mpsc::unbounded_channel::<String>();
    let connected = client_connect(params, no_passwords, |_| {}).await.map_err(explain)?;
    let session = connected.session;
    let mut incoming = connected.incoming;
    if !version_at_least(&connected.host.version, since) {
        session.close(&format!("{what} needs a newer Glide on the PC"));
        bail!(
            "The PC has Glide {}; {what} needs {since} or later. The PC updates itself within the hour once nobody is connected to it.",
            connected.host.version
        );
    }
    session.send(&Msg::OpenTunnel { service: service.to_string() });
    let answer = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            match incoming.recv().await {
                Some(Incoming::Msg(Msg::TunnelOpened)) => return Ok(()),
                Some(Incoming::Msg(Msg::TunnelRefused { reason })) => return Err(anyhow!(reason)),
                Some(Incoming::Closed(r)) => return Err(anyhow!(r)),
                None => return Err(anyhow!("The connection closed.")),
                Some(_) => {}
            }
        }
    })
    .await;
    match answer {
        Ok(Ok(())) => {}
        Ok(Err(e)) => {
            session.close(&format!("{what} refused"));
            return Err(e);
        }
        Err(_) => {
            session.close(&format!("{what} timed out"));
            bail!("The PC didn't start {what} in time.");
        }
    }
    if cfg.direct {
        session.start_direct();
    }
    let opened = Opened { host_key: b64(&connected.host_key) };
    Ok((session, incoming, opened))
}

/// Run `ssh`'s side of a tunnel to `service` on the PC in `cfg`, over
/// `input` and `output` (stdin and stdout), until either side closes it.
/// `on_open` runs once the PC has accepted the tunnel.
pub async fn run<R, W>(cfg: ConnectConfig, service: &str, input: R, mut output: W, on_open: impl FnOnce(Opened)) -> Result<()>
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let (session, mut incoming, opened) = open(&cfg, service, TUNNELS_SINCE, "SSH").await?;
    on_open(opened);

    let sender = session.clone();
    let reader = tokio::spawn(async move {
        let mut input = input;
        let mut buf = vec![0u8; CHUNK];
        loop {
            match input.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => sender.send(&Msg::TunnelData(buf[..n].to_vec())),
            }
        }
        sender.send(&Msg::TunnelEof);
    });

    let result = loop {
        match incoming.recv().await {
            Some(Incoming::Msg(Msg::TunnelData(b))) => {
                if output.write_all(&b).await.is_err() {
                    // ssh has gone.
                    break Ok(());
                }
            }
            Some(Incoming::Msg(Msg::TunnelEof)) => break Ok(()),
            Some(Incoming::Closed(r)) => break Err(anyhow!(r)),
            None => break Ok(()),
            Some(_) => {}
        }
    };
    let _ = output.flush().await;
    reader.abort();
    session.close("SSH closed");
    // Let the goodbye go out before the process exits.
    tokio::time::sleep(Duration::from_millis(200)).await;
    result
}

/// This process's stdin and stdout as files, without std's line buffering.
pub fn stdio() -> std::io::Result<(tokio::fs::File, tokio::fs::File)> {
    #[cfg(unix)]
    let (i, o) = {
        use std::os::fd::AsFd;
        (std::io::stdin().as_fd().try_clone_to_owned()?, std::io::stdout().as_fd().try_clone_to_owned()?)
    };
    #[cfg(windows)]
    let (i, o) = {
        use std::os::windows::io::AsHandle;
        (std::io::stdin().as_handle().try_clone_to_owned()?, std::io::stdout().as_handle().try_clone_to_owned()?)
    };
    Ok((tokio::fs::File::from_std(std::fs::File::from(i)), tokio::fs::File::from_std(std::fs::File::from(o))))
}

#[cfg(test)]
mod tests {
    #[test]
    fn host_to_id() {
        assert_eq!(super::host_to_id("36.182.27.204"), "615914444");
        assert_eq!(super::host_to_id("615914444"), "615914444");
        assert_eq!(super::host_to_id("615 914 444"), "615 914 444");
        assert_eq!(super::host_to_id("1.2.3.4"), "1.2.3.4");
    }
}
