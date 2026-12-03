//! The native driver: carries out the core's actions with tokio (session
//! socket via tungstenite, peer connections via webrtc-rs) and feeds back
//! what happened. Games use the non-blocking `Engine` handle: commands go
//! in, events come out of `poll()` (Bevy-friendly; nothing blocks).
//!
//! webrtc-rs 0.21 relays over UDP TURN only. When UDP is blocked, a native
//! client plays over the ws relay (the last rung, always on 443).

use crate::core::{
    relay_frame_droppable, Action, Config, Core, Event, IceServer, LEAVE_MAX_MS, TICK_MS,
};
use crate::link::PathId;
use bytes::BytesMut;
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio_tungstenite::tungstenite::Message;
use webrtc::data_channel::{DataChannel, DataChannelEvent, RTCDataChannelInit};
use webrtc::peer_connection::{
    PeerConnection, PeerConnectionBuilder, PeerConnectionEventHandler, RTCConfigurationBuilder,
    RTCIceCandidateInit, RTCIceServer, RTCIceTransportPolicy, RTCPeerConnectionIceEvent,
    RTCPeerConnectionState, RTCSessionDescription, RTCStatsReport, RTCStatsReportEntry,
    SettingEngineBuilder, StatsSelector,
};

enum Cmd {
    Create {
        game: String,
        kind: String,
        name: String,
        meta: Value,
        settings: Value,
        reply: async_channel::Sender<u32>,
    },
    Join {
        code: String,
        kind: String,
        name: String,
        meta: Value,
        settings: Value,
        reply: async_channel::Sender<u32>,
    },
    Leave,
    /// Leave and say when it's over: whether the edge is known to have it.
    LeaveWait(async_channel::Sender<bool>),
    Update(Value),
    Kick(u16),
    MemberUpdate {
        name: Option<String>,
        meta: Option<Value>,
        reply: async_channel::Sender<u32>,
    },
    Send {
        to: u16,
        reliable: bool,
        bytes: Vec<u8>,
    },
    Report(Value),
    Stats(async_channel::Sender<Value>),
    Blackhole(PathId, bool),
    Away(async_channel::Sender<u32>),
    Back(async_channel::Sender<u32>),
    Auth {
        token: Option<String>,
        reply: async_channel::Sender<u32>,
    },
    Shutdown,
}

enum Io {
    SockOpen(u64),
    SockText(u64, String),
    SockBinary(u64, Vec<u8>),
    SockClosed(u64),
    /// The edge's close frame carried this code (before `SockClosed`).
    SockCloseCode(u64, u16),
    /// A `POST /v1/leave` ended (true: 2xx).
    LeavePosted(bool),
    PcSignal {
        mid: u16,
        path: PathId,
        gen: u32,
        signal: Value,
    },
    PcOpen {
        mid: u16,
        path: PathId,
        gen: u32,
    },
    PcClosed {
        mid: u16,
        path: PathId,
        gen: u32,
    },
    PcData {
        mid: u16,
        path: PathId,
        bytes: Vec<u8>,
    },
    PcInfo {
        mid: u16,
        path: PathId,
        gen: u32,
        info: Value,
    },
}

/// A live connection to partii. Cheap to poll every frame.
pub struct Engine {
    cmd: async_channel::Sender<Cmd>,
    events: async_channel::Receiver<Event>,
    /// Closed when the actor has finished (after a goodbye on shutdown).
    done: std::sync::Mutex<std::sync::mpsc::Receiver<()>>,
    _rt: Arc<tokio::runtime::Runtime>,
}

impl Engine {
    /// Start connecting. Events (starting with `Online`) arrive via `poll`.
    pub fn start(cfg: Config) -> Self {
        let rt = Arc::new(
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .thread_name("partii")
                .enable_all()
                .build()
                .expect("partii: tokio runtime"),
        );
        let (cmd_tx, cmd_rx) = async_channel::unbounded();
        let (ev_tx, ev_rx) = async_channel::unbounded();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        rt.spawn(async move {
            actor(cfg, cmd_rx, ev_tx).await;
            drop(done_tx);
        });
        Self {
            cmd: cmd_tx,
            events: ev_rx,
            done: std::sync::Mutex::new(done_rx),
            _rt: rt,
        }
    }

    /// A fresh random connection id (one per launch).
    pub fn new_conn_id() -> String {
        let mut b = [0u8; 18];
        getrandom::fill(&mut b).expect("random");
        b.iter()
            .map(|x| {
                b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_"
                    [(*x & 63) as usize] as char
            })
            .collect()
    }

    /// Every event since the last call.
    pub fn poll(&self) -> Vec<Event> {
        let mut v = Vec::new();
        while let Ok(e) = self.events.try_recv() {
            v.push(e);
        }
        v
    }

    /// Wait for the next event (for tools and tests, not game loops).
    pub fn next_event(&self, timeout: Duration) -> Option<Event> {
        let rx = self.events.clone();
        self._rt
            .block_on(async move { tokio::time::timeout(timeout, rx.recv()).await.ok()?.ok() })
    }

    pub fn create(
        &self,
        game: &str,
        max_members: Option<u32>,
        kind: &str,
        name: &str,
        meta: Value,
    ) -> u32 {
        self.create_with(
            game,
            kind,
            name,
            meta,
            serde_json::json!({"max_members": max_members}),
        )
    }
    /// `create` with room settings from the start, e.g. `{"max_members": 32, "kinds": {"game": {"joinable": false}}, "away_grace_ms": 60000}`
    /// (`away_grace_ms`: how long an away member keeps its seat, 5000–300000, default 30000).
    pub fn create_with(
        &self,
        game: &str,
        kind: &str,
        name: &str,
        meta: Value,
        settings: Value,
    ) -> u32 {
        let (tx, rx) = async_channel::bounded(1);
        let _ = self.cmd.try_send(Cmd::Create {
            game: game.into(),
            kind: kind.into(),
            name: name.into(),
            meta,
            settings,
            reply: tx,
        });
        rx.recv_blocking().unwrap_or(0)
    }
    /// Change your own member name and/or meta; the others get `Event::MemberUpdated`.
    pub fn member_update(&self, name: Option<&str>, meta: Option<Value>) -> u32 {
        let (tx, rx) = async_channel::bounded(1);
        let _ = self.cmd.try_send(Cmd::MemberUpdate {
            name: name.map(Into::into),
            meta,
            reply: tx,
        });
        rx.recv_blocking().unwrap_or(0)
    }
    pub fn join(&self, code: &str, kind: &str, name: &str, meta: Value) -> u32 {
        self.join_with(code, kind, name, meta, Value::Null)
    }
    /// `join` with extra fields, e.g. `{"net_version": "a1b2c3d4e5f6"}`.
    pub fn join_with(
        &self,
        code: &str,
        kind: &str,
        name: &str,
        meta: Value,
        settings: Value,
    ) -> u32 {
        let (tx, rx) = async_channel::bounded(1);
        let _ = self.cmd.try_send(Cmd::Join {
            code: code.into(),
            kind: kind.into(),
            name: name.into(),
            meta,
            settings,
            reply: tx,
        });
        rx.recv_blocking().unwrap_or(0)
    }
    /// Leave the room. Returns at once; the leave is made sure of in the
    /// background (an ack on the socket, else `POST /v1/leave`; PROTOCOL.md
    /// "Leaving"). A quit path that must know it went uses `leave_wait`.
    pub fn leave(&self) {
        let _ = self.cmd.try_send(Cmd::Leave);
    }
    /// Leave the room and wait until the leave is over: acked on the socket,
    /// or sent by `POST /v1/leave` when no ack came within ~300 ms or the
    /// socket was down. Bounded: returns within about 500 ms (`LEAVE_MAX_MS`)
    /// whatever the network does. `true` when the edge is known to have it.
    pub fn leave_wait(&self) -> bool {
        let (tx, rx) = async_channel::bounded(1);
        if self.cmd.try_send(Cmd::LeaveWait(tx)).is_err() {
            return false;
        }
        let deadline = Duration::from_millis(LEAVE_MAX_MS as u64 + 150);
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        self._rt.spawn(async move {
            let r = tokio::time::timeout(deadline, rx.recv()).await;
            let _ = done_tx.send(matches!(r, Ok(Ok(true))));
        });
        done_rx
            .recv_timeout(deadline + Duration::from_millis(50))
            .unwrap_or(false)
    }
    /// Host only: change the room, e.g. `{"joinable": false}` or `{"away_grace_ms": 60000}`.
    pub fn update(&self, patch: Value) {
        let _ = self.cmd.try_send(Cmd::Update(patch));
    }
    pub fn kick(&self, mid: u16) {
        let _ = self.cmd.try_send(Cmd::Kick(mid));
    }
    /// Send to a member (`crate::core::BROADCAST` for everyone).
    pub fn send(&self, to: u16, reliable: bool, bytes: Vec<u8>) {
        let _ = self.cmd.try_send(Cmd::Send {
            to,
            reliable,
            bytes,
        });
    }
    /// The app is going to the background: hold this engine's seat for the
    /// room's `away_grace_ms` (default 30 s). The edge answers with
    /// `Event::AwayHeld` (or `Failed`; `not_enabled` without `Config::away`).
    /// See `core::Core::away`.
    pub fn away(&self) -> u32 {
        let (tx, rx) = async_channel::bounded(1);
        let _ = self.cmd.try_send(Cmd::Away(tx));
        rx.recv_blocking().unwrap_or(0)
    }
    /// Back in the foreground on a socket that never dropped (a reconnect is
    /// back on its own). See `core::Core::back`.
    pub fn back(&self) -> u32 {
        let (tx, rx) = async_channel::bounded(1);
        let _ = self.cmd.try_send(Cmd::Back(tx));
        rx.recv_blocking().unwrap_or(0)
    }
    /// Sign in on the live connection without reconnecting: attach or renew a
    /// player token, or `None` to sign out. The reply is `Event::Authed` or
    /// `Event::AuthFailed`; once accepted, every later hello (reconnects too)
    /// sends this token. See `core::Core::auth`.
    pub fn auth(&self, token: Option<String>) -> u32 {
        let (tx, rx) = async_channel::bounded(1);
        let _ = self.cmd.try_send(Cmd::Auth { token, reply: tx });
        rx.recv_blocking().unwrap_or(0)
    }
    pub fn report(&self, metrics: Value) {
        let _ = self.cmd.try_send(Cmd::Report(metrics));
    }
    /// Test hook (probes, failover drills): silently drop every datagram on
    /// `path`, both ways, until called again with `on: false`. See
    /// `core::Core::blackhole`.
    pub fn blackhole(&self, path: PathId, on: bool) {
        let _ = self.cmd.try_send(Cmd::Blackhole(path, on));
    }
    /// Link state per member (path in use, RTT per path).
    pub fn stats(&self) -> Value {
        let (tx, rx) = async_channel::bounded(1);
        let _ = self.cmd.try_send(Cmd::Stats(tx));
        rx.recv_blocking().unwrap_or(Value::Null)
    }
}

impl Drop for Engine {
    /// Leaves the room (so others see it at once, not after the seat grace)
    /// and gives the actor up to ~500 ms to make sure of it (the ack, else
    /// `POST /v1/leave`) before the runtime stops.
    fn drop(&mut self) {
        let _ = self.cmd.try_send(Cmd::Shutdown);
        if let Ok(done) = self.done.lock() {
            let _ = done.recv_timeout(Duration::from_millis(LEAVE_MAX_MS as u64 + 150));
        }
    }
}

fn trace() -> bool {
    std::env::var_os("PARTII_TRACE").is_some()
}

fn t_ms() -> u128 {
    static T0: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    T0.get_or_init(Instant::now).elapsed().as_millis()
}

struct PcHandle {
    gen: u32,
    signals: async_channel::Sender<Value>,
    data: async_channel::Sender<Vec<u8>>,
}

async fn actor(
    cfg: Config,
    cmds: async_channel::Receiver<Cmd>,
    events: async_channel::Sender<Event>,
) {
    let start = Instant::now();
    let now = || start.elapsed().as_secs_f64() * 1000.0;
    let mut core = Core::new(cfg);
    let (io_tx, io_rx) = async_channel::unbounded::<Io>();
    let mut sock_out: Option<SockOut> = None;
    let mut sock_epoch = 0u64;
    let mut pcs: HashMap<(u16, PathId), PcHandle> = HashMap::new();
    let mut tick = tokio::time::interval(Duration::from_millis(TICK_MS as u64));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    // Shutting down: when to stop at the latest (a leave on its way ends
    // well before; LEAVE_MAX_MS).
    let mut quitting: Option<Instant> = None;
    let mut leave_waiters: Vec<async_channel::Sender<bool>> = Vec::new();
    let mut shutdown = false;
    loop {
        // Biased: commands, then inbound data, then the timer. After a
        // freeze (a backgrounded app) the socket holds frames that must be
        // read before the keepalive check decides the socket is dead.
        tokio::select! {
            biased;
            c = cmds.recv() => match c {
                Ok(Cmd::Create { game, kind, name, meta, settings, reply }) => { let _ = reply.try_send(core.create_with(&game, &kind, &name, meta, settings)); }
                Ok(Cmd::Join { code, kind, name, meta, settings, reply }) => { let _ = reply.try_send(core.join_with(&code, &kind, &name, meta, settings)); }
                Ok(Cmd::Leave) => { core.leave(); }
                Ok(Cmd::LeaveWait(reply)) => { core.leave(); leave_waiters.push(reply); }
                Ok(Cmd::Update(p)) => { core.update(p); }
                Ok(Cmd::Kick(m)) => { core.kick(m); }
                Ok(Cmd::MemberUpdate { name, meta, reply }) => { let _ = reply.try_send(core.member_update(name.as_deref(), meta)); }
                Ok(Cmd::Away(reply)) => { let _ = reply.try_send(core.away()); }
                Ok(Cmd::Back(reply)) => { let _ = reply.try_send(core.back()); }
                Ok(Cmd::Auth { token, reply }) => { let _ = reply.try_send(core.auth(token)); }
                Ok(Cmd::Send { to, reliable, bytes }) => {
                    // Take every send already waiting, then flush once:
                    // bundled frames cost the relay one request, not one each.
                    core.queue(to, reliable, &bytes);
                    let mut more = 0;
                    while more < 256 {
                        match cmds.try_recv() {
                            Ok(Cmd::Send { to, reliable, bytes }) => core.queue(to, reliable, &bytes),
                            Ok(other) => {
                                core.flush(now());
                                if !apply_other(&mut core, other, &mut leave_waiters) {
                                    // Shutdown behind the sends (a game quitting
                                    // mid-flood): it still leaves, below.
                                    shutdown = true;
                                    break;
                                }
                            }
                            Err(_) => break,
                        }
                        more += 1;
                    }
                    core.flush(now());
                }
                Ok(Cmd::Report(m)) => core.report(m),
                Ok(Cmd::Stats(reply)) => { let _ = reply.try_send(core.stats()); }
                Ok(Cmd::Blackhole(p, on)) => core.blackhole(p, on),
                Ok(Cmd::Shutdown) | Err(_) => {
                    if quitting.is_some() {
                        // The Engine is gone (Drop stopped waiting): stop now.
                        break;
                    }
                    shutdown = true;
                }
            },
            io = io_rx.recv() => {
                let Ok(io) = io else { break };
                let t = now();
                if trace() {
                    match &io {
                        Io::PcOpen { mid, path, gen } => eprintln!("[partii {}ms] pc open {mid}/{} g{gen}", t_ms(), path.name()),
                        Io::PcClosed { mid, path, gen } => eprintln!("[partii {}ms] pc closed {mid}/{} g{gen}", t_ms(), path.name()),
                        Io::PcSignal { mid, path, gen, signal } => eprintln!("[partii {}ms] pc signal out {mid}/{} g{gen} {}", t_ms(), path.name(), signal["type"]),
                        _ => {}
                    }
                }
                match io {
                    Io::SockOpen(e) if e == sock_epoch => core.on_socket_open(t),
                    Io::SockText(e, s) if e == sock_epoch => core.on_text(&s, t),
                    Io::SockBinary(e, b) if e == sock_epoch => core.on_binary(&b, t),
                    Io::SockClosed(e) if e == sock_epoch => { sock_out = None; core.on_socket_closed(t); }
                    Io::SockCloseCode(e, code) if e == sock_epoch => core.on_socket_close_code(code),
                    Io::LeavePosted(ok) => core.on_leave_posted(ok),
                    Io::PcSignal { mid, path, gen, signal } => core.on_pc_signal(mid, path, gen, signal),
                    Io::PcOpen { mid, path, gen } => core.on_pc_open(mid, path, gen, t),
                    Io::PcClosed { mid, path, gen } => core.on_pc_closed(mid, path, gen, t),
                    Io::PcData { mid, path, bytes } => core.on_pc_data(mid, path, &bytes, t),
                    Io::PcInfo { mid, path, gen, info } => core.on_pc_info(mid, path, gen, info),
                    _ => {}
                }
            }
            _ = tick.tick() => core.tick(now()),
        }
        if shutdown {
            shutdown = false;
            if quitting.is_none() {
                if core.room().is_none() && !core.leaving() {
                    break;
                }
                if core.room().is_some() {
                    core.leave();
                }
                if sock_out.is_none() && !core.leaving() {
                    break;
                }
                // Up to LEAVE_MAX_MS for a leave the edge acks (or the POST);
                // an older edge's goodbye needs only the socket writer's moment.
                let wait = if core.leaving() {
                    LEAVE_MAX_MS as u64 + 50
                } else {
                    150
                };
                quitting = Some(Instant::now() + Duration::from_millis(wait));
            }
        }
        for a in core.drain() {
            match a {
                Action::Connect { url, protocols } => {
                    sock_epoch += 1;
                    let (text_tx, text_rx) = async_channel::unbounded();
                    let (bulk_tx, bulk_rx) = async_channel::unbounded();
                    sock_out = Some(SockOut {
                        text: text_tx,
                        bulk: bulk_tx,
                    });
                    tokio::spawn(socket(
                        url,
                        protocols,
                        sock_epoch,
                        text_rx,
                        bulk_rx,
                        io_tx.clone(),
                    ));
                }
                Action::SendText(t) => {
                    if let Some(s) = &sock_out {
                        let _ = s.text.try_send(Message::text(t));
                    }
                }
                Action::SendBinary(b) => {
                    if let Some(s) = &sock_out {
                        let _ = s.bulk.try_send(Bulk::new(b));
                    }
                }
                Action::CreatePc {
                    mid,
                    path,
                    gen,
                    offerer,
                    ice,
                    relay_only,
                } => {
                    if trace() {
                        eprintln!("[partii {}ms] create pc {mid}/{} g{gen} offerer={offerer} relay_only={relay_only} ice={}", t_ms(), path.name(), ice.len());
                    }
                    let (sig_tx, sig_rx) = async_channel::unbounded();
                    let (data_tx, data_rx) = async_channel::unbounded();
                    pcs.insert(
                        (mid, path),
                        PcHandle {
                            gen,
                            signals: sig_tx,
                            data: data_tx,
                        },
                    );
                    tokio::spawn(peer(
                        mid,
                        path,
                        gen,
                        offerer,
                        ice,
                        relay_only,
                        sig_rx,
                        data_rx,
                        io_tx.clone(),
                    ));
                }
                Action::PcSignal {
                    mid,
                    path,
                    gen,
                    signal,
                } => {
                    if trace() {
                        eprintln!(
                            "[partii {}ms] pc signal in {mid}/{} g{gen} {} known={:?}",
                            t_ms(),
                            path.name(),
                            signal["type"],
                            pcs.get(&(mid, path)).map(|h| h.gen)
                        );
                    }
                    if let Some(h) = pcs.get(&(mid, path)).filter(|h| h.gen == gen) {
                        let _ = h.signals.try_send(signal);
                    }
                }
                Action::ClosePc { mid, path } => {
                    pcs.remove(&(mid, path)); // dropping the channels ends the task
                }
                Action::PcSend { mid, path, bytes } => {
                    if let Some(h) = pcs.get(&(mid, path)) {
                        let _ = h.data.try_send(bytes);
                    }
                }
                Action::Emit(e) => {
                    let _ = events.try_send(e);
                }
                Action::PostLeave { url, body } => {
                    let io = io_tx.clone();
                    tokio::spawn(async move {
                        let ok = post_leave(&url, &body).await;
                        let _ = io.send(Io::LeavePosted(ok)).await;
                    });
                }
            }
        }
        if !leave_waiters.is_empty() && !core.leaving() {
            let landed = core.leave_landed().unwrap_or(false);
            for w in leave_waiters.drain(..) {
                let _ = w.try_send(landed);
            }
        }
        if let Some(until) = quitting {
            if core.leaving() && Instant::now() < until {
                continue;
            }
            // Let the socket writer send the goodbye (and an ack-less edge's leave).
            if !core.leaving() && Instant::now() < until {
                tokio::time::sleep(
                    until
                        .saturating_duration_since(Instant::now())
                        .min(Duration::from_millis(150)),
                )
                .await;
            }
            break;
        }
    }
}

/// `POST /v1/leave` (PROTOCOL.md "Leaving"): plain HTTP/1.1 over TLS (or
/// TCP for `http://`), `text/plain` JSON body, `Connection: close`. True on
/// a 2xx. Bounded: gives up after 400 ms (the leave itself is over by
/// `LEAVE_MAX_MS`).
async fn post_leave(url: &str, body: &str) -> bool {
    tokio::time::timeout(Duration::from_millis(400), post_leave_inner(url, body))
        .await
        .unwrap_or(false)
}

async fn post_leave_inner(url: &str, body: &str) -> bool {
    use tokio::io::AsyncWriteExt;
    let (tls, rest) = if let Some(r) = url.strip_prefix("https://") {
        (true, r)
    } else if let Some(r) = url.strip_prefix("http://") {
        (false, r)
    } else {
        return false;
    };
    let (hostport, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    let (host, port) = match hostport.rsplit_once(':') {
        Some((h, p)) if p.parse::<u16>().is_ok() => (h, p.parse::<u16>().unwrap_or(443)),
        _ => (hostport, if tls { 443 } else { 80 }),
    };
    let req = format!(
        "POST {path} HTTP/1.1\r\nHost: {hostport}\r\nUser-Agent: partii-net\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let Ok(tcp) = tokio::net::TcpStream::connect((host, port)).await else {
        return false;
    };
    let _ = tcp.set_nodelay(true);
    let mut head = [0u8; 16];
    let n = if tls {
        let Ok(name) = tokio_rustls::rustls::pki_types::ServerName::try_from(host.to_string())
        else {
            return false;
        };
        let conn = tokio_rustls::TlsConnector::from(crate::turn_tls::tls_config());
        let Ok(mut s) = conn.connect(name, tcp).await else {
            return false;
        };
        if s.write_all(req.as_bytes()).await.is_err() {
            return false;
        }
        read_head(&mut s, &mut head).await
    } else {
        let mut s = tcp;
        if s.write_all(req.as_bytes()).await.is_err() {
            return false;
        }
        read_head(&mut s, &mut head).await
    };
    // "HTTP/1.1 200 ..."
    n >= 12 && head.starts_with(b"HTTP/1.") && head[9] == b'2'
}

/// Read up to `buf.len()` bytes of the response (its status line's start).
async fn read_head<S: tokio::io::AsyncRead + Unpin>(s: &mut S, buf: &mut [u8]) -> usize {
    use tokio::io::AsyncReadExt;
    let mut n = 0;
    while n < buf.len() {
        match s.read(&mut buf[n..]).await {
            Ok(0) | Err(_) => break,
            Ok(k) => n += k,
        }
    }
    n
}

/// A non-send command met while draining sends; false = shut down.
fn apply_other(
    core: &mut Core,
    c: Cmd,
    leave_waiters: &mut Vec<async_channel::Sender<bool>>,
) -> bool {
    match c {
        Cmd::Create {
            game,
            kind,
            name,
            meta,
            settings,
            reply,
        } => {
            let _ = reply.try_send(core.create_with(&game, &kind, &name, meta, settings));
        }
        Cmd::Join {
            code,
            kind,
            name,
            meta,
            settings,
            reply,
        } => {
            let _ = reply.try_send(core.join_with(&code, &kind, &name, meta, settings));
        }
        Cmd::Leave => {
            core.leave();
        }
        Cmd::LeaveWait(reply) => {
            core.leave();
            leave_waiters.push(reply);
        }
        Cmd::Update(p) => {
            core.update(p);
        }
        Cmd::Kick(m) => {
            core.kick(m);
        }
        Cmd::MemberUpdate { name, meta, reply } => {
            let _ = reply.try_send(core.member_update(name.as_deref(), meta));
        }
        Cmd::Away(reply) => {
            let _ = reply.try_send(core.away());
        }
        Cmd::Back(reply) => {
            let _ = reply.try_send(core.back());
        }
        Cmd::Auth { token, reply } => {
            let _ = reply.try_send(core.auth(token));
        }
        Cmd::Report(m) => core.report(m),
        Cmd::Stats(reply) => {
            let _ = reply.try_send(core.stats());
        }
        Cmd::Blackhole(p, on) => core.blackhole(p, on),
        Cmd::Send { .. } => {}
        Cmd::Shutdown => return false,
    }
    true
}

/// The session socket's two send queues. Text frames (pings, requests,
/// the leave) go ahead of relay bytes: under a relay flood bigger than the
/// link, one queue held a ping behind seconds of frames, the edge's pong came
/// late, and the engine gave the socket up as silent (`SOCK_DEAD_MS`, 2.5 s)
/// every few seconds, with any leave queued on it (sandii, staging,
/// 2026-12-03). A text frame now waits for at most the one frame being
/// written. Relay frames stay in order among themselves, as do text frames;
/// a text frame may now pass relay frames queued before it.
struct SockOut {
    text: async_channel::Sender<Message>,
    bulk: async_channel::Sender<Bulk>,
}

/// How long an unreliable relay frame may wait in the session socket's queue.
/// Past it the frame is dropped, not sent: a host flooding the relay faster
/// than its link would otherwise send every frame seconds late (and the edge
/// drop most of them anyway). Reliable frames always go; the ARQ needs them.
const RELAY_QUEUE_MS: u64 = 250;

/// A relay frame in the socket's queue: when it was queued, and whether it
/// may be dropped (`relay_frame_droppable`).
struct Bulk {
    at: Instant,
    droppable: bool,
    msg: Message,
}

impl Bulk {
    fn new(frame: Vec<u8>) -> Self {
        Bulk {
            at: Instant::now(),
            droppable: relay_frame_droppable(&frame),
            msg: Message::binary(frame),
        }
    }
}

/// Write queued frames to `sink` until a queue closes or a write fails:
/// every waiting text frame before the next relay frame. An unreliable relay
/// frame that has waited longer than `max_age` is dropped instead of sent
/// (`RELAY_QUEUE_MS`); the rest go in order.
async fn write_frames<S>(
    sink: &mut S,
    text: &async_channel::Receiver<Message>,
    bulk: &async_channel::Receiver<Bulk>,
    max_age: Duration,
) -> u64
where
    S: futures_util::Sink<Message> + Unpin,
{
    let mut dropped = 0u64;
    loop {
        let m = tokio::select! {
            biased;
            m = text.recv() => m,
            b = bulk.recv() => match b {
                Ok(b) if b.droppable && b.at.elapsed() > max_age => {
                    dropped += 1;
                    continue;
                }
                b => b.map(|b| b.msg),
            },
        };
        let Ok(m) = m else { break };
        if sink.send(m).await.is_err() {
            break;
        }
    }
    dropped
}

/// The upgrade request: the URL (no conn in it) plus `Sec-WebSocket-Protocol`
/// offering `protocols` (`partii.v1`, `partii.conn.<conn>`). tungstenite then
/// requires the answer to name one of them, as a browser does.
fn ws_request(
    url: &str,
    protocols: &[String],
) -> Result<
    tokio_tungstenite::tungstenite::handshake::client::Request,
    tokio_tungstenite::tungstenite::Error,
> {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    use tokio_tungstenite::tungstenite::http::HeaderValue;
    let mut req = url.into_client_request()?;
    if !protocols.is_empty() {
        let v = HeaderValue::from_str(&protocols.join(", "))?;
        req.headers_mut().insert("Sec-WebSocket-Protocol", v);
    }
    Ok(req)
}

async fn socket(
    url: String,
    protocols: Vec<String>,
    epoch: u64,
    text: async_channel::Receiver<Message>,
    bulk: async_channel::Receiver<Bulk>,
    io: async_channel::Sender<Io>,
) {
    let Ok(req) = ws_request(&url, &protocols) else {
        let _ = io.send(Io::SockClosed(epoch)).await;
        return;
    };
    let conn = tokio::time::timeout(
        Duration::from_secs(10),
        // No Nagle: relay frames are small and latency-bound; Nagle held
        // each behind the previous one's ACK (delayed ACKs: up to ~40 ms).
        tokio_tungstenite::connect_async_with_config(req, None, true),
    )
    .await;
    let Ok(Ok((ws, _))) = conn else {
        let _ = io.send(Io::SockClosed(epoch)).await;
        return;
    };
    let (mut sink, mut stream) = ws.split();
    let _ = io.send(Io::SockOpen(epoch)).await;
    let writer = async {
        let dropped =
            write_frames(&mut sink, &text, &bulk, Duration::from_millis(RELAY_QUEUE_MS)).await;
        if dropped > 0 && trace() {
            eprintln!("[partii {}ms] socket dropped {dropped} stale unreliable relay frames", t_ms());
        }
        let _ = sink.close().await;
    };
    let reader = async {
        while let Some(Ok(m)) = stream.next().await {
            let sent = match m {
                Message::Text(t) => io.send(Io::SockText(epoch, t.to_string())).await,
                Message::Binary(b) => io.send(Io::SockBinary(epoch, b.to_vec())).await,
                Message::Close(f) => {
                    if let Some(f) = f {
                        let _ = io.send(Io::SockCloseCode(epoch, u16::from(f.code))).await;
                    }
                    break;
                }
                _ => Ok(()),
            };
            if sent.is_err() {
                break;
            }
        }
    };
    tokio::select! { _ = writer => {}, _ = reader => {} }
    let _ = io.send(Io::SockClosed(epoch)).await;
}

enum PcEv {
    Ice(RTCIceCandidateInit),
    State(RTCPeerConnectionState),
    Channel(Arc<dyn DataChannel>),
}

struct Handler(async_channel::Sender<PcEv>);

#[async_trait::async_trait]
impl PeerConnectionEventHandler for Handler {
    async fn on_ice_candidate(&self, event: RTCPeerConnectionIceEvent) {
        if let Ok(c) = event.candidate.to_json() {
            let _ = self.0.try_send(PcEv::Ice(c));
        }
    }
    async fn on_connection_state_change(&self, state: RTCPeerConnectionState) {
        let _ = self.0.try_send(PcEv::State(state));
    }
    async fn on_data_channel(&self, dc: Arc<dyn DataChannel>) {
        let _ = self.0.try_send(PcEv::Channel(dc));
    }
}

#[allow(clippy::too_many_arguments)]
async fn peer(
    mid: u16,
    path: PathId,
    gen: u32,
    offerer: bool,
    ice: Vec<IceServer>,
    relay_only: bool,
    signals: async_channel::Receiver<Value>,
    data: async_channel::Receiver<Vec<u8>>,
    io: async_channel::Sender<Io>,
) {
    let closed = |io: &async_channel::Sender<Io>| {
        let _ = io.try_send(Io::PcClosed { mid, path, gen });
    };
    let mut servers: Vec<RTCIceServer> = ice
        .iter()
        .map(|s| RTCIceServer {
            urls: s.urls.clone(),
            username: s.username.clone().unwrap_or_default(),
            credential: s.credential.clone().unwrap_or_default(),
        })
        .collect();
    // webrtc-rs relays over UDP only: give the TURN path a TLS bridge to the
    // server's `turns:` URL on 443 too (crate::turn_tls), so it still opens
    // where UDP is blocked. ICE takes whichever relay answers first.
    let mut bridges = Vec::new();
    if relay_only {
        for s in &ice {
            let tls443 = s
                .urls
                .iter()
                .find(|u| {
                    u.starts_with("turns:")
                        && crate::turn_tls::parse_turns(u).is_some_and(|(_, p)| p == 443)
                })
                .or_else(|| s.urls.iter().find(|u| u.starts_with("turns:")));
            if let Some(u) = tls443 {
                if let Some(b) = crate::turn_tls::start(u).await {
                    servers.push(RTCIceServer {
                        urls: vec![b.url.clone()],
                        username: s.username.clone().unwrap_or_default(),
                        credential: s.credential.clone().unwrap_or_default(),
                    });
                    bridges.push(b);
                }
            }
        }
    }
    let policy = if relay_only {
        RTCIceTransportPolicy::Relay
    } else {
        RTCIceTransportPolicy::All
    };
    let config = RTCConfigurationBuilder::new()
        .with_ice_servers(servers)
        .with_ice_transport_policy(policy)
        .build();
    let (ev_tx, ev_rx) = async_channel::unbounded();
    // Each connection has one job (relay-only, or never-relay), so there is
    // nothing better to wait for: accept the first working pair at once.
    // Health is the link's call (pings), so ICE's own timers stay short.
    let settings = SettingEngineBuilder::default()
        .with_host_acceptance_min_wait(Some(Duration::ZERO))
        .with_srflx_acceptance_min_wait(Some(Duration::ZERO))
        .with_prflx_acceptance_min_wait(Some(Duration::ZERO))
        .with_relay_acceptance_min_wait(Some(Duration::ZERO))
        .with_ice_timeouts(
            Some(Duration::from_secs(3)),
            Some(Duration::from_secs(8)),
            Some(Duration::from_secs(1)),
        )
        // Check pairs every 50 ms (not 200) so a lost check costs little.
        .with_ice_connection_attempts(Some(Duration::from_millis(50)), Some(24))
        .build();
    let pc = match PeerConnectionBuilder::new()
        .with_configuration(config)
        .with_setting_engine(settings)
        .with_handler(Arc::new(Handler(ev_tx)))
        .with_udp_addrs(vec!["0.0.0.0:0".to_string()])
        .with_data_channel_send_buffer_limit(256 * 1024)
        .build()
        .await
    {
        Ok(pc) => pc,
        Err(e) => {
            log::warn!("partii {mid}/{}: peer connection: {e}", path.name());
            return closed(&io);
        }
    };
    let signal = |v: Value| {
        let _ = io.try_send(Io::PcSignal {
            mid,
            path,
            gen,
            signal: v,
        });
    };
    let (dc_tx, dc_rx) = async_channel::unbounded::<Option<DataChannelEvent>>();
    let pump = |dc: Arc<dyn DataChannel>, tx: async_channel::Sender<Option<DataChannelEvent>>| {
        tokio::spawn(async move {
            while let Some(ev) = dc.poll().await {
                if tx.send(Some(ev)).await.is_err() {
                    return;
                }
            }
            let _ = tx.send(None).await;
        });
    };
    let mut channel: Option<Arc<dyn DataChannel>> = None;
    if offerer {
        let init = RTCDataChannelInit {
            ordered: false,
            max_retransmits: Some(0),
            ..Default::default()
        };
        match pc.create_data_channel("d", Some(init)).await {
            Ok(dc) => {
                pump(dc.clone(), dc_tx.clone());
                channel = Some(dc);
            }
            Err(e) => {
                log::warn!("partii {mid}/{}: data channel: {e}", path.name());
                return closed(&io);
            }
        }
        match pc.create_offer(None).await {
            Ok(offer) => {
                let sdp = offer.sdp.clone();
                if pc.set_local_description(offer).await.is_err() {
                    return closed(&io);
                }
                signal(json!({"type": "offer", "sdp": sdp}));
            }
            Err(_) => return closed(&io),
        }
    }
    let mut have_remote = false;
    let mut pending: Vec<RTCIceCandidateInit> = Vec::new();
    let mut open = false;
    let mut unhealthy_since: Option<Instant> = None;
    let mut check = tokio::time::interval(Duration::from_millis(500));
    loop {
        tokio::select! {
            s = signals.recv() => {
                let Ok(s) = s else { break };
                match s["type"].as_str() {
                    Some("offer") if !offerer => {
                        let Some(sdp) = s["sdp"].as_str() else { continue };
                        let Ok(desc) = RTCSessionDescription::offer(sdp.to_string()) else { continue };
                        if pc.set_remote_description(desc).await.is_err() { break; }
                        have_remote = true;
                        for c in pending.drain(..) { let _ = pc.add_ice_candidate(c).await; }
                        let Ok(answer) = pc.create_answer(None).await else { break };
                        let sdp = answer.sdp.clone();
                        if pc.set_local_description(answer).await.is_err() { break; }
                        signal(json!({"type": "answer", "sdp": sdp}));
                    }
                    Some("answer") if offerer => {
                        let Some(sdp) = s["sdp"].as_str() else { continue };
                        let Ok(desc) = RTCSessionDescription::answer(sdp.to_string()) else { continue };
                        if pc.set_remote_description(desc).await.is_err() { break; }
                        have_remote = true;
                        for c in pending.drain(..) { let _ = pc.add_ice_candidate(c).await; }
                    }
                    Some("cand") => {
                        let Ok(c) = serde_json::from_value::<RTCIceCandidateInit>(s["cand"].clone()) else { continue };
                        if c.candidate.is_empty() { continue; }
                        if have_remote { let _ = pc.add_ice_candidate(c).await; } else { pending.push(c); }
                    }
                    _ => {}
                }
            }
            d = data.recv() => {
                let Ok(d) = d else { break };
                if let Some(dc) = &channel {
                    let _ = dc.try_send(BytesMut::from(&d[..])).await;
                }
            }
            e = ev_rx.recv() => match e {
                Ok(PcEv::Ice(c)) => signal(json!({"type": "cand", "cand": {
                    "candidate": c.candidate, "sdpMid": c.sdp_mid, "sdpMLineIndex": c.sdp_mline_index, "usernameFragment": c.username_fragment
                }})),
                Ok(PcEv::State(st)) => match st {
                    RTCPeerConnectionState::Connected => unhealthy_since = None,
                    RTCPeerConnectionState::Disconnected => { unhealthy_since.get_or_insert_with(Instant::now); }
                    RTCPeerConnectionState::Failed | RTCPeerConnectionState::Closed => break,
                    _ => {}
                },
                Ok(PcEv::Channel(dc)) => {
                    // A channel the other side made arrives already open.
                    pump(dc.clone(), dc_tx.clone());
                    channel = Some(dc);
                    if !open {
                        open = true;
                        let _ = io.try_send(Io::PcOpen { mid, path, gen });
                        report_ice(&pc, mid, path, gen, &io).await;
                    }
                }
                Err(_) => break,
            },
            ev = dc_rx.recv() => match ev {
                Ok(Some(DataChannelEvent::OnOpen)) => {
                    if !open {
                        open = true;
                        let _ = io.try_send(Io::PcOpen { mid, path, gen });
                        report_ice(&pc, mid, path, gen, &io).await;
                    }
                }
                Ok(Some(DataChannelEvent::OnMessage(m))) => {
                    let _ = io.try_send(Io::PcData { mid, path, bytes: m.data.to_vec() });
                }
                Ok(Some(DataChannelEvent::OnClose)) | Ok(None) => if open { break },
                _ => {}
            },
            _ = check.tick() => {
                // A path that stays "disconnected" is dead; the link has
                // already moved off it (it stopped answering pings).
                if unhealthy_since.is_some_and(|t| t.elapsed() > Duration::from_secs(5)) { break; }
            }
        }
    }
    let _ = pc.close().await;
    drop(bridges);
    closed(&io);
}

/// Tell the core which candidate pair an open connection selected (types,
/// protocols, the TURN server's transport) so `stats` can show it.
async fn report_ice<P: PeerConnection + ?Sized>(
    pc: &P,
    mid: u16,
    path: PathId,
    gen: u32,
    io: &async_channel::Sender<Io>,
) {
    let report = pc.get_stats(Instant::now(), StatsSelector::None).await;
    let _ = io.try_send(Io::PcInfo {
        mid,
        path,
        gen,
        info: selected_pair(&report),
    });
}

fn selected_pair(report: &RTCStatsReport) -> Value {
    let selected: Option<String> = report.iter().find_map(|e| match e {
        RTCStatsReportEntry::Transport(t) if !t.selected_candidate_pair_id.is_empty() => {
            Some(t.selected_candidate_pair_id.clone())
        }
        _ => None,
    });
    let pair = report.iter().find_map(|e| match e {
        RTCStatsReportEntry::IceCandidatePair(p)
            if selected
                .as_deref()
                .map_or(p.nominated, |id| p.stats.id == id) =>
        {
            Some(p)
        }
        _ => None,
    });
    let Some(pair) = pair else {
        return json!({"selected": null});
    };
    let cand = |id: &str| -> Value {
        report
            .get(id)
            .and_then(|e| match e {
                RTCStatsReportEntry::LocalCandidate(c) | RTCStatsReportEntry::RemoteCandidate(c) => Some(json!({
                    "type": serde_json::to_value(&c.candidate_type).unwrap_or(Value::Null),
                    "protocol": c.protocol,
                    "relay_protocol": serde_json::to_value(&c.relay_protocol).unwrap_or(Value::Null),
                    "url": c.url,
                    // A relay reached through crate::turn_tls (TURN over TLS 443).
                    "tls_bridge": c.url.contains("127.0.0.1"),
                })),
                _ => None,
            })
            .unwrap_or(Value::Null)
    };
    json!({
        "selected": true,
        "local": cand(&pair.local_candidate_id),
        "remote": cand(&pair.remote_candidate_id),
    })
}

#[cfg(test)]
mod tests {
    use super::{post_leave, socket, write_frames, Bulk, Io};
    use std::time::{Duration, Instant};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio_tungstenite::tungstenite::Message;

    /// A one-shot HTTP server on 127.0.0.1: answers `status` (or never, for
    /// None) and hands back the request it read.
    async fn server(status: Option<&'static str>) -> (String, tokio::task::JoinHandle<String>) {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/v1/leave", l.local_addr().unwrap());
        let task = tokio::spawn(async move {
            let (mut s, _) = l.accept().await.unwrap();
            let mut buf = vec![0u8; 4096];
            let mut n = 0;
            loop {
                let k = s.read(&mut buf[n..]).await.unwrap_or(0);
                n += k;
                let text = String::from_utf8_lossy(&buf[..n]).to_string();
                if k == 0 || text.contains("\r\n\r\n{") && text.ends_with('}') {
                    break;
                }
            }
            let req = String::from_utf8_lossy(&buf[..n]).to_string();
            match status {
                Some(st) => {
                    let body = "{}";
                    let _ = s
                        .write_all(
                            format!(
                                "HTTP/1.1 {st}\r\nContent-Length: {}\r\n\r\n{body}",
                                body.len()
                            )
                            .as_bytes(),
                        )
                        .await;
                }
                None => tokio::time::sleep(Duration::from_secs(5)).await,
            }
            req
        });
        (url, task)
    }

    fn rt() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
    }

    /// A one-shot WebSocket server on 127.0.0.1: hands back the upgrade's path
    /// and its Sec-WebSocket-Protocol, and answers `partii.v1` when `answer`.
    async fn ws_server(answer: bool) -> (String, tokio::sync::oneshot::Receiver<(String, String)>) {
        use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}/v1/connect", l.local_addr().unwrap());
        let (tx, rx) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            let (s, _) = l.accept().await.unwrap();
            let cb = move |req: &Request, mut res: Response| {
                let offered = req
                    .headers()
                    .get("sec-websocket-protocol")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("")
                    .to_string();
                let _ = tx.send((req.uri().to_string(), offered));
                if answer {
                    res.headers_mut()
                        .insert("sec-websocket-protocol", "partii.v1".parse().unwrap());
                }
                Ok(res)
            };
            if let Ok(mut ws) = tokio_tungstenite::accept_hdr_async(s, cb).await {
                use futures_util::StreamExt;
                while let Some(Ok(_)) = ws.next().await {}
            }
        });
        (url, rx)
    }

    async fn open(url: String, answer_wait: Duration) -> Option<Io> {
        let conn = "cccccccccccccccccccc";
        let protocols = vec![
            "partii.v1".to_string(),
            format!("partii.conn.{conn}"),
        ];
        let (_text_tx, text_rx) = async_channel::unbounded();
        let (_bulk_tx, bulk_rx) = async_channel::unbounded();
        let (io_tx, io_rx) = async_channel::unbounded();
        tokio::spawn(socket(url, protocols, 7, text_rx, bulk_rx, io_tx));
        let got = tokio::time::timeout(answer_wait, io_rx.recv()).await;
        got.ok().and_then(|r| r.ok())
    }

    #[test]
    fn the_socket_offers_the_conn_as_a_subprotocol_never_in_the_url() {
        rt().block_on(async {
            let (url, seen) = ws_server(true).await;
            let first = open(url, Duration::from_secs(5)).await;
            assert!(matches!(first, Some(Io::SockOpen(7))), "socket did not open");
            let (path, offered) = seen.await.unwrap();
            assert_eq!(path, "/v1/connect");
            assert!(!path.contains('?') && !path.contains("cccc"), "conn in the URL: {path}");
            assert_eq!(offered, "partii.v1, partii.conn.cccccccccccccccccccc");
        });
    }

    #[test]
    fn an_edge_that_names_no_subprotocol_is_a_failed_connect() {
        // An edge from before the subprotocol: the handshake fails as it would in
        // a browser, so the edge half ships first (docs/PROTOCOL.md "Connecting").
        rt().block_on(async {
            let (url, _seen) = ws_server(false).await;
            let first = open(url, Duration::from_secs(5)).await;
            assert!(matches!(first, Some(Io::SockClosed(7))), "expected a failed connect");
        });
    }

    #[test]
    fn post_leave_sends_the_leave_and_reads_a_2xx() {
        rt().block_on(async {
            let (url, task) = server(Some("200 OK")).await;
            let body = r#"{"conn":"cccccccccccccccccccc","key":"pk","code":"ABCDE"}"#;
            assert!(post_leave(&url, body).await);
            let req = task.await.unwrap();
            assert!(req.starts_with("POST /v1/leave HTTP/1.1\r\n"), "{req}");
            assert!(req.contains("Content-Type: text/plain\r\n"));
            assert!(req.contains(&format!("Content-Length: {}\r\n", body.len())));
            assert!(req.ends_with(body));
        });
    }

    #[test]
    fn post_leave_is_false_on_an_error_status_or_no_server() {
        rt().block_on(async {
            let (url, task) = server(Some("401 Unauthorized")).await;
            assert!(!post_leave(&url, "{}").await);
            let _ = task.await;
            // Nothing listening there now.
            assert!(!post_leave(&url, "{}").await);
            assert!(!post_leave("ftp://x/v1/leave", "{}").await);
        });
    }

    #[test]
    fn post_leave_gives_up_inside_the_leave_bound() {
        rt().block_on(async {
            let (url, _task) = server(None).await;
            let t0 = Instant::now();
            assert!(!post_leave(&url, "{}").await);
            let took = t0.elapsed();
            assert!(
                took < Duration::from_millis(crate::core::LEAVE_MAX_MS as u64),
                "{took:?}"
            );
        });
    }

    /// A link that writes one frame per `per` (sandii's flood: ~1100 relay
    /// frames a second against a slower link), recording when each went.
    fn slow_link(
        per: Duration,
        log: std::sync::Arc<std::sync::Mutex<Vec<(Instant, bool)>>>,
    ) -> impl futures_util::Sink<Message, Error = ()> + Unpin {
        Box::pin(futures_util::sink::unfold((), move |(), m: Message| {
            let log = log.clone();
            async move {
                tokio::time::sleep(per).await;
                log.lock().unwrap().push((Instant::now(), m.is_text()));
                Ok::<(), ()>(())
            }
        }))
    }

    #[test]
    fn a_ping_never_waits_behind_a_relay_flood() {
        rt().block_on(async {
            let (text_tx, text_rx) = async_channel::unbounded();
            let (bulk_tx, bulk_rx) = async_channel::unbounded();
            // Four seconds of relay frames already queued on a 1 ms-a-frame link:
            // in one queue the ping would wait them all out, past SOCK_DEAD_MS.
            for _ in 0..4_000 {
                bulk_tx.try_send(Bulk::new(vec![0u8; 800])).unwrap();
            }
            let log = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            let mut sink = slow_link(Duration::from_millis(1), log.clone());
            let writer = tokio::spawn(async move {
                write_frames(&mut sink, &text_rx, &bulk_rx, Duration::from_secs(60)).await;
            });
            tokio::time::sleep(Duration::from_millis(50)).await;
            let asked = Instant::now();
            text_tx.try_send(Message::text("ping")).unwrap();
            // The edge answers a ping as soon as it reads it; the engine needs that
            // pong inside SOCK_DEAD_MS. The ping goes after at most the frame in flight.
            let sent = loop {
                if let Some((t, _)) = log.lock().unwrap().iter().find(|(_, text)| *text) {
                    break *t;
                }
                assert!(
                    asked.elapsed() < Duration::from_millis(2_500),
                    "ping still queued behind the flood"
                );
                tokio::time::sleep(Duration::from_millis(2)).await;
            };
            let waited = sent.duration_since(asked);
            assert!(
                waited < Duration::from_millis(100),
                "ping waited {waited:?}"
            );
            let before = log
                .lock()
                .unwrap()
                .iter()
                .filter(|(t, text)| !*text && *t < sent)
                .count();
            assert!(
                before < 4_000 / 10,
                "the relay backlog was mostly still queued when the ping went ({before} sent)"
            );
            drop(text_tx);
            drop(bulk_tx);
            writer.abort();
        });
    }

    #[test]
    fn frames_of_one_kind_stay_in_order() {
        rt().block_on(async {
            let (text_tx, text_rx) = async_channel::unbounded();
            let (bulk_tx, bulk_rx) = async_channel::unbounded();
            for i in 0..50u8 {
                bulk_tx.try_send(Bulk::new(vec![i])).unwrap();
                if i % 10 == 0 {
                    text_tx.try_send(Message::text(format!("{i}"))).unwrap();
                }
            }
            drop(text_tx);
            drop(bulk_tx);
            let got = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            let g = got.clone();
            let mut sink = Box::pin(futures_util::sink::unfold((), move |(), m: Message| {
                let g = g.clone();
                async move {
                    g.lock().unwrap().push(m);
                    Ok::<(), ()>(())
                }
            }));
            write_frames(&mut sink, &text_rx, &bulk_rx, Duration::from_secs(60)).await;
            let got = got.lock().unwrap();
            let texts: Vec<String> = got
                .iter()
                .filter(|m| m.is_text())
                .map(|m| m.to_text().unwrap().to_string())
                .collect();
            assert_eq!(texts, vec!["0", "10", "20", "30", "40"]);
            // The queues close together (the socket is going): whatever text was
            // waiting went first; relay frames written are in order.
            let bins: Vec<u8> = got
                .iter()
                .filter(|m| m.is_binary())
                .map(|m| m.clone().into_data()[0])
                .collect();
            assert!(bins.windows(2).all(|w| w[0] < w[1]), "{bins:?}");
        });
    }

    /// A relay frame to member 2: `UNREL` (droppable) or `REL` (reliable data),
    /// tagged with `i` so the test can tell them apart.
    fn relay(reliable: bool, i: u16) -> Vec<u8> {
        let mut f = vec![crate::core::RELAY_FRAME, 0, 2];
        f.push(if reliable { 0x30 } else { 0x20 });
        f.extend_from_slice(&i.to_be_bytes());
        f
    }

    #[test]
    fn only_reliable_and_ping_frames_are_never_dropped() {
        use crate::core::relay_frame_droppable;
        assert!(relay_frame_droppable(&relay(false, 1)));
        assert!(!relay_frame_droppable(&relay(true, 1)));
        // ack, ping, pong
        for tag in [0x31u8, 0x10, 0x11] {
            assert!(!relay_frame_droppable(&[crate::core::RELAY_FRAME, 0, 2, tag, 0]));
        }
        // A bundle is droppable only when every datagram is UNREL.
        let bundle = |tags: &[u8]| {
            let mut f = vec![crate::core::RELAY_BUNDLE, 0, 2, tags.len() as u8];
            for t in tags {
                f.extend_from_slice(&2u16.to_le_bytes());
                f.extend_from_slice(&[*t, 9]);
            }
            f
        };
        assert!(relay_frame_droppable(&bundle(&[0x20, 0x20])));
        assert!(!relay_frame_droppable(&bundle(&[0x20, 0x30])));
        assert!(!relay_frame_droppable(&[]));
        assert!(!relay_frame_droppable(&[crate::core::RELAY_FRAME, 0, 2]));
    }

    #[test]
    fn a_relay_flood_on_a_slow_link_sends_unreliable_frames_at_most_250_ms_late() {
        rt().block_on(async {
            let (text_tx, text_rx) = async_channel::unbounded::<Message>();
            let (bulk_tx, bulk_rx) = async_channel::unbounded();
            // 2 s of frames (1100 a second, one reliable in ten) on a link that
            // writes one every 2 ms: about twice what it can carry.
            let log = std::sync::Arc::new(std::sync::Mutex::new(Vec::<(Instant, u16, bool)>::new()));
            let l = log.clone();
            let mut sink = Box::pin(futures_util::sink::unfold((), move |(), m: Message| {
                let l = l.clone();
                async move {
                    tokio::time::sleep(Duration::from_millis(2)).await;
                    let d = m.into_data();
                    l.lock().unwrap().push((Instant::now(), u16::from_be_bytes([d[4], d[5]]), d[3] == 0x30));
                    Ok::<(), ()>(())
                }
            }));
            let writer = tokio::spawn(async move {
                write_frames(&mut sink, &text_rx, &bulk_rx, Duration::from_millis(250)).await
            });
            let mut queued = Vec::new();
            let start = Instant::now();
            for i in 0..2_200u16 {
                let reliable = i % 10 == 0;
                queued.push((Instant::now(), reliable));
                bulk_tx.try_send(Bulk::new(relay(reliable, i))).unwrap();
                let due = start + Duration::from_micros(909 * (i as u64 + 1));
                tokio::time::sleep_until(due.into()).await;
            }
            // The writer drains the relay queue, then ends on its close (a closed
            // text queue would end it at once, with frames still queued).
            drop(bulk_tx);
            let dropped = writer.await.unwrap();
            drop(text_tx);
            let log = log.lock().unwrap();
            assert!(dropped > 0, "nothing dropped on a link half as fast as the flood");
            assert_eq!(log.len() as u64 + dropped, 2_200);
            // Every reliable frame went, in order with the rest.
            let rel: Vec<u16> = log.iter().filter(|e| e.2).map(|e| e.1).collect();
            assert_eq!(rel, (0..2_200u16).step_by(10).collect::<Vec<_>>());
            assert!(log.windows(2).all(|w| w[0].1 < w[1].1), "out of order");
            // No unreliable frame left later than the cap plus the write in flight
            // (and some slack for a loaded host).
            let worst = log
                .iter()
                .filter(|e| !e.2)
                .map(|e| e.0.duration_since(queued[e.1 as usize].0))
                .max()
                .unwrap();
            assert!(worst < Duration::from_millis(250 + 100), "an unreliable frame went {worst:?} late");
        });
    }
}
