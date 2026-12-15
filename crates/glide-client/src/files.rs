//! The Mac's end of the "files" tunnel (1.3.0): files dropped or pasted on
//! the PC, files copied on the PC, and Mac folders shown on the PC as a drive.

use crate::client::ConnectConfig;
use glide_core::files::*;
use glide_core::session::{Incoming, Session};
use glide_core::{FILES_SINCE, Msg};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, RwLock};
use tokio::sync::mpsc;

pub enum Cmd {
    Send { xfer: u32, paths: Vec<PathBuf>, purpose: Purpose },
    Fetch { xfer: u32, token: u64, dest: PathBuf },
    /// Mac folders for the PC's drive: (name, path, read-only). None stops sharing.
    Share { label: String, folders: Vec<(String, PathBuf, bool)> },
    Cancel { xfer: u32 },
}

#[derive(Debug, Clone)]
pub enum Event {
    Open,
    Progress { xfer: u32, sent: u64, total: u64 },
    /// The PC has the files; `place` says where.
    Done { xfer: u32, place: String },
    /// Files from the PC are in place on this Mac.
    Fetched { xfer: u32, paths: Vec<PathBuf> },
    Failed { xfer: u32, reason: String },
    /// The PC's clipboard holds these files (or none).
    Clipboard { token: u64, entries: Vec<Entry> },
    Shared { drive: Option<String>, error: Option<String> },
    Closed { reason: String },
}

#[derive(Clone)]
pub struct Handle {
    tx: mpsc::UnboundedSender<Cmd>,
}

impl Handle {
    pub fn send(&self, c: Cmd) {
        let _ = self.tx.send(c);
    }
}

pub fn spawn(rt: &tokio::runtime::Handle, cfg: ConnectConfig, events: Arc<dyn Fn(Event) + Send + Sync>) -> Handle {
    let (tx, rx) = mpsc::unbounded_channel();
    rt.spawn(run(cfg, rx, events));
    Handle { tx }
}

fn out_fn(session: &Session) -> impl Fn(FileMsg) + Send + Sync + Clone + 'static {
    let s = session.clone();
    move |m: FileMsg| s.send(&Msg::TunnelData(m.frame()))
}

type Shares = Arc<RwLock<Vec<(String, PathBuf, bool)>>>;

/// A request about the drive: its first path part names the shared folder.
fn drive(shares: &Shares, op: DriveOp) -> Result<DriveOk, DriveError> {
    let shares = shares.read().unwrap().clone();
    let split = |p: &str| -> Result<(usize, String), DriveError> {
        let (first, rest) = p.split_once('/').unwrap_or((p, ""));
        let i = shares.iter().position(|s| s.0.eq_ignore_ascii_case(first)).ok_or(DriveError::NotFound)?;
        Ok((i, rest.to_string()))
    };
    let root = Meta { dir: true, read_only: true, ..Default::default() };
    match op {
        DriveOp::Stat { path } if path.is_empty() => Ok(DriveOk::Meta(root)),
        DriveOp::List { path } if path.is_empty() => {
            let mut out = Vec::new();
            for (name, p, ro) in &shares {
                if let Ok(DriveOk::Meta(m)) = drive_op(p, *ro, DriveOp::Stat { path: String::new() }) {
                    out.push((name.clone(), m));
                }
            }
            Ok(DriveOk::List(out))
        }
        DriveOp::Rename { from, to, replace } => {
            let ((a, from), (b, to)) = (split(&from)?, split(&to)?);
            if a != b || from.is_empty() || to.is_empty() {
                return Err(DriveError::Denied);
            }
            drive_op(&shares[a].1, shares[a].2, DriveOp::Rename { from, to, replace })
        }
        op => {
            let path = match &op {
                DriveOp::Stat { path }
                | DriveOp::List { path }
                | DriveOp::Read { path, .. }
                | DriveOp::Write { path, .. }
                | DriveOp::SetLen { path, .. }
                | DriveOp::MakeDir { path }
                | DriveOp::Delete { path }
                | DriveOp::SetModified { path, .. } => path.clone(),
                DriveOp::Rename { .. } => unreachable!(),
            };
            if path.is_empty() {
                return Err(DriveError::Denied);
            }
            let (i, rest) = split(&path)?;
            let op = match op {
                DriveOp::Stat { .. } => DriveOp::Stat { path: rest },
                DriveOp::List { .. } => DriveOp::List { path: rest },
                DriveOp::Read { offset, len, .. } => DriveOp::Read { path: rest, offset, len },
                DriveOp::Write { offset, data, truncate, .. } => DriveOp::Write { path: rest, offset, data, truncate },
                DriveOp::SetLen { len, .. } => DriveOp::SetLen { path: rest, len },
                DriveOp::MakeDir { .. } => DriveOp::MakeDir { path: rest },
                DriveOp::Delete { .. } => DriveOp::Delete { path: rest },
                DriveOp::SetModified { modified, .. } => DriveOp::SetModified { path: rest, modified },
                DriveOp::Rename { .. } => unreachable!(),
            };
            drive_op(&shares[i].1, shares[i].2, op)
        }
    }
}

async fn run(cfg: ConnectConfig, mut cmds: mpsc::UnboundedReceiver<Cmd>, events: Arc<dyn Fn(Event) + Send + Sync>) {
    let (session, mut incoming, _) = match crate::tunnel::open(&cfg, SERVICE, FILES_SINCE, "File transfer").await {
        Ok(t) => t,
        Err(e) => {
            events(Event::Closed { reason: format!("{e:#}") });
            return;
        }
    };
    let out = out_fn(&session);
    out(FileMsg::Hello { proto: PROTO, version: env!("CARGO_PKG_VERSION").into() });
    events(Event::Open);

    let mut deframer = Deframer::default();
    let gates: Arc<std::sync::Mutex<HashMap<u32, Arc<AckGate>>>> = Default::default();
    let mut receivers: HashMap<u32, (Receiver, PathBuf)> = HashMap::new();
    let mut fetch_dest: HashMap<u32, PathBuf> = HashMap::new();
    let shares: Shares = Default::default();

    let reason = loop {
        tokio::select! {
            c = cmds.recv() => match c {
                None => break "Closed".to_string(),
                Some(Cmd::Send { xfer, paths, purpose }) => {
                    let gate = Arc::new(AckGate::default());
                    gates.lock().unwrap().insert(xfer, gate.clone());
                    let (out, ev, gates) = (out.clone(), events.clone(), gates.clone());
                    tokio::task::spawn_blocking(move || {
                        let result = list_sources(&paths).and_then(|sources| {
                            send_transfer(xfer, purpose, sources, &gate, &mut |m| out(m), &mut |sent, total| ev(Event::Progress { xfer, sent, total }))
                        });
                        if let Err(e) = result {
                            out(FileMsg::Cancel { xfer, reason: format!("{e:#}") });
                            gates.lock().unwrap().remove(&xfer);
                            ev(Event::Failed { xfer, reason: format!("{e:#}") });
                        }
                    });
                }
                Some(Cmd::Fetch { xfer, token, dest }) => {
                    fetch_dest.insert(xfer, dest);
                    out(FileMsg::Fetch { xfer, token });
                }
                Some(Cmd::Share { label, folders }) => {
                    let on = !folders.is_empty();
                    *shares.write().unwrap() = folders;
                    out(FileMsg::Share { label: on.then_some(label), read_only: false });
                }
                Some(Cmd::Cancel { xfer }) => {
                    if let Some(g) = gates.lock().unwrap().remove(&xfer) {
                        g.cancel();
                    }
                    if let Some((mut r, _)) = receivers.remove(&xfer) {
                        r.abort();
                    }
                    out(FileMsg::Cancel { xfer, reason: "Cancelled".into() });
                }
            },
            m = incoming.recv() => match m {
                Some(Incoming::Msg(Msg::TunnelData(b))) => {
                    deframer.push(&b);
                    loop {
                        let msg = match deframer.next() {
                            Ok(Some(Ok(m))) => m,
                            Ok(Some(Err(_))) => continue,
                            Ok(None) => break,
                            Err(e) => {
                                session.close("Bad file message");
                                events(Event::Closed { reason: format!("{e:#}") });
                                return;
                            }
                        };
                        match msg {
                            FileMsg::Ack { xfer, bytes } => {
                                if let Some(g) = gates.lock().unwrap().get(&xfer) {
                                    g.ack(bytes);
                                }
                            }
                            FileMsg::Done { xfer, place } => {
                                gates.lock().unwrap().remove(&xfer);
                                events(Event::Done { xfer, place });
                            }
                            FileMsg::Cancel { xfer, reason } => {
                                if let Some(g) = gates.lock().unwrap().remove(&xfer) {
                                    g.cancel();
                                }
                                if let Some((mut r, _)) = receivers.remove(&xfer) {
                                    r.abort();
                                }
                                events(Event::Failed { xfer, reason });
                            }
                            FileMsg::Begin { xfer, entries, .. } => {
                                let Some(dest) = fetch_dest.remove(&xfer) else {
                                    out(FileMsg::Cancel { xfer, reason: "Not asked for".into() });
                                    continue;
                                };
                                match Receiver::new(&dest, entries) {
                                    Ok(r) => {
                                        receivers.insert(xfer, (r, dest));
                                    }
                                    Err(e) => {
                                        out(FileMsg::Cancel { xfer, reason: format!("{e:#}") });
                                        events(Event::Failed { xfer, reason: format!("{e:#}") });
                                    }
                                }
                            }
                            FileMsg::Data { xfer, data } => {
                                let Some((r, _)) = receivers.get_mut(&xfer) else { continue };
                                match r.data(&data) {
                                    Ok(Some(bytes)) => out(FileMsg::Ack { xfer, bytes }),
                                    Ok(None) => {}
                                    Err(e) => {
                                        if let Some((mut r, _)) = receivers.remove(&xfer) {
                                            r.abort();
                                        }
                                        out(FileMsg::Cancel { xfer, reason: format!("{e:#}") });
                                        events(Event::Failed { xfer, reason: format!("{e:#}") });
                                    }
                                }
                            }
                            FileMsg::End { xfer } => {
                                let Some((r, dest)) = receivers.remove(&xfer) else { continue };
                                match r.finish() {
                                    Ok(paths) => {
                                        out(FileMsg::Done { xfer, place: dest.display().to_string() });
                                        events(Event::Fetched { xfer, paths });
                                    }
                                    Err(e) => {
                                        out(FileMsg::Cancel { xfer, reason: format!("{e:#}") });
                                        events(Event::Failed { xfer, reason: format!("{e:#}") });
                                    }
                                }
                            }
                            FileMsg::Clipboard { token, entries } => events(Event::Clipboard { token, entries }),
                            FileMsg::Shared { drive, error } => events(Event::Shared { drive, error }),
                            FileMsg::Drive { req, op } => {
                                let (out, shares) = (out.clone(), shares.clone());
                                tokio::task::spawn_blocking(move || out(FileMsg::DriveReply { req, result: drive(&shares, op) }));
                            }
                            FileMsg::Hello { .. } | FileMsg::Fetch { .. } | FileMsg::Share { .. } | FileMsg::DriveReply { .. } => {}
                        }
                    }
                }
                Some(Incoming::Msg(Msg::TunnelEof)) => break "The PC closed file transfer".to_string(),
                Some(Incoming::Closed(r)) => break r,
                None => break "Connection closed".to_string(),
                Some(_) => {}
            },
        }
    };
    for (_, g) in gates.lock().unwrap().drain() {
        g.cancel();
    }
    for (_, (mut r, _)) in receivers.drain() {
        r.abort();
    }
    session.close("Files closed");
    events(Event::Closed { reason });
}
