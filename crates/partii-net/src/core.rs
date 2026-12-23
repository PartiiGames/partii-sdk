//! The engine core: session protocol, room state, one `Link` per member, and
//! the WebRTC lifecycle for each link's `turn` and `direct` paths. It does no
//! I/O. Drivers (native: tokio + tungstenite + webrtc-rs; web: web-sys)
//! feed it what happened and carry out the `Action`s it returns.

use crate::link::{Link, LinkEvent, PathId, ACK, REL, UNREL};
use crate::netstats::{self, CandType, LinkStats, NET_STATS_CAP};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};

/// How often the driver should call `tick` (ms).
pub const TICK_MS: f64 = 10.0;
/// Keepalive: send "ping" when the socket has been quiet this long…
const SOCK_PING_MS: f64 = 1000.0;
/// …and give the socket up when nothing has arrived for this long (a phone
/// that changed networks leaves a socket that never errors).
const SOCK_DEAD_MS: f64 = 2500.0;
/// …and give up a socket that has not opened (or failed) by this long after
/// `Connect`. Browsers can leave a WebSocket in CONNECTING for minutes with no
/// open or close (seen on staging: 118 s after an edge 1013 close), and the
/// engine then never retries. A healthy handshake (DNS + TCP + TLS + upgrade)
/// takes well under 2 s even on slow mobile networks; 5 s leaves room for
/// those, is 2x `SOCK_DEAD_MS`, and gives up before the native driver's own
/// 10 s connect timeout would.
const SOCK_CONNECT_TIMEOUT_MS: f64 = 5_000.0;
const RECONNECT_BACKOFF_MS: [f64; 6] = [0.0, 250.0, 500.0, 1000.0, 2000.0, 4000.0];
/// Each wait in `RECONNECT_BACKOFF_MS` is stretched by up to this fraction at
/// random, so engines dropped together (an edge object refused, a network
/// blip) don't come back in lockstep: a 1000 ms step is 1000-1500 ms.
const RECONNECT_JITTER: f64 = 0.5;
/// A socket only counts as up (the backoff starts over) once it has stayed up
/// this long after its welcome. One that drops sooner was a failed connect:
/// the edge object behind it may be overloaded (staging 2026-12-05: a
/// session object closed its socket with 1013 and then refused reconnects
/// with "Too many requests queued"), and reconnecting at once every time it
/// welcomes and drops again only adds to its queue.
pub const SOCK_STABLE_MS: f64 = 3_000.0;
/// WebSocket close code "try again later" (Cloudflare: "Service overloaded;
/// retry later"): always a failed connect, however long the socket was up.
pub const CLOSE_TRY_AGAIN_LATER: u16 = 1013;
const PC_RETRY_MS: [f64; 5] = [1000.0, 2000.0, 4000.0, 8000.0, 10000.0];
/// A WebRTC path that keeps failing is retried on this longer schedule (the
/// last step repeating), so a path that can never open is not rebuilt every
/// ~15 s for as long as the room lasts (staging 2026-12-05, strict NAT: the
/// direct path failed every 15 s per link while TURN carried play). Used at
/// once while another WebRTC path of the same link is open (play is fine
/// without this one), and after `PC_RETRY_MS` runs out otherwise.
const PC_RETRY_SLOW_MS: [f64; 3] = [30_000.0, 60_000.0, 300_000.0];
/// A WebRTC path that has not opened by now is rebuilt. Opens take 1.5-5 s
/// worldwide (relay-world, TURN over TLS included); a first attempt that
/// stalls is better retried at 7 s than waited on for 12 (which also held
/// recovery after an outage to one attempt per 12 s).
const PC_OPEN_TIMEOUT_MS: f64 = 7_000.0;
/// After an open path dies (a network outage), it is rebuilt on a short
/// leash for `PC_RECOVER_MS`: a retry every `PC_RECOVER_RETRY_MS` (no
/// growing backoff) and attempts given up after `PC_RECOVER_OPEN_MS` (an
/// attempt made while the network was still down never opens, so waiting
/// the full `PC_OPEN_TIMEOUT_MS` on it only delays the one that will).
/// Play is back on WebRTC within ~`PC_RECOVER_OPEN_MS` + retry + ICE
/// (~7 s worst) of the network returning, instead of up to ~30 s.
const PC_RECOVER_MS: f64 = 60_000.0;
const PC_RECOVER_RETRY_MS: f64 = 1_000.0;
const PC_RECOVER_OPEN_MS: f64 = 4_500.0;
/// A join the edge failed with a transient error (`internal`: a Durable
/// Object call lost in transit; `unavailable`) is sent again up to this many
/// times, `JOIN_RETRY_MS` then twice that apart, before the game hears
/// `Failed`. Joins are idempotent per conn on the edge, so a join that did
/// land returns the same seat.
pub const JOIN_RETRIES: u32 = 2;
pub const JOIN_RETRY_MS: f64 = 250.0;
/// The hello cap for the leave ack (PROTOCOL.md "Leaving"): an edge that
/// takes it says `leave_ack: true` in its welcome, acks a `leave` with
/// `left`/`code`, and takes `POST /v1/leave`.
pub const LEAVE_ACK_CAP: &str = "leave_ack";
/// How long `leave` waits for the edge's ack on the socket before it sends
/// the same leave once as `POST /v1/leave`.
pub const LEAVE_ACK_MS: f64 = 300.0;
/// A leave is over by this long after `leave`, acked or not: a game's quit
/// path can wait for it ([`Core::leaving`]).
pub const LEAVE_MAX_MS: f64 = 500.0;
pub use partii_protocol::room::{
    BROADCAST, RELAY_BUNDLE, RELAY_FRAME, RELAY_MULTI, RELAY_MULTI_CAP, RELAY_MULTI_MAX,
};
/// The largest relay frame payload the edge forwards (the bytes after
/// `[kind][to u16]`); bigger frames are dropped. The edge's
/// `MAX_RELAY_BYTES` (platform/edge/src/protocol.ts).
pub const MAX_RELAY_PAYLOAD: usize = 64 * 1024;
/// Most datagrams one `RELAY_BUNDLE` can count (its `n` is one byte).
const MAX_BUNDLE_COUNT: usize = 255;
/// A member that joined a room it did not create holds its non-host WebRTC
/// paths this long for the host's topology announcement (see [`Topology`]).
/// An old host never sends one: then a member that asked for a topology
/// keeps it, and one that didn't meshes (what old hosts expect).
pub const TOPOLOGY_WAIT_MS: f64 = 2_000.0;

/// Which members of a room link to each other. Set by the game in the
/// `create_with` / `join_with` settings (`{"topology": "mesh"}` or
/// `"star"`) or a host's `update`; a room created with no `topology` is a
/// [`Topology::Star`].
///
/// - `Star` (the default): members link only to the room's host
///   (`room.host`); the host links to everyone. A room of `n` has `n - 1`
///   links instead of `n (n - 1) / 2`, and each non-host keeps exactly one.
/// - `Mesh`: every member links to every other. Pick it for games where
///   non-hosts talk to each other directly (`{"topology": "mesh"}`).
///
/// The room's creator decides. Its engine announces the topology to every
/// member over signaling (`signal` data `{"pc": "net", "topology": ..}`,
/// which older engines ignore); members follow it whatever they asked for.
/// A host on an older engine never announces (and always meshes): after
/// [`TOPOLOGY_WAIT_MS`] a member that asked for nothing meshes, and one that
/// asked for a topology keeps it. A `topology` field on the edge's room
/// view, once the edge carries one, wins over all of these.
///
/// In a star, a non-host sending to another non-host has no link to send
/// on: the send is dropped and an [`Event::Error`] says so (once per member
/// per room). Send to the host and let it forward. `BROADCAST` from a
/// non-host reaches the host only.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Topology {
    Mesh,
    #[default]
    Star,
}

impl Topology {
    pub fn as_str(self) -> &'static str {
        match self {
            Topology::Mesh => "mesh",
            Topology::Star => "star",
        }
    }
    /// `"star"` is a star; anything else is a mesh.
    pub fn parse(v: &Value) -> Topology {
        if v.as_str() == Some("star") {
            Topology::Star
        } else {
            Topology::Mesh
        }
    }
    /// A game's setting: missing or `null` is no choice (`None`).
    fn choice(v: &Value) -> Option<Topology> {
        (!v.is_null()).then(|| Topology::parse(v))
    }
    /// The settings object for `create_with` / `join_with`: `{"topology": "star"}`.
    pub fn settings(self) -> Value {
        json!({"topology": self.as_str()})
    }
}

/// Fields left out of a JSON config (the web engine's) take their defaults.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// Edge base URL, e.g. `https://edge.partii.dev` (ws scheme derived).
    pub edge: String,
    /// Publishable key.
    pub key: String,
    /// The session's id, reused on every reconnect to resume. Leave it empty
    /// (the default; faster): the first connect then goes without one, the
    /// edge mints it and the welcome says it ([`Core::conn`]), and the
    /// engine keeps that one (PROTOCOL.md "Connecting"). One of your own
    /// (16-64 of `[A-Za-z0-9_-]`, random per launch) is a new name the edge
    /// checks worldwide first: about 650 ms more on the first connect.
    pub conn: String,
    /// Free-form client tag (`game/version platform`).
    pub client: String,
    /// Optional player token (signed-in player).
    pub player_token: Option<String>,
    /// Skip WebRTC paths (ws relay only); for tests and locked-down hosts.
    /// The web driver also sets it when the page has no `RTCPeerConnection`,
    /// and [`Core::webrtc_unavailable`] turns it on when the constructor
    /// throws. An engine without WebRTC tells each peer (`signal` data
    /// `{"pc": "none"}`), so theirs never offer to it.
    pub no_webrtc: bool,
    /// Opt in to the away grace (PROTOCOL.md "Away"); off by default, so an
    /// engine behaves exactly as before. On, the engine says `caps: ["away"]`
    /// in its hello: a dropped socket (a phone frozen in the background)
    /// keeps its seat for the room's `away_grace_ms` (default 30 s) instead
    /// of 20 s, others' presence arrives as [`Event::MemberAway`] /
    /// [`Event::MemberBack`] instead of [`Event::MemberSuspended`] /
    /// [`Event::MemberResumed`], and [`Core::away`] / [`Core::back`] work
    /// (off, they answer `Failed { code: "not_enabled" }` and send nothing).
    pub away: bool,
    /// This game can take over as host (PROTOCOL.md "Host handover"); off by
    /// default. On, the engine says `caps: ["host_change"]`: in a room made
    /// with `handover` it may be made host when the host goes, and it hears
    /// [`Event::HostChanged`]. Turn it on only when your game can carry on as
    /// host from what every member has. Off, it is never made host, and a
    /// change of host arrives as [`Event::RoomUpdated`]. Rooms without
    /// `handover` are the same either way.
    pub can_host: bool,
    /// Only these paths may carry play (empty: all). For probes and tests
    /// that measure one path on its own (`[Turn]`: relay only, no ws
    /// fallback). Games leave it empty.
    pub paths: Vec<PathId>,
    /// Don't send room network stats (`netstats.rs`, PROTOCOL.md "Network
    /// stats"). Off by default: the engine says `caps: ["net_stats"]` and, on
    /// an edge that asks for them, sends one small report about every 30 s
    /// while in a room and once on leave (paths, RTT, opens; no addresses).
    pub no_net_stats: bool,
}

pub use partii_protocol::room::{Away, AuthErrorCode, Handover, IceServer, Member, Room, AWAY_CAP, HOST_CHANGE_CAP};

/// What the game sees. Later versions add events: a `match` needs a `_` arm.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[non_exhaustive]
#[serde(tag = "ev", rename_all = "snake_case")]
pub enum Event {
    /// The session socket is up (first time or resumed).
    Online {
        resumed: bool,
        relay: String,
    },
    /// The session socket dropped; the engine is reconnecting.
    Offline,
    Created {
        req: u32,
        room: Room,
    },
    Joined {
        req: u32,
        room: Room,
    },
    /// Request `req` was refused, or never reached the edge (`offline`).
    Failed {
        req: u32,
        code: String,
        message: String,
        /// What was wrong, when the edge names it: `listing.name` with `listing_rejected`.
        field: Option<String>,
    },
    /// The edge accepted this engine's own [`Core::update`] or [`Core::member_update`]: `req` is
    /// what that call returned, `room` the room with the change in it. (Refused: `Failed` with
    /// the same `req`. The others get `RoomUpdated` / `MemberUpdated`.)
    Updated {
        req: u32,
        room: Room,
    },
    /// Comes right before the `Failed` for request `req` when partii refused it
    /// for being busy (`rate_limited`): wait this long before trying again.
    RateLimited {
        req: u32,
        retry_after_ms: u64,
    },
    MemberJoined {
        member: Member,
    },
    /// A member changed its own name or meta (`member_update`).
    MemberUpdated {
        member: Member,
    },
    MemberLeft {
        mid: u16,
        reason: String,
    },
    /// A member's socket dropped; its seat is held for a short grace. (What an
    /// engine that didn't opt in to the away grace hears, or any engine on an
    /// edge from before it; opted-in engines get [`Event::MemberAway`].)
    MemberSuspended {
        mid: u16,
    },
    /// A suspended member is back in its seat (old-style; see [`Event::MemberBack`]).
    MemberResumed {
        mid: u16,
    },
    /// A member is away (PROTOCOL.md "Away"): its app went to the background
    /// (`reason: "hint"`) or its socket dropped (`"dropped"`). It keeps its
    /// seat (still in `room.members`, status `suspended`) until `until`
    /// (server time, ms since the epoch; `grace_ms` is the hold's length) and
    /// then leaves with `MemberLeft { reason: "timeout" }` unless it is back
    /// first. Packets to it are dropped by the edge meanwhile; reliable ones
    /// are resent once it's back. Show it as "away", don't free its seat.
    MemberAway {
        mid: u16,
        reason: String,
        until: u64,
        grace_ms: u64,
    },
    /// An away member is back in its seat; its links come back up.
    MemberBack {
        mid: u16,
    },
    /// The edge took this engine's [`Core::away`]: its seat is held until
    /// `until` (server ms; `grace_ms` long). If it isn't back by then (a
    /// resume with the same `conn`, or [`Core::back`]), it leaves the room:
    /// with its socket still up it gets `RoomClosed { reason: "timeout" }`.
    AwayHeld {
        req: u32,
        reason: String,
        until: u64,
        grace_ms: u64,
    },
    RoomUpdated {
        room: Room,
    },
    /// The room's host left and member `to` is host now (PROTOCOL.md "Host
    /// handover"): same room, code and members. If `to` is you, take over
    /// ([`Core::update`] and [`Core::kick`] work now; to be in the open
    /// lobbies, send an `update` with a listing). Only with
    /// [`Config::can_host`], in a room made with `handover`.
    ///
    /// `reason`: `left`, `timeout`, or `missed` when it happened while this
    /// engine was reconnecting. `MemberLeft` for `from` comes just before
    /// (`missed`: after). `room.reclaim` is the new host's own token (the old
    /// host's is dead); after `missed` it follows in a `RoomUpdated`.
    HostChanged {
        from: u16,
        to: u16,
        reason: String,
        room: Room,
    },
    /// The edge took [`Core::auth`] request `req` (PROTOCOL.md "Signing in on
    /// a live connection"): the connection is now `player_id` (`None` and
    /// `signed_in: false` after a sign-out). `changed: false`: it already was
    /// (a renewed token). The engine keeps the token it sent for every later
    /// `hello`, so reconnects stay signed in. Room, members and links are as
    /// they were; the host sees this member's `player_id` change in a
    /// `MemberUpdated`.
    Authed {
        req: u32,
        signed_in: bool,
        player_id: Option<String>,
        changed: bool,
    },
    /// [`Core::auth`] request `req` was refused (or never reached the edge:
    /// [`AuthErrorCode::Offline`]). Nothing changed: the connection and the
    /// token later hellos send are as they were. `retry_after_ms` comes with
    /// `RateLimited`. (Auth replies come only as `Authed` / `AuthFailed`,
    /// never as `Failed` or `RateLimited`.)
    AuthFailed {
        req: u32,
        code: AuthErrorCode,
        message: String,
        retry_after_ms: Option<u64>,
    },
    /// A new engine (say, a reloaded web page that kept its `conn`) came back
    /// into the room its session was in: the same seat, nothing to join.
    Resumed {
        room: Room,
    },
    /// This engine is out of the room. `reason`: `ended`, `host_lost`,
    /// `kicked`, `version_mismatch`, `expired` (the session was forgotten
    /// while offline) or `timeout` (it said `away` and wasn't back in time,
    /// its socket still up: the seat went; join again for a new one).
    RoomClosed {
        reason: String,
    },
    /// The first usable path to this member is up.
    PeerConnected {
        mid: u16,
        path: PathId,
    },
    PathChanged {
        mid: u16,
        from: PathId,
        to: PathId,
        rtt: Option<f64>,
    },
    Message {
        from: u16,
        reliable: bool,
        bytes: Vec<u8>,
    },
    Error {
        message: String,
    },
}

/// What the driver must do.
#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    /// Open the session socket to this URL (resume if `conn` was used before).
    Connect {
        url: String,
    },
    /// Send a JSON text frame on the session socket.
    SendText(String),
    /// Send a binary relay frame on the session socket.
    SendBinary(Vec<u8>),
    /// Build a peer connection. `relay_only` sets the ICE policy to relay.
    CreatePc {
        mid: u16,
        path: PathId,
        gen: u32,
        offerer: bool,
        ice: Vec<IceServer>,
        relay_only: bool,
    },
    /// Hand a remote signal to the peer connection.
    PcSignal {
        mid: u16,
        path: PathId,
        gen: u32,
        signal: Value,
    },
    ClosePc {
        mid: u16,
        path: PathId,
    },
    /// Send a datagram on a peer connection's data channel.
    PcSend {
        mid: u16,
        path: PathId,
        bytes: Vec<u8>,
    },
    Emit(Event),
    /// Send this leave as an HTTPS POST (`POST /v1/leave`, PROTOCOL.md
    /// "Leaving"): the socket is down or never acked the leave. Report the
    /// outcome with [`Core::on_leave_posted`] (a driver that can't post
    /// reports `false`). `body` is JSON; send it as `text/plain` (a browser
    /// then needs no preflight) and, on the web, with `keepalive`.
    PostLeave {
        url: String,
        body: String,
    },
}

/// A leave on its way (PROTOCOL.md "Leaving"): sent on the socket and
/// waiting for the ack, then once as a POST, over by `LEAVE_MAX_MS`.
#[derive(Debug, Clone)]
struct Leaving {
    code: String,
    /// The seat it is for: joined again, we have another one, and a leave
    /// that lands late must not take that.
    mid: u16,
    /// End the room for everyone instead of passing the host on.
    close: bool,
    /// The socket leave's request id (the ack is its reply).
    req: u32,
    started: f64,
    posted: bool,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum PcPhase {
    Connecting { since: f64 },
    Open,
    Waiting { retry_at: f64 },
}

#[derive(Debug, Clone)]
struct Pc {
    gen: u32,
    phase: PcPhase,
    failures: usize,
    /// Failures while another WebRTC path of the link was open (`PC_RETRY_SLOW_MS`).
    covered: usize,
    /// When this path last died after being open (see `PC_RECOVER_MS`).
    lost_at: Option<f64>,
    /// What the driver reported about the open connection (the selected ICE
    /// candidate pair), for `stats`.
    info: Option<Value>,
}

struct Peer {
    link: Link,
    connected: bool,
    pcs: BTreeMap<PathId, Pc>,
    stats: LinkStats,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Req {
    Create,
    Join,
    Away,
    Auth,
    /// A leave whose ack the engine waits for (`Leaving`).
    Leave,
    /// The room's or this member's own.
    Update,
    Other,
}

enum Sock {
    /// `abandoned`: the engine gave up a socket that never opened
    /// (`SOCK_CONNECT_TIMEOUT_MS`). Until the next `Connect` (when the
    /// drivers retire it by epoch), a late open or close from it is ignored.
    Down { retry_at: f64, abandoned: bool },
    Connecting { since: f64 },
    Hello,
    Up,
}

/// How long a create/join made before the socket is up waits for it.
pub const OFFLINE_QUEUE_MS: f64 = 10_000.0;

pub struct Core {
    cfg: Config,
    sock: Sock,
    ever_up: bool,
    /// Failed connects since the socket was last up for `SOCK_STABLE_MS`
    /// (drives the backoff).
    attempt: usize,
    /// When the current socket was welcomed (`SOCK_STABLE_MS`).
    up_at: f64,
    /// When the driver last ticked: a gap past `SOCK_DEAD_MS` means this
    /// engine itself was stalled, not its socket (see `tick`).
    last_tick: Option<f64>,
    /// The reconnect jitter's random state (xorshift64*).
    rng: u64,
    ice: Vec<IceServer>,
    relay: String,
    room: Option<Room>,
    peers: BTreeMap<u16, Peer>,
    next_req: u32,
    /// Creates/joins asked for before the socket was up: (id, message,
    /// first tick seen). Sent on `Online`; failed `offline` after
    /// `OFFLINE_QUEUE_MS`.
    queued: Vec<(u32, Value, Option<f64>)>,
    reqs: BTreeMap<u32, Req>,
    /// Joins in flight: (message, retries so far), and retries waiting to
    /// be sent: (when, id).
    joins: BTreeMap<u32, (Value, u32)>,
    join_retry: Vec<(f64, u32)>,
    out: VecDeque<Action>,
    last_rx: f64,
    last_ping: f64,
    /// This engine's own away hold (an `away` the edge took), until it's back.
    away: Option<Away>,
    /// The topology the game asked for with its last create/join (`None`:
    /// no choice; a creator then makes a star, a member follows its host).
    want: Option<Topology>,
    /// The room's topology as this engine follows it.
    topology: Topology,
    /// Known for sure (we created the room, the room says, or the host
    /// announced it); until then, links to non-hosts wait (`TOPOLOGY_WAIT_MS`).
    settled: bool,
    /// When this engine came into its room (for `TOPOLOGY_WAIT_MS`).
    entered_at: f64,
    /// A host announcement that beat our own Joined: (from, topology).
    early_announce: Option<(u16, Topology)>,
    /// Members a send to was refused in a star (each said once per room).
    refused: BTreeSet<u16>,
    /// Members whose engine said it has no WebRTC (`{"pc": "none"}`): their
    /// links stay on the ws relay, with no WebRTC paths to retry.
    rtc_off: BTreeSet<u16>,
    /// The latest `now` the driver gave (for requests that carry none).
    clock: f64,
    /// Tokens of `auth` requests in flight, by request id: on `ok` the
    /// request's token becomes `cfg.player_token` (what later hellos send).
    auths: BTreeMap<u32, Option<String>>,
    /// Paths silently dropped both ways (`blackhole`, for failover tests).
    blackholed: [bool; 3],
    /// How often the edge asked for network stats (welcome `net_stats_ms`);
    /// `None`: never send them (an older edge, or `Config::no_net_stats`).
    net_every: Option<f64>,
    /// When the last network-stats report went (or the interval started).
    net_at: f64,
    /// Entries of links that ended since the last report.
    net_ended: Vec<Value>,
    /// The edge takes `RELAY_MULTI` (its last welcome said `relay_multi: true`).
    relay_multi: bool,
    /// The edge acks leaves and takes `POST /v1/leave` (its last welcome
    /// said `leave_ack: true`).
    leave_ack: bool,
    /// A leave on its way (until acked, posted and answered, or
    /// `LEAVE_MAX_MS`).
    leaving: Option<Leaving>,
    /// The room this engine last left, until it enters another: a resume
    /// that finds the edge still holding it leaves again instead of taking
    /// it back.
    left_code: Option<String>,
    /// That leave was a [`Core::close_room`].
    left_close: bool,
    /// How the last leave ended: `Some(true)` the edge has it (acked, or the
    /// POST answered 2xx; an older edge: sent on a live socket),
    /// `Some(false)` not known to have landed, `None` none yet or one on
    /// its way.
    leave_landed: Option<bool>,
    /// Left with the socket down on an edge that takes `POST /v1/leave`:
    /// no reconnect (so no resume of the seat just left) until the game
    /// asks for a room again (`create` / `join`).
    parked: bool,
}

impl Core {
    pub fn new(cfg: Config) -> Self {
        Self {
            cfg,
            sock: Sock::Down { retry_at: 0.0, abandoned: false },
            ever_up: false,
            attempt: 0,
            up_at: 0.0,
            last_tick: None,
            rng: seed(),
            ice: Vec::new(),
            relay: "ws".into(),
            room: None,
            peers: BTreeMap::new(),
            next_req: 1,
            queued: Vec::new(),
            reqs: BTreeMap::new(),
            joins: BTreeMap::new(),
            join_retry: Vec::new(),
            out: VecDeque::new(),
            last_rx: 0.0,
            last_ping: 0.0,
            away: None,
            want: None,
            topology: Topology::Mesh,
            settled: false,
            entered_at: 0.0,
            early_announce: None,
            refused: BTreeSet::new(),
            rtc_off: BTreeSet::new(),
            clock: 0.0,
            auths: BTreeMap::new(),
            blackholed: [false; 3],
            net_every: None,
            net_at: 0.0,
            net_ended: Vec::new(),
            relay_multi: false,
            leave_ack: false,
            leaving: None,
            left_code: None,
            left_close: false,
            leave_landed: None,
            parked: false,
        }
    }

    /// May path `p` carry play (`Config::paths`, `Config::no_webrtc`)?
    fn allowed(&self, p: PathId) -> bool {
        (self.cfg.paths.is_empty() || self.cfg.paths.contains(&p))
            && !(self.cfg.no_webrtc && p != PathId::Ws)
    }

    /// Test hook: silently drop every datagram on path `p`, both ways, while
    /// `on` (the path stays "open", as a dead network path does). Links
    /// notice by their pings and fail over; `on: false` restores it.
    pub fn blackhole(&mut self, p: PathId, on: bool) {
        self.blackholed[p as usize] = on;
    }

    /// The topology this engine follows in its room ([`Topology`]).
    pub fn topology(&self) -> Topology {
        self.topology
    }
    /// Does this engine keep a link to member `mid`?
    pub fn linked(&self, mid: u16) -> bool {
        self.peers.contains_key(&mid)
    }

    pub fn room(&self) -> Option<&Room> {
        self.room.as_ref()
    }
    pub fn me(&self) -> Option<u16> {
        self.room.as_ref().map(|r| r.you)
    }
    pub fn link(&self, mid: u16) -> Option<&Link> {
        self.peers.get(&mid).map(|p| &p.link)
    }
    pub fn online(&self) -> bool {
        matches!(self.sock, Sock::Up)
    }
    /// This engine's own away hold, between an `away` the edge took
    /// ([`Event::AwayHeld`]) and being back (`back`, a resume, or leaving).
    pub fn away_hold(&self) -> Option<&Away> {
        self.away.as_ref()
    }

    /// Per-member link state: the path in use and what each path measures.
    pub fn stats(&self) -> Value {
        let peers: serde_json::Map<String, Value> = self
            .peers
            .iter()
            .map(|(mid, p)| {
                let paths: serde_json::Map<String, Value> = PathId::ALL
                    .iter()
                    .map(|id| {
                        let s = p.link.path(*id);
                        let ice = p.pcs.get(id).and_then(|pc| pc.info.clone());
                        (id.name().to_string(), json!({"open": s.open, "rtt": s.rtt, "pings": s.pings, "pongs": s.pongs, "ice": ice}))
                    })
                    .collect();
                (mid.to_string(), json!({"current": p.link.current(), "retransmits": p.link.retransmits(),
                    "detours": p.link.detours, "detour_ms": p.link.detour_ms.round(),
                    "suspect_after_ms": p.link.suspect_after(), "paths": paths}))
            })
            .collect();
        json!({"online": self.online(), "relay": self.relay, "topology": self.topology.as_str(), "peers": peers})
    }

    /// Everything the driver should do now.
    pub fn drain(&mut self) -> Vec<Action> {
        self.out.drain(..).collect()
    }

    fn emit(&mut self, e: Event) {
        self.out.push_back(Action::Emit(e));
    }
    fn text(&mut self, v: Value) {
        self.out.push_back(Action::SendText(v.to_string()));
    }

    pub fn url(&self) -> String {
        let base = self.cfg.edge.trim_end_matches('/');
        let ws = if let Some(rest) = base.strip_prefix("https://") {
            format!("wss://{rest}")
        } else if let Some(rest) = base.strip_prefix("http://") {
            format!("ws://{rest}")
        } else {
            base.to_string()
        };
        if self.cfg.conn.is_empty() {
            // No session yet: the edge mints one, and the welcome says it.
            format!("{ws}/v1/connect")
        } else {
            format!("{ws}/v1/connect?conn={}", self.cfg.conn)
        }
    }

    /// The session's id: the config's, or the one the edge minted (its first
    /// welcome). Empty until then when the config left it empty. A fresh
    /// engine started with it resumes this one's seat.
    pub fn conn(&self) -> &str {
        &self.cfg.conn
    }

    /// The edge as an http(s) base (no trailing slash).
    fn http_base(&self) -> String {
        let base = self.cfg.edge.trim_end_matches('/');
        if let Some(rest) = base.strip_prefix("wss://") {
            format!("https://{rest}")
        } else if let Some(rest) = base.strip_prefix("ws://") {
            format!("http://{rest}")
        } else {
            base.to_string()
        }
    }

    /// `GET` this with no upgrade to learn whether the edge mints (for a
    /// driver that can't see a refused upgrade's status, like a browser's
    /// WebSocket): an edge that mints answers 426 (no upgrade), one from
    /// before minting refuses the missing conn with 400
    /// ([`Core::on_mint_refused`]).
    pub fn mint_probe_url(&self) -> String {
        format!("{}/v1/connect", self.http_base())
    }

    /// The socket's upgrade was answered with HTTP `status` instead of a
    /// 101: a failed connect (backoff as for any), and a 400 to a connect
    /// with no conn is an edge from before minting ([`Core::on_mint_refused`]).
    pub fn on_socket_refused(&mut self, now: f64, status: u16) {
        self.on_socket_closed(now);
        if status == 400 {
            self.on_mint_refused(now);
        }
    }

    /// The edge refused a connect with no conn (an edge from before minting:
    /// a 400 on the upgrade). This engine switches to a conn of its own for
    /// the rest of its session and connects with it at once: the refused
    /// connect counts as no attempt, so there is no backoff for the switch.
    /// Nothing happens once the engine has a conn (its own or minted), so
    /// this is logged at most once.
    pub fn on_mint_refused(&mut self, now: f64) {
        if !self.cfg.conn.is_empty() {
            return;
        }
        self.cfg.conn = new_conn_id();
        // The web driver says it on the console (no `log` on wasm).
        #[cfg(not(target_arch = "wasm32"))]
        log::warn!("partii: the edge doesn't mint conns (400 to a connect with no conn); using one of our own for this session");
        if let Sock::Down { retry_at, .. } = &mut self.sock {
            *retry_at = now;
            self.attempt = self.attempt.saturating_sub(1);
        }
    }

    // ── Requests from the game ──

    fn request(&mut self, kind: Req, mut v: Value) -> u32 {
        let id = self.next_req;
        self.next_req += 1;
        self.reqs.insert(id, kind);
        v["id"] = json!(id);
        if matches!(kind, Req::Create | Req::Join) {
            // A room again: reconnect if a leave parked the socket.
            self.parked = false;
        }
        if self.online() {
            self.text(v);
        } else if matches!(kind, Req::Create | Req::Join) {
            // Games call create/join from their first frame: hold it until
            // the socket is up rather than failing.
            self.queued.push((id, v, None));
        } else {
            self.reqs.remove(&id);
            self.emit(Event::Failed {
                req: id,
                code: "offline".into(),
                message: "not connected to partii yet".into(),
                field: None,
            });
        }
        id
    }

    /// Send held creates/joins (just came online) or fail the stale ones.
    fn pump_queued(&mut self, now: Option<f64>) {
        if self.queued.is_empty() {
            return;
        }
        if self.online() {
            for (_, v, _) in std::mem::take(&mut self.queued) {
                self.text(v);
            }
            return;
        }
        let Some(now) = now else { return };
        let mut keep = Vec::new();
        for (id, v, since) in std::mem::take(&mut self.queued) {
            let since = since.unwrap_or(now);
            if now - since > OFFLINE_QUEUE_MS {
                // Its one outcome: never sent, so no reply can follow.
                self.reqs.remove(&id);
                self.joins.remove(&id);
                self.emit(Event::Failed {
                    req: id,
                    code: "offline".into(),
                    message: "could not reach partii".into(),
                    field: None,
                });
            } else {
                keep.push((id, v, Some(since)));
            }
        }
        self.queued = keep;
    }

    pub fn create(
        &mut self,
        game: &str,
        max_members: Option<u32>,
        kind: &str,
        name: &str,
        meta: Value,
    ) -> u32 {
        self.create_with(game, kind, name, meta, json!({"max_members": max_members}))
    }
    /// `create` with room settings from the start: `{"max_members": 32, "kinds": {"game": {"joinable": false}}}`.
    /// No `topology` makes a star ([`Topology`]); `{"topology": "mesh"}` links every member to every other.
    /// `away_grace_ms` (5000–300000, default 30000) sets how long an away member keeps its seat.
    /// `{"handover": {"kinds": ["game"]}}` passes the host on to a member of those kinds when the host goes,
    /// instead of closing the room ([`Event::HostChanged`]; members need [`Config::can_host`]). The created
    /// room says `handover` when the edge took it.
    pub fn create_with(
        &mut self,
        game: &str,
        kind: &str,
        name: &str,
        meta: Value,
        settings: Value,
    ) -> u32 {
        self.want = Topology::choice(&settings["topology"]);
        let mut v = json!({"t": "create", "game": game, "kind": kind, "name": name, "meta": meta});
        if let Value::Object(o) = settings {
            for (k, x) in o {
                if !matches!(k.as_str(), "t" | "game" | "kind" | "name" | "meta") {
                    v[k] = x;
                }
            }
        }
        if !v["handover"].is_null() && self.want.is_none() {
            // The room keeps its topology for whoever is host next, so it has to know ours.
            v["topology"] = json!(Topology::Star.as_str());
        }
        self.request(Req::Create, v)
    }
    pub fn join(&mut self, code: &str, kind: &str, name: &str, meta: Value) -> u32 {
        self.join_with(code, kind, name, meta, Value::Null)
    }
    /// `join` with extra fields, e.g. `{"net_version": "a1b2c3d4e5f6"}`: a room on another
    /// build answers `Failed { code: "version_mismatch", .. }` (tell the player to update).
    pub fn join_with(
        &mut self,
        code: &str,
        kind: &str,
        name: &str,
        meta: Value,
        settings: Value,
    ) -> u32 {
        self.want = Topology::choice(&settings["topology"]);
        let mut v = json!({"t": "join", "code": code, "kind": kind, "name": name, "meta": meta});
        if let Value::Object(o) = settings {
            for (k, x) in o {
                if !matches!(k.as_str(), "t" | "code" | "kind" | "name" | "meta") {
                    v[k] = x;
                }
            }
        }
        let id = self.request(Req::Join, v.clone());
        if self.reqs.contains_key(&id) {
            v["id"] = json!(id);
            self.joins.insert(id, (v, 0));
        }
        id
    }
    /// Leave the room. The game is out of it at once (no more events from
    /// it). On an edge that acks leaves (`leave_ack` in its welcome), the
    /// leave is then made sure of (PROTOCOL.md "Leaving"): sent on the
    /// socket with the room's code, and if no ack comes within
    /// `LEAVE_ACK_MS` (or the socket isn't up) sent once more as
    /// `POST /v1/leave` ([`Action::PostLeave`]). It's over within
    /// `LEAVE_MAX_MS`; [`Core::leaving`] says while it isn't, so a quit
    /// path can wait. An older edge gets the plain `leave` as before.
    ///
    /// The host of a room with `handover` passes the role on by leaving;
    /// [`Core::close_room`] ends the room instead.
    pub fn leave(&mut self) -> u32 {
        self.leave_or_close(false)
    }

    /// Host only: leave and end the room for everyone (they hear
    /// `RoomClosed { reason: "ended" }`), also when it has `handover`. Made
    /// sure of like [`Core::leave`]. From a member that isn't host, and in a
    /// room without `handover`, it is a plain `leave`.
    pub fn close_room(&mut self) -> u32 {
        let handover = self.is_host() && self.room.as_ref().is_some_and(|r| r.handover.is_some());
        self.leave_or_close(handover)
    }

    fn leave_or_close(&mut self, close: bool) -> u32 {
        for (_, id) in std::mem::take(&mut self.join_retry) {
            self.reqs.remove(&id);
        }
        self.joins.clear();
        // The links' last numbers, while the edge still knows our room.
        self.send_net_stats(self.clock, true);
        let seat = self.room.as_ref().map(|r| (r.code.clone(), r.you));
        self.leave_landed = None;
        self.left_close = close;
        let id = match seat {
            Some((code, mid)) if self.leave_ack => {
                let id = self.next_req;
                self.next_req += 1;
                let up = self.online();
                if up {
                    self.reqs.insert(id, Req::Leave);
                    self.text(leave_frame(&code, json!(mid), id, close));
                }
                self.left_code = Some(code.clone());
                self.leaving = Some(Leaving {
                    code,
                    mid,
                    close,
                    req: id,
                    started: self.clock,
                    posted: false,
                });
                if !up {
                    // The POST carries it: a socket that is down stays down
                    // (one mid-handshake finishes, and the leave rides it).
                    if matches!(self.sock, Sock::Down { .. }) {
                        self.parked = true;
                    }
                    self.post_leave();
                }
                id
            }
            other => {
                // An older edge (or no room): the plain leave as before. A
                // resume that finds the left room still held leaves it again
                // (`welcome`), whatever the edge.
                if let Some((code, _)) = other {
                    self.left_code = Some(code);
                }
                self.leave_landed = Some(self.online());
                let mut v = json!({"t": "leave"});
                if close {
                    v["close"] = json!(true);
                }
                self.request(Req::Other, v)
            }
        };
        self.left_room();
        id
    }

    /// A leave is on its way and not over yet (see [`Core::leave`]): a quit
    /// path waits while this is true (never past `LEAVE_MAX_MS`).
    pub fn leaving(&self) -> bool {
        self.leaving.is_some()
    }

    /// How the last [`Core::leave`] ended, once it has (`None` while it is
    /// on its way): `true` when the edge is known to have it.
    pub fn leave_landed(&self) -> Option<bool> {
        if self.leaving.is_some() {
            None
        } else {
            self.leave_landed
        }
    }

    /// The `POST /v1/leave` a driver made for [`Action::PostLeave`] ended:
    /// `ok` when the edge answered 2xx. Either way the leave is over.
    pub fn on_leave_posted(&mut self, ok: bool) {
        // Sent once (PROTOCOL.md "Leaving"): a failed POST isn't retried.
        if self.leaving.take().is_some() {
            self.leave_landed = Some(ok);
        }
    }

    /// Send the pending leave once as `POST /v1/leave`.
    fn post_leave(&mut self) {
        let Some(l) = self.leaving.as_mut() else { return };
        if l.posted {
            return;
        }
        l.posted = true;
        let (code, mid, close) = (l.code.clone(), l.mid, l.close);
        let base = self.http_base();
        let mut body = json!({"conn": self.cfg.conn, "key": self.cfg.key, "code": code, "mid": mid});
        if close {
            body["close"] = json!(true);
        }
        self.out.push_back(Action::PostLeave {
            url: format!("{base}/v1/leave"),
            body: body.to_string(),
        });
    }

    /// The leave's clock: POST after `LEAVE_ACK_MS` without an ack, give up
    /// at `LEAVE_MAX_MS`.
    fn leave_timers(&mut self, now: f64) {
        let Some(l) = &self.leaving else { return };
        let waited = now - l.started;
        if waited >= LEAVE_MAX_MS {
            self.leaving = None;
            self.leave_landed = Some(false);
        } else if waited >= LEAVE_ACK_MS && !l.posted {
            self.post_leave();
        }
    }
    /// Host only: change the room, e.g. `{"joinable": false}` or
    /// `{"away_grace_ms": 60000}` (holds already running keep their end).
    /// The host may also switch the topology: `{"topology": "star"}` or
    /// `"mesh"` (a host whose page reloaded as a fresh engine and resumed its
    /// room is on a mesh, which links everyone, until it does).
    /// The reply is [`Event::Updated`] or `Failed`, with the id this returns.
    pub fn update(&mut self, patch: Value) -> u32 {
        if !patch["topology"].is_null() && self.is_host() {
            self.topology = Topology::parse(&patch["topology"]);
            self.want = Some(self.topology);
            self.settled = true;
            self.announce_all();
            self.reconcile(self.clock);
        }
        let mut v = patch;
        v["t"] = json!("update");
        self.request(Req::Update, v)
    }
    pub fn kick(&mut self, mid: u16) -> u32 {
        self.request(Req::Other, json!({"t": "kick", "mid": mid}))
    }
    /// Change your own member name and/or meta; the others get `MemberUpdated`.
    /// The reply is [`Event::Updated`] or `Failed`, with the id this returns.
    pub fn member_update(&mut self, name: Option<&str>, meta: Option<Value>) -> u32 {
        let mut v = json!({"t": "member_update"});
        if let Some(n) = name {
            v["name"] = json!(n);
        }
        if let Some(m) = meta {
            v["meta"] = m;
        }
        self.request(Req::Update, v)
    }
    /// The app is going to the background (PROTOCOL.md "Away"): hold this
    /// engine's seat for the room's `away_grace_ms`. The reply is
    /// [`Event::AwayHeld`] (or `Failed`: `not_in_room`, or `offline`, which is
    /// harmless: a dropped socket is away on its own). The socket may drop
    /// any time after; reconnecting with the same `conn` is back on its own.
    /// Saying it twice changes nothing. Needs [`Config::away`]; without it
    /// this sends nothing and answers `Failed { code: "not_enabled" }`.
    pub fn away(&mut self) -> u32 {
        if !self.cfg.away {
            return self.not_enabled();
        }
        self.request(Req::Away, json!({"t": "away"}))
    }
    /// Back in the foreground on a socket that never dropped: the others get
    /// `MemberBack`. A no-op when not away. `Failed` only for `not_in_room`
    /// (the seat already went; see `RoomClosed { reason: "timeout" }`) or
    /// `offline` (harmless: the reconnect is back on its own). Needs
    /// [`Config::away`], like `away`.
    pub fn back(&mut self) -> u32 {
        if !self.cfg.away {
            return self.not_enabled();
        }
        self.away = None;
        self.request(Req::Other, json!({"t": "back"}))
    }
    /// A request this engine wasn't configured for: a request id that fails at once, nothing sent.
    fn not_enabled(&mut self) -> u32 {
        let id = self.next_req;
        self.next_req += 1;
        self.emit(Event::Failed {
            req: id,
            code: "not_enabled".into(),
            message: "the away grace is off: start the engine with Config { away: true, .. }".into(),
            field: None,
        });
        id
    }
    /// Sign in on this live connection without reconnecting (PROTOCOL.md
    /// "Signing in on a live connection"): attach a player token, renew it, or
    /// with `None` sign out. The room code, members and links stay. The reply
    /// is [`Event::Authed`] or [`Event::AuthFailed`] (`bad_token`,
    /// `player_mismatch`: another account is signed in, sign out first;
    /// `rate_limited`: 5 a minute per connection; `offline`: the socket isn't
    /// up, nothing sent). On `Authed` the engine keeps this token for every
    /// later `hello` (a resume after a drop stays signed in); on a refusal it
    /// keeps the one it had.
    pub fn auth(&mut self, player_token: Option<String>) -> u32 {
        if !self.online() {
            let id = self.next_req;
            self.next_req += 1;
            self.emit(Event::AuthFailed {
                req: id,
                code: AuthErrorCode::Offline,
                message: "not connected to partii yet".into(),
                retry_after_ms: None,
            });
            return id;
        }
        let id = self.request(Req::Auth, partii_protocol::room::auth_frame(0, player_token.as_deref()));
        self.auths.insert(id, player_token);
        id
    }
    /// The player token this engine's hellos send (the config's, or the last
    /// one an [`Core::auth`] got accepted).
    pub fn player_token(&self) -> Option<&str> {
        self.cfg.player_token.as_deref()
    }
    pub fn report(&mut self, metrics: Value) {
        if self.online() {
            self.text(json!({"t": "report", "metrics": metrics}));
        }
    }

    /// Queue for one member (or `BROADCAST`) without flushing; `flush`
    /// sends everything queued, bundled per member.
    pub fn queue(&mut self, to: u16, reliable: bool, bytes: &[u8]) {
        let targets = self.targets(to);
        for mid in targets {
            if let Some(p) = self.peers.get_mut(&mid) {
                p.link.send(reliable, bytes);
            }
        }
    }

    pub fn flush(&mut self, now: f64) {
        let mids: Vec<u16> = self.peers.keys().copied().collect();
        self.flush_links(&mids, now);
    }

    /// Send to one member (or `BROADCAST`) now. Each call flushes, so its
    /// own relay frame; to send a tick's messages as one frame per member,
    /// `queue` them and `flush` once.
    pub fn send(&mut self, to: u16, reliable: bool, bytes: &[u8], now: f64) {
        let targets = self.targets(to);
        if !self.multi_flush(targets.len()) {
            for mid in targets {
                if let Some(p) = self.peers.get_mut(&mid) {
                    p.link.send(reliable, bytes);
                }
                self.flush_link(mid, now);
            }
            return;
        }
        for &mid in &targets {
            if let Some(p) = self.peers.get_mut(&mid) {
                p.link.send(reliable, bytes);
            }
        }
        self.flush_links(&targets, now);
    }

    // ── Driver input ──

    pub fn tick(&mut self, now: f64) {
        self.clock = now;
        // A gap between ticks longer than the dead mark is this engine
        // stalled (a blocked main thread, a throttled tab), not its socket:
        // whatever arrived meanwhile is still queued for it to read. The
        // socket gets a fresh silence window from now instead of being
        // dropped before it is read (each drop was another socket on the conn).
        if let Some(prev) = self.last_tick {
            if now - prev > SOCK_DEAD_MS && matches!(self.sock, Sock::Up | Sock::Hello) {
                self.last_rx = self.last_rx.max(now - SOCK_PING_MS);
            }
        }
        self.last_tick = Some(now);
        if matches!(self.sock, Sock::Up) && now - self.up_at >= SOCK_STABLE_MS {
            // Up long enough: the next drop starts the backoff over.
            self.attempt = 0;
        }
        self.leave_timers(now);
        self.pump_queued(Some(now));
        if self.join_retry.iter().any(|(t, _)| now >= *t) {
            let (due, wait): (Vec<_>, Vec<_>) =
                std::mem::take(&mut self.join_retry).into_iter().partition(|(t, _)| now >= *t);
            self.join_retry = wait;
            for (_, id) in due {
                let Some((v, _)) = self.joins.get(&id) else { continue };
                let v = v.clone();
                if self.online() {
                    self.text(v);
                } else {
                    self.queued.push((id, v, None));
                }
            }
        }
        if !self.settled && self.room.is_some() && now - self.entered_at >= TOPOLOGY_WAIT_MS {
            // No announcement: an old host, which meshes. A member that
            // asked for a topology keeps it; one that didn't meshes too.
            self.settle(self.want.unwrap_or(Topology::Mesh), now);
        }
        if matches!(self.sock, Sock::Up | Sock::Hello) {
            if now - self.last_rx > SOCK_DEAD_MS {
                // Silent socket: drop it and reconnect (the session resumes).
                self.on_socket_closed(now);
            } else if now - self.last_rx > SOCK_PING_MS && now - self.last_ping > SOCK_PING_MS {
                self.last_ping = now;
                self.out.push_back(Action::SendText("ping".into()));
            }
        }
        if let Sock::Connecting { since } = self.sock {
            if now - since > SOCK_CONNECT_TIMEOUT_MS {
                // Never opened nor failed: count it as closed (backoff and
                // resume as for any failed connect) and ignore it from now on.
                self.on_socket_closed(now);
                if let Sock::Down { abandoned, .. } = &mut self.sock {
                    *abandoned = true;
                }
            }
        }
        if let Sock::Down { retry_at, .. } = self.sock {
            if now >= retry_at && !self.parked {
                self.sock = Sock::Connecting { since: now };
                let url = self.url();
                self.out.push_back(Action::Connect { url });
            }
        }
        let mids: Vec<u16> = self.peers.keys().copied().collect();
        for mid in mids {
            self.pc_timers(mid, now);
            self.flush_link(mid, now);
        }
        if let Some(every) = self.net_every {
            if self.online() && self.room.is_some() && now - self.net_at >= every {
                self.send_net_stats(now, false);
            }
        }
    }

    pub fn on_socket_open(&mut self, now: f64) {
        if matches!(self.sock, Sock::Down { abandoned: true, .. }) {
            return;
        }
        self.sock = Sock::Hello;
        self.last_rx = now;
        // `fresh`: this engine has never been welcomed, so if its session is
        // an old one (a reloaded page), its links start over. `caps`: it can
        // restart its own link to a member that comes back fresh.
        // `away`: hold its seat for the room's away grace and tell it about
        // others with member_away / member_back (only with `Config::away`).
        let mut caps: Vec<&str> = vec!["reset"];
        if self.cfg.away {
            caps.push(AWAY_CAP);
        }
        if !self.cfg.no_net_stats {
            caps.push(NET_STATS_CAP);
        }
        // One upload for an unreliable message several members get over the
        // ws relay (`RELAY_MULTI`), once the welcome says the edge takes it.
        caps.push(RELAY_MULTI_CAP);
        // A leave the edge acks, with POST /v1/leave behind it (PROTOCOL.md "Leaving").
        caps.push(LEAVE_ACK_CAP);
        // This game can be made host (only with `Config::can_host`).
        if self.cfg.can_host {
            caps.push(HOST_CHANGE_CAP);
        }
        let mut hello = json!({"t": "hello", "v": 1, "key": self.cfg.key, "client": self.cfg.client, "caps": caps, "fresh": !self.ever_up});
        if let Some(t) = &self.cfg.player_token {
            hello["player_token"] = json!(t);
        }
        self.text(hello);
    }

    pub fn on_socket_closed(&mut self, now: f64) {
        self.on_socket_closed_code(now, None);
    }

    /// The socket closed, with the close code when the driver knows it. A
    /// socket that was up for `SOCK_STABLE_MS` reconnects at once; one that
    /// dropped sooner after its welcome, never opened, or was closed with
    /// 1013 (`CLOSE_TRY_AGAIN_LATER`) is a failed connect and backs off
    /// (`RECONNECT_BACKOFF_MS`, with jitter).
    pub fn on_socket_closed_code(&mut self, now: f64, code: Option<u16>) {
        if matches!(self.sock, Sock::Down { abandoned: true, .. }) {
            return;
        }
        let was_up = matches!(self.sock, Sock::Up);
        let stable = was_up
            && now - self.up_at >= SOCK_STABLE_MS
            && code != Some(CLOSE_TRY_AGAIN_LATER);
        let attempt = if stable { 0 } else { self.attempt + 1 };
        self.attempt = attempt;
        let wait = self.backoff(attempt);
        self.sock = Sock::Down {
            retry_at: now + wait,
            abandoned: false,
        };
        for (_, p) in self.peers.iter_mut() {
            p.link.set_open(PathId::Ws, false, now);
        }
        // Requests in flight on the dead socket will never be answered (a
        // join waiting for its retry fails with them). Creates/joins still
        // held for the socket were never sent: they keep waiting (up to
        // `OFFLINE_QUEUE_MS`) for the next one.
        let held: BTreeSet<u32> = self.queued.iter().map(|(id, ..)| *id).collect();
        self.joins.retain(|id, _| held.contains(id));
        self.join_retry.clear();
        for (id, kind) in std::mem::take(&mut self.reqs) {
            if held.contains(&id) {
                self.reqs.insert(id, kind);
                continue;
            }
            if kind == Req::Leave {
                // The leave isn't lost with the socket: it goes by POST (below).
                continue;
            }
            if kind == Req::Auth {
                // The resume's hello sends the token we had, so the edge
                // switches back to it whether or not it took the auth.
                self.auths.remove(&id);
                self.emit(Event::AuthFailed {
                    req: id,
                    code: AuthErrorCode::Offline,
                    message: "connection dropped".into(),
                    retry_after_ms: None,
                });
                continue;
            }
            self.emit(Event::Failed {
                req: id,
                code: "offline".into(),
                message: "connection dropped".into(),
                field: None,
            });
        }
        if was_up {
            self.emit(Event::Offline);
        }
        // A leave the socket never acked: by POST now, not after LEAVE_ACK_MS,
        // and no reconnect that could resume the seat just left.
        if self.leaving.is_some() {
            self.parked = true;
        }
        self.post_leave();
    }

    pub fn on_text(&mut self, text: &str, now: f64) {
        self.last_rx = now;
        if text == "pong" {
            return;
        }
        let Ok(m) = serde_json::from_str::<Value>(text) else {
            return;
        };
        match m["t"].as_str().unwrap_or("") {
            "welcome" => self.welcome(&m, now),
            "ok" | "err" => self.reply(&m, now),
            "member_joined" => {
                if let Ok(member) = serde_json::from_value::<Member>(m["member"].clone()) {
                    if let Some(r) = self.room.as_mut() {
                        r.members.retain(|x| x.mid != member.mid);
                        r.members.push(member.clone());
                    }
                    let mid = member.mid;
                    self.emit(Event::MemberJoined { member });
                    self.add_peer(mid, now);
                }
            }
            "member_updated" => {
                if let Ok(member) = serde_json::from_value::<Member>(m["member"].clone()) {
                    if let Some(r) = self.room.as_mut() {
                        if let Some(x) = r.members.iter_mut().find(|x| x.mid == member.mid) {
                            *x = member.clone();
                        }
                    }
                    self.emit(Event::MemberUpdated { member });
                }
            }
            "member_left" => {
                let mid = m["mid"].as_u64().unwrap_or(0) as u16;
                self.drop_peer(mid);
                self.rtc_off.remove(&mid);
                if let Some(r) = self.room.as_mut() {
                    r.members.retain(|x| x.mid != mid);
                }
                self.emit(Event::MemberLeft {
                    mid,
                    reason: m["reason"].as_str().unwrap_or("left").into(),
                });
            }
            "member_suspended" | "member_resumed" | "member_away" | "member_back" => {
                self.presence(&m, now)
            }
            "room_updated" => {
                if let Ok(mut room) = serde_json::from_value::<Room>(m["room"].clone()) {
                    if self.older(&room) {
                        // Kept for us while we were away, from before the host
                        // the welcome already told us about.
                        return;
                    }
                    self.keep_reclaim(&mut room);
                    self.room = Some(room.clone());
                    self.emit(Event::RoomUpdated { room });
                    self.room_changed(&m["room"], now);
                }
            }
            "host_changed" => self.on_host_changed(&m, now),
            "room_closed" => {
                self.left_room();
                self.emit(Event::RoomClosed {
                    reason: m["reason"].as_str().unwrap_or("ended").into(),
                });
            }
            "signal" => {
                let from = m["from"].as_u64().unwrap_or(0) as u16;
                self.on_signal(from, &m["data"], now);
            }
            "ice" => {
                if let Ok(ice) = serde_json::from_value::<Vec<IceServer>>(m["ice_servers"].clone())
                {
                    self.ice = ice;
                }
                self.relay = m["relay"].as_str().unwrap_or("ws").into();
            }
            _ => {}
        }
    }

    /// Is `room` from before the change of host we know of?
    fn older(&self, room: &Room) -> bool {
        self.room
            .as_ref()
            .is_some_and(|r| r.code == room.code && room.host_epoch.is_some() && r.host_epoch > room.host_epoch)
    }

    /// A room view never repeats the reclaim token: keep ours, while we are host.
    fn keep_reclaim(&self, room: &mut Room) {
        room.reclaim = self
            .room
            .as_ref()
            .filter(|r| r.host == room.host)
            .and_then(|r| r.reclaim.clone());
    }

    /// `host_changed`: the host went and the room lives on under another one.
    fn on_host_changed(&mut self, m: &Value, now: f64) {
        let Ok(mut room) = serde_json::from_value::<Room>(m["room"].clone()) else {
            return;
        };
        let Some(cur) = self.room.as_ref().filter(|r| r.code == room.code && r.you == room.you) else {
            // Another room, or a seat we have left.
            return;
        };
        let reclaim = m["reclaim"].as_str().map(str::to_string);
        if cur.host_epoch >= room.host_epoch {
            // Told again, or known from the welcome of a resume: only the
            // token can be new.
            if cur.host_epoch == room.host_epoch && reclaim.is_some() && cur.reclaim != reclaim {
                if let Some(r) = self.room.as_mut() {
                    r.reclaim = reclaim;
                    let room = r.clone();
                    self.emit(Event::RoomUpdated { room });
                }
            }
            return;
        }
        let from = m["from"].as_u64().map_or(cur.host, |x| x as u16);
        room.reclaim = reclaim;
        self.room = Some(room.clone());
        self.emit(Event::HostChanged {
            from,
            to: room.host,
            reason: m["reason"].as_str().unwrap_or("left").into(),
            room,
        });
        self.room_changed(&m["room"], now);
        // Links that stay (a mesh) hear the topology from us from now on.
        self.announce_all();
    }

    fn online_now(&self) -> bool {
        matches!(self.sock, Sock::Up)
    }

    /// A member is away or back: `member_away` / `member_back` (we opted in)
    /// or `member_suspended` / `member_resumed` (an old edge, or `Config::away` off).
    fn presence(&mut self, m: &Value, now: f64) {
        let t = m["t"].as_str().unwrap_or("");
        let mid = m["mid"].as_u64().unwrap_or(0) as u16;
        let gone = matches!(t, "member_suspended" | "member_away");
        if !gone && m["reset"] == true && self.peers.contains_key(&mid) {
            // It came back as a new engine: its link starts from zero, so ours does too.
            self.drop_peer(mid);
            self.add_peer(mid, now);
        }
        let away = (t == "member_away").then(|| Away {
            reason: if m["reason"] == "hint" { "hint" } else { "dropped" }.into(),
            until: m["until"].as_f64().map_or(0, |x| x.max(0.0) as u64),
        });
        let default_grace = self
            .room
            .as_ref()
            .and_then(|r| r.away_grace_ms)
            .unwrap_or(partii_protocol::room::DEFAULT_AWAY_GRACE_MS);
        if let Some(r) = self.room.as_mut() {
            if let Some(x) = r.members.iter_mut().find(|x| x.mid == mid) {
                x.status = if gone { "suspended" } else { "active" }.into();
                if !gone {
                    x.away = None;
                } else if away.is_some() {
                    x.away = away.clone();
                }
            }
        }
        // Its relay socket is down (or back): the edge drops packets to an away
        // member, so the ws path closes and reliable sends wait for its return;
        // WebRTC paths judge themselves (and restart when it's back).
        let open = !gone && self.online_now();
        if let Some(p) = self.peers.get_mut(&mid) {
            p.link.set_open(PathId::Ws, open, now);
        }
        if !gone {
            self.kick_unopened(mid, now);
        }
        let ev = match (t, away) {
            ("member_away", Some(a)) => Event::MemberAway {
                mid,
                reason: a.reason,
                until: a.until,
                grace_ms: m["grace_ms"].as_u64().unwrap_or(default_grace),
            },
            ("member_back", _) => Event::MemberBack { mid },
            ("member_suspended", _) => Event::MemberSuspended { mid },
            _ => Event::MemberResumed { mid },
        };
        self.emit(ev);
    }

    pub fn on_binary(&mut self, b: &[u8], now: f64) {
        self.last_rx = now;
        if b.len() < 3 || (b[0] != RELAY_FRAME && b[0] != RELAY_BUNDLE) {
            return;
        }
        if self.blackholed[PathId::Ws as usize] {
            return;
        }
        let from = u16::from_be_bytes([b[1], b[2]]);
        let datagrams: Vec<&[u8]> = if b[0] == RELAY_FRAME {
            vec![&b[3..]]
        } else {
            let mut v = Vec::new();
            let n = *b.get(3).unwrap_or(&0) as usize;
            let mut i = 4;
            for _ in 0..n {
                let Some(len) = b
                    .get(i..i + 2)
                    .map(|l| u16::from_le_bytes([l[0], l[1]]) as usize)
                else {
                    break;
                };
                let Some(d) = b.get(i + 2..i + 2 + len) else {
                    break;
                };
                v.push(d);
                i += 2 + len;
            }
            v
        };
        if let Some(p) = self.peers.get_mut(&from) {
            if !p.link.path(PathId::Ws).open {
                p.link.set_open(PathId::Ws, true, now);
            }
            for d in datagrams {
                p.link.on_datagram(PathId::Ws, d, now);
            }
        }
        self.flush_link(from, now);
    }

    /// The driver's peer connection produced a signal to send.
    /// A signal from the driver's peer connection, to `mid`. Candidates and
    /// descriptions go through [`crate::cand`] first: no raw private address
    /// leaves the engine (a dropped candidate isn't sent).
    pub fn on_pc_signal(&mut self, mid: u16, path: PathId, gen: u32, signal: Value) {
        let Some(mut signal) = crate::cand::filter_signal(signal) else {
            return;
        };
        signal["pc"] = json!(path.name());
        signal["gen"] = json!(gen);
        if self.online() {
            self.text(json!({"t": "signal", "to": mid, "data": signal}));
        }
    }

    pub fn on_pc_open(&mut self, mid: u16, path: PathId, gen: u32, now: f64) {
        let Some(p) = self.peers.get_mut(&mid) else {
            return;
        };
        let Some(pc) = p.pcs.get_mut(&path) else {
            return;
        };
        if pc.gen != gen {
            return;
        }
        pc.phase = PcPhase::Open;
        pc.failures = 0;
        pc.covered = 0;
        pc.lost_at = None;
        p.link.set_open(path, true, now);
        self.flush_link(mid, now);
    }

    /// The driver found this page has no WebRTC (no `RTCPeerConnection`, or
    /// its constructor threw): from now on this engine is ws relay only, as
    /// if `Config::no_webrtc` were set. Every WebRTC path goes (no retries,
    /// no waiting on an ICE timeout: play is already on the relay, which is
    /// open the moment both peers are in the room), and every peer hears
    /// `{"pc": "none"}` so it stops offering. Idempotent.
    pub fn webrtc_unavailable(&mut self, now: f64) {
        if self.cfg.no_webrtc {
            return;
        }
        self.cfg.no_webrtc = true;
        for mid in self.peers.keys().copied().collect::<Vec<_>>() {
            self.drop_pcs(mid, now);
            self.say_no_webrtc(mid);
        }
    }

    /// Is this engine ws relay only (no WebRTC here, or `Config::no_webrtc`)?
    pub fn webrtc_off(&self) -> bool {
        self.cfg.no_webrtc
    }

    /// Ends every WebRTC path of the link to `mid`; play stays on the relay.
    fn drop_pcs(&mut self, mid: u16, now: f64) {
        let Some(p) = self.peers.get_mut(&mid) else {
            return;
        };
        let paths: Vec<PathId> = p.pcs.keys().copied().collect();
        for path in paths {
            p.link.set_open(path, false, now);
            self.out.push_back(Action::ClosePc { mid, path });
        }
        p.pcs.clear();
        self.flush_link(mid, now);
    }

    /// Tells `mid` this engine has no WebRTC (engines from before ignore it).
    fn say_no_webrtc(&mut self, mid: u16) {
        if self.online() {
            self.text(json!({"t": "signal", "to": mid, "data": {"pc": "none"}}));
        }
    }

    /// A member said it has no WebRTC: its link keeps the relay only.
    fn on_no_webrtc(&mut self, from: u16, now: f64) {
        self.rtc_off.insert(from);
        self.drop_pcs(from, now);
    }

    pub fn on_pc_closed(&mut self, mid: u16, path: PathId, gen: u32, now: f64) {
        let Some(p) = self.peers.get_mut(&mid) else {
            return;
        };
        // Another WebRTC path of this link is open: play doesn't need this one soon.
        let covered = p
            .pcs
            .iter()
            .any(|(q, o)| *q != path && o.phase == PcPhase::Open);
        let Some(pc) = p.pcs.get_mut(&path) else {
            return;
        };
        if pc.gen != gen {
            return;
        }
        if matches!(pc.phase, PcPhase::Connecting { .. }) {
            p.stats.failed(path);
        }
        p.link.set_open(path, false, now);
        if pc.phase == PcPhase::Open {
            pc.lost_at = Some(now);
        }
        let wait = if pc.lost_at.is_some_and(|t| now - t < PC_RECOVER_MS) {
            PC_RECOVER_RETRY_MS
        } else {
            let slow = |i: usize| PC_RETRY_SLOW_MS[i.min(PC_RETRY_SLOW_MS.len() - 1)];
            let w = if covered {
                pc.covered += 1;
                slow(pc.covered - 1)
            } else if pc.failures < PC_RETRY_MS.len() {
                PC_RETRY_MS[pc.failures]
            } else {
                slow(pc.failures - PC_RETRY_MS.len())
            };
            pc.failures += 1;
            w
        };
        pc.phase = PcPhase::Waiting {
            retry_at: now + wait,
        };
        self.out.push_back(Action::ClosePc { mid, path });
        self.flush_link(mid, now);
    }

    /// The driver's report on an open peer connection (selected candidate
    /// pair and the like), shown in `stats`.
    pub fn on_pc_info(&mut self, mid: u16, path: PathId, gen: u32, info: Value) {
        if let Some(pc) = self.peers.get_mut(&mid).and_then(|p| p.pcs.get_mut(&path)) {
            if pc.gen == gen {
                pc.info = Some(info);
            }
        }
    }

    pub fn on_pc_data(&mut self, mid: u16, path: PathId, bytes: &[u8], now: f64) {
        if self.blackholed[path as usize] {
            return;
        }
        if let Some(p) = self.peers.get_mut(&mid) {
            p.link.on_datagram(path, bytes, now);
        }
        self.flush_link(mid, now);
    }

    /// The driver read the selected ICE candidate pair of `mid`'s `path`
    /// (generation `gen`) once it opened: `local` and `remote` are
    /// RTCIceCandidateType names (`host`, `srflx`, `prflx`, `relay`). For the
    /// network stats only; unknown names are ignored.
    pub fn on_pc_candidates(
        &mut self,
        mid: u16,
        path: PathId,
        gen: u32,
        local: &str,
        remote: &str,
    ) {
        let (Some(l), Some(r)) = (CandType::parse(local), CandType::parse(remote)) else {
            return;
        };
        if let Some(p) = self.peers.get_mut(&mid) {
            if p.pcs.get(&path).is_some_and(|pc| pc.gen == gen) {
                p.stats.candidates(path, l, r);
            }
        }
    }

    /// Does this engine report its link to `mid` (one end per link): a
    /// non-host its link to the host; in a mesh, the lower mid of two non-hosts.
    fn reports_link(&self, mid: u16) -> bool {
        let Some(r) = self.room.as_ref() else {
            return false;
        };
        r.you != r.host && (mid == r.host || r.you < mid)
    }

    /// Send a `net_stats` report now (when the edge asked for them and there
    /// is anything to say). `final_`: the last one before leaving the room.
    fn send_net_stats(&mut self, now: f64, final_: bool) {
        if self.net_every.is_none() || !self.online() {
            return;
        }
        self.net_at = now;
        let mut links = std::mem::take(&mut self.net_ended);
        let mids: Vec<u16> = self
            .peers
            .keys()
            .copied()
            .filter(|m| self.reports_link(*m))
            .collect();
        for mid in mids {
            if links.len() >= netstats::MAX_LINKS {
                break;
            }
            let p = self.peers.get_mut(&mid).unwrap();
            let webrtc = !p.pcs.is_empty();
            links.push(p.stats.report(mid, &mut p.link, now, false, webrtc));
        }
        links.truncate(netstats::MAX_LINKS);
        if !links.is_empty() {
            self.text(netstats::frame(links, final_));
        }
    }

    // ── Internals ──

    /// The wait before reconnect attempt `attempt`: its step, stretched by
    /// up to `RECONNECT_JITTER` at random (0 stays 0).
    fn backoff(&mut self, attempt: usize) -> f64 {
        let base = RECONNECT_BACKOFF_MS[attempt.min(RECONNECT_BACKOFF_MS.len() - 1)];
        // xorshift64*: enough to spread engines apart, no dependency.
        self.rng ^= self.rng >> 12;
        self.rng ^= self.rng << 25;
        self.rng ^= self.rng >> 27;
        let r = (self.rng.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 11) as f64 / (1u64 << 53) as f64;
        base * (1.0 + RECONNECT_JITTER * r)
    }

    fn welcome(&mut self, m: &Value, now: f64) {
        // A connect with no conn: the edge minted one. Keep it for every
        // resume and the leave POST. Never replace one we have: a resume's
        // welcome can't change the session.
        if self.cfg.conn.is_empty() {
            if let Some(c) = m["conn"].as_str().filter(|c| valid_conn(c)) {
                self.cfg.conn = c.to_string();
            }
        }
        self.sock = Sock::Up;
        self.ever_up = true;
        // The backoff starts over only once this socket has stayed up
        // `SOCK_STABLE_MS` (tick): a welcome then a quick drop is a failed connect.
        self.up_at = now;
        // A welcome ends any away hold: a resume is back in the seat, and
        // anything else means the seat is gone.
        self.away = None;
        self.ice = serde_json::from_value(m["ice_servers"].clone()).unwrap_or_default();
        self.relay = m["relay"].as_str().unwrap_or("ws").into();
        self.net_every = m["net_stats_ms"]
            .as_f64()
            .filter(|_| !self.cfg.no_net_stats)
            .filter(|ms| *ms > 0.0)
            .map(|ms| ms.clamp(netstats::NET_STATS_MIN_MS, netstats::NET_STATS_MAX_MS));
        self.net_at = now;
        // An edge from before RELAY_MULTI never says it, and drops one
        // silently: then every flush stays per-member frames.
        self.relay_multi = m["relay_multi"].as_bool().unwrap_or(false);
        self.leave_ack = m["leave_ack"].as_bool().unwrap_or(false);
        let resumed = m["resumed"].as_bool().unwrap_or(false);
        let still_in = m["room"]["code"].as_str().map(str::to_string);
        if resumed && self.room.is_none() && still_in.is_some() && still_in == self.left_code {
            // The edge still holds the room this engine left (the leave died
            // with the old socket): leave it again rather than take it back.
            // Once on the edge, whichever of this and a POST lands first.
            // A leave still on its way rides this socket under its own id,
            // so the ack ends it (the POST, if sent, stays the backstop).
            let code = still_in.unwrap_or_default();
            let id = match &self.leaving {
                Some(l) if l.code == code => l.req,
                _ => {
                    self.next_req += 1;
                    self.next_req - 1
                }
            };
            self.reqs.insert(id, Req::Leave);
            self.text(leave_frame(&code, m["room"]["you"].clone(), id, self.left_close));
            let relay = self.relay.clone();
            self.emit(Event::Online { resumed, relay });
            self.pump_queued(None);
            return;
        }
        if resumed {
            if let Ok(room) = serde_json::from_value::<Room>(m["room"].clone()) {
                if self.room.is_none() {
                    // A fresh engine on an old session: learn the room and its members.
                    self.room = Some(room.clone());
                    // It never asked for a topology; a mesh links
                    // everyone either way (a host follows up with `update`).
                    self.entered(Some(Topology::Mesh), &m["room"], now);
                    let others: Vec<u16> = room
                        .members
                        .iter()
                        .filter(|x| x.mid != room.you)
                        .map(|x| x.mid)
                        .collect();
                    self.emit(Event::Resumed { room });
                    for mid in others {
                        self.add_peer(mid, now);
                    }
                    let relay = self.relay.clone();
                    self.emit(Event::Online { resumed, relay });
                    self.pump_queued(None);
                    return;
                }
                let before = self.room.as_ref().map(|r| (r.host, r.host_epoch));
                let changed = before
                    .filter(|(h, e)| room.host_epoch > *e && *h != room.host)
                    .map(|(h, _)| h);
                self.room = Some(room.clone());
                if let (Some(from), true) = (changed, self.cfg.can_host) {
                    // The host changed while we were away.
                    self.emit(Event::HostChanged {
                        from,
                        to: room.host,
                        reason: "missed".into(),
                        room,
                    });
                }
                self.room_changed(&m["room"], now);
                // Signals sent while we were down may be lost: say it again.
                self.announce_all();
                for (_, p) in self.peers.iter_mut() {
                    p.link.set_open(PathId::Ws, true, now);
                }
                for mid in self.peers.keys().copied().collect::<Vec<_>>() {
                    self.kick_unopened(mid, now);
                }
            } else if self.room.is_some() {
                self.left_room();
                self.emit(Event::RoomClosed {
                    reason: "expired".into(),
                });
            }
        } else if self.room.is_some() {
            // The edge forgot us (grace ran out): the room is gone for us.
            self.left_room();
            self.emit(Event::RoomClosed {
                reason: "expired".into(),
            });
        }
        let relay = self.relay.clone();
        self.emit(Event::Online { resumed, relay });
        self.pump_queued(None);
    }

    fn reply(&mut self, m: &Value, now: f64) {
        let Some(id) = m["id"].as_u64().map(|x| x as u32) else {
            if m["t"] == "err" {
                let message = m["message"].as_str().unwrap_or("?").to_string();
                self.emit(Event::Error { message });
            }
            return;
        };
        let kind = self.reqs.remove(&id).unwrap_or(Req::Other);
        if kind == Req::Auth {
            let token = self.auths.remove(&id).flatten();
            let ev = if m["t"] == "ok" {
                self.cfg.player_token = token;
                Event::Authed {
                    req: id,
                    signed_in: m["signed_in"] == true,
                    player_id: m["player_id"].as_str().map(str::to_string),
                    changed: m["changed"] == true,
                }
            } else {
                Event::AuthFailed {
                    req: id,
                    code: AuthErrorCode::parse(m["code"].as_str().unwrap_or("internal")),
                    message: m["message"].as_str().unwrap_or("").into(),
                    retry_after_ms: m["retry_after_ms"].as_u64(),
                }
            };
            self.emit(ev);
            return;
        }
        if kind == Req::Leave {
            // The ack (or a refusal): an `ok` means the edge has it, whatever
            // `left` says (false: a POST or an earlier leave took the seat).
            // A late one (the leave already over) is dropped: the game heard
            // nothing about this request and hears nothing now.
            if self.leaving.as_ref().is_some_and(|l| l.req == id) {
                if m["t"] == "ok" {
                    self.leaving = None;
                    self.leave_landed = Some(true);
                } else {
                    self.post_leave();
                }
            }
            return;
        }
        if kind == Req::Away && m["t"] == "ok" {
            let a = Away {
                reason: m["reason"].as_str().unwrap_or("hint").into(),
                until: m["until"].as_f64().map_or(0, |x| x.max(0.0) as u64),
            };
            let grace_ms = m["grace_ms"].as_u64().unwrap_or(0);
            self.away = Some(a.clone());
            self.emit(Event::AwayHeld {
                req: id,
                reason: a.reason,
                until: a.until,
                grace_ms,
            });
            return;
        }
        if kind == Req::Join {
            let code = m["code"].as_str().unwrap_or("internal");
            let transient = m["t"] == "err" && matches!(code, "internal" | "unavailable");
            match self.joins.get_mut(&id) {
                Some((_, tries)) if transient && *tries < JOIN_RETRIES => {
                    let wait = JOIN_RETRY_MS * 2f64.powi(*tries as i32);
                    *tries += 1;
                    self.reqs.insert(id, Req::Join);
                    self.join_retry.push((now + wait, id));
                    return;
                }
                _ => {
                    self.joins.remove(&id);
                }
            }
        }
        if m["t"] == "err" {
            if let Some(ms) = m["retry_after_ms"].as_u64() {
                self.emit(Event::RateLimited {
                    req: id,
                    retry_after_ms: ms,
                });
            }
            self.emit(Event::Failed {
                req: id,
                code: m["code"].as_str().unwrap_or("internal").into(),
                message: m["message"].as_str().unwrap_or("").into(),
                field: m["field"].as_str().map(str::to_string),
            });
            return;
        }
        if matches!(kind, Req::Create | Req::Join) {
            let Ok(room) = serde_json::from_value::<Room>(m["room"].clone()) else {
                return;
            };
            self.room = Some(room.clone());
            self.entered(self.want, &m["room"], now);
            // The room first, then its peers: games learn who is who from
            // Joined before any PeerConnected arrives.
            let others: Vec<u16> = room
                .members
                .iter()
                .filter(|x| x.mid != room.you)
                .map(|x| x.mid)
                .collect();
            self.emit(if kind == Req::Create {
                Event::Created { req: id, room }
            } else {
                Event::Joined { req: id, room }
            });
            for mid in others {
                self.add_peer(mid, now);
            }
        } else if let Ok(mut room) = serde_json::from_value::<Room>(m["room"].clone()) {
            self.keep_reclaim(&mut room);
            self.room = Some(room);
            self.room_changed(&m["room"], now);
        } else if let Ok(member) = serde_json::from_value::<Member>(m["member"].clone()) {
            if let Some(x) = self
                .room
                .as_mut()
                .and_then(|r| r.members.iter_mut().find(|x| x.mid == member.mid))
            {
                *x = member;
            }
        }
        if kind == Req::Update {
            if let Some(room) = self.room.clone() {
                self.emit(Event::Updated { req: id, room });
            }
        }
    }

    fn left_room(&mut self) {
        self.room = None;
        self.net_ended.clear();
        self.away = None;
        self.topology = Topology::Mesh;
        self.settled = false;
        self.early_announce = None;
        self.refused.clear();
        self.rtc_off.clear();
        let mids: Vec<u16> = self.peers.keys().copied().collect();
        for mid in mids {
            self.drop_peer(mid);
        }
    }

    fn add_peer(&mut self, mid: u16, now: f64) {
        if self.peers.contains_key(&mid) || !self.wants_link(mid) {
            return;
        }
        self.announce(mid);
        let mut link = Link::default();
        link.restrict(&self.cfg.paths, now);
        link.set_open(PathId::Ws, self.online(), now);
        self.peers.insert(
            mid,
            Peer {
                link,
                connected: false,
                pcs: BTreeMap::new(),
                stats: LinkStats::new(now),
            },
        );
        if self.cfg.no_webrtc {
            self.say_no_webrtc(mid);
        } else if !self.rtc_off.contains(&mid) {
            for path in self.webrtc_paths() {
                self.peers.get_mut(&mid).unwrap().pcs.insert(
                    path,
                    Pc {
                        gen: 0,
                        phase: PcPhase::Waiting { retry_at: now },
                        failures: 0,
                        covered: 0,
                        lost_at: None,
                        info: None,
                    },
                );
            }
        }
        self.flush_link(mid, now);
    }

    fn webrtc_paths(&self) -> Vec<PathId> {
        // No relay credentials: only a direct attempt (host/STUN candidates).
        let all = if self.relay == "turn" {
            vec![PathId::Turn, PathId::Direct]
        } else {
            vec![PathId::Direct]
        };
        all.into_iter().filter(|p| self.allowed(*p)).collect()
    }

    fn drop_peer(&mut self, mid: u16) {
        // A link that ends while we stay in the room: its last numbers go in
        // the next report (none once we're out of the room: left_room clears it first).
        let stash = self.net_every.is_some() && self.reports_link(mid);
        if let Some(mut p) = self.peers.remove(&mid) {
            if stash && self.net_ended.len() < netstats::MAX_ENDED {
                let webrtc = !p.pcs.is_empty();
                let e = p.stats.report(mid, &mut p.link, self.clock, true, webrtc);
                self.net_ended.push(e);
            }
            for path in p.pcs.keys() {
                self.out.push_back(Action::ClosePc { mid, path: *path });
            }
        }
    }

    /// The lower member id offers on every path of a pair.
    fn offerer(&self, mid: u16) -> bool {
        self.me().is_some_and(|me| me < mid)
    }

    fn ice_for(&self, path: PathId) -> (Vec<IceServer>, bool) {
        match path {
            PathId::Turn => (self.ice.clone(), true),
            // Direct: host and server-reflexive candidates only.
            _ => (
                self.ice
                    .iter()
                    .filter_map(|s| {
                        let urls: Vec<String> = s
                            .urls
                            .iter()
                            .filter(|u| u.starts_with("stun:"))
                            .cloned()
                            .collect();
                        (!urls.is_empty()).then(|| IceServer {
                            urls,
                            username: None,
                            credential: None,
                        })
                    })
                    .collect(),
                false,
            ),
        }
    }

    fn pc_timers(&mut self, mid: u16, now: f64) {
        // Until the topology is known, only links that involve the host start.
        let offerer = self.offerer(mid) && (self.settled || self.involves_host(mid));
        let online = self.online();
        let Some(p) = self.peers.get(&mid) else {
            return;
        };
        let mut todo = Vec::new();
        for (path, pc) in &p.pcs {
            match pc.phase {
                PcPhase::Waiting { retry_at } if offerer && online && now >= retry_at => {
                    todo.push((*path, true))
                }
                PcPhase::Connecting { since } if now - since > Self::open_timeout(pc, now) => {
                    todo.push((*path, false))
                }
                _ => {}
            }
        }
        for (path, start) in todo {
            if start {
                self.start_pc(mid, path, None, now);
            } else {
                let gen = self.peers[&mid].pcs[&path].gen;
                self.on_pc_closed(mid, path, gen, now);
            }
        }
    }

    /// How long an attempt may take to open: shorter while the path is
    /// recovering from an outage (`PC_RECOVER_MS`).
    fn open_timeout(pc: &Pc, now: f64) -> f64 {
        if pc.lost_at.is_some_and(|t| now - t < PC_RECOVER_MS) {
            PC_RECOVER_OPEN_MS
        } else {
            PC_OPEN_TIMEOUT_MS
        }
    }

    /// After a resume (ours or theirs), get every unopened WebRTC path going
    /// again now: signals sent while one side was away may be lost. The
    /// offerer restarts; the answerer asks it to.
    fn kick_unopened(&mut self, mid: u16, now: f64) {
        if self.cfg.no_webrtc {
            return;
        }
        let offerer = self.offerer(mid);
        let Some(p) = self.peers.get_mut(&mid) else {
            return;
        };
        let mut ask = Vec::new();
        for (path, pc) in p.pcs.iter_mut() {
            if pc.phase == PcPhase::Open {
                continue;
            }
            if offerer {
                pc.phase = PcPhase::Waiting { retry_at: now };
                // `covered` stays: a path another one covers stays on the
                // slow schedule across socket resumes.
                pc.failures = 0;
            } else {
                ask.push(*path);
            }
        }
        for path in ask {
            self.on_pc_signal(
                mid,
                path,
                self.peers[&mid].pcs[&path].gen,
                json!({"type": "restart"}),
            );
        }
    }

    fn start_pc(&mut self, mid: u16, path: PathId, gen: Option<u32>, now: f64) {
        let offerer = gen.is_none();
        let (ice, relay_only) = self.ice_for(path);
        let Some(p) = self.peers.get_mut(&mid) else {
            return;
        };
        let pc = p.pcs.entry(path).or_insert(Pc {
            gen: 0,
            phase: PcPhase::Waiting { retry_at: now },
            failures: 0,
            covered: 0,
            lost_at: None,
            info: None,
        });
        pc.gen = gen.unwrap_or(pc.gen + 1);
        pc.phase = PcPhase::Connecting { since: now };
        pc.info = None;
        let g = pc.gen;
        self.out.push_back(Action::ClosePc { mid, path });
        self.out.push_back(Action::CreatePc {
            mid,
            path,
            gen: g,
            offerer,
            ice,
            relay_only,
        });
    }

    fn on_signal(&mut self, from: u16, data: &Value, now: f64) {
        let path = match data["pc"].as_str() {
            Some("turn") => PathId::Turn,
            Some("direct") => PathId::Direct,
            Some("net") => return self.on_announce(from, data, now),
            Some("none") => {
                if self.peers.contains_key(&from) {
                    self.on_no_webrtc(from, now);
                } else {
                    // Before its member_joined: remembered for add_peer.
                    self.rtc_off.insert(from);
                }
                return;
            }
            _ => return,
        };
        let gen = data["gen"].as_u64().unwrap_or(0) as u32;
        if !self.peers.contains_key(&from) {
            // A signal can beat member_joined; the room says who is here.
            if !self
                .room
                .as_ref()
                .is_some_and(|r| r.members.iter().any(|m| m.mid == from))
            {
                return;
            }
            self.add_peer(from, now);
            if !self.peers.contains_key(&from) {
                // Not a link in this room's topology (a member on a mesh
                // build offering to us in a star): don't answer.
                return;
            }
        }
        if self.cfg.no_webrtc || !self.allowed(path) || self.rtc_off.contains(&from) {
            return;
        }
        if data["type"] == "restart" {
            if self.offerer(from) {
                if let Some(pc) = self.peers.get_mut(&from).and_then(|p| p.pcs.get_mut(&path)) {
                    if pc.phase != PcPhase::Open {
                        pc.phase = PcPhase::Waiting { retry_at: now };
                        pc.failures = 0;
                    }
                }
            }
            return;
        }
        let known = self.peers[&from].pcs.get(&path).map(|p| p.gen);
        let is_offer = data["type"] == "offer";
        if is_offer
            && !self.offerer(from)
            && known.is_none_or(|k| {
                gen > k
                    || matches!(self.peers[&from].pcs[&path].phase, PcPhase::Waiting { .. })
                        && gen >= k
            })
        {
            self.start_pc(from, path, Some(gen), now);
        }
        if self.peers[&from].pcs.get(&path).map(|p| p.gen) == Some(gen) {
            // An older engine's candidates and descriptions get the same
            // rules on the way in (crate::cand).
            if let Some(signal) = crate::cand::filter_signal(data.clone()) {
                self.out.push_back(Action::PcSignal {
                    mid: from,
                    path,
                    gen,
                    signal,
                });
            }
        }
    }

    // ── Topology ──

    fn is_host(&self) -> bool {
        self.room.as_ref().is_some_and(|r| r.you == r.host)
    }
    /// Is `mid` the host, or are we?
    fn involves_host(&self, mid: u16) -> bool {
        self.room
            .as_ref()
            .is_some_and(|r| r.you == r.host || mid == r.host)
    }
    /// Does this room's topology give us a link to `mid`?
    fn wants_link(&self, mid: u16) -> bool {
        self.topology == Topology::Mesh || self.involves_host(mid)
    }

    /// The members a send to `to` goes to; in a star, a member we have no
    /// link to is refused out loud (once per member per room).
    fn targets(&mut self, to: u16) -> Vec<u16> {
        if to == BROADCAST {
            return self.peers.keys().copied().collect();
        }
        if self.topology == Topology::Star && !self.peers.contains_key(&to) {
            let known = self
                .room
                .as_ref()
                .is_some_and(|r| r.members.iter().any(|m| m.mid == to));
            let me = self.me();
            if known && me != Some(to) && self.refused.insert(to) {
                let host = self.room.as_ref().map_or(0, |r| r.host);
                self.emit(Event::Error {
                    message: format!(
                        "no link to member {to}: this room is a star (topology \"star\"), so members link only to the host (member {host}); send to the host and have it forward"
                    ),
                });
            }
        }
        vec![to]
    }

    /// Just came into a room (created, joined, or a fresh engine resuming).
    fn entered(&mut self, want: Option<Topology>, raw: &Value, now: f64) {
        self.entered_at = now;
        self.left_code = None;
        self.refused.clear();
        // Until the host announces, a member without a choice holds a mesh
        // (its member-to-member offers wait; see `pc_timers`).
        self.topology = want.unwrap_or(Topology::Mesh);
        self.settled = false;
        if let Some(t) = raw.get("topology").filter(|t| !t.is_null()) {
            self.topology = Topology::parse(t);
            self.settled = true;
        } else if self.is_host() {
            // The creator decides: a star unless the game asked for a mesh.
            self.topology = want.unwrap_or(Topology::Star);
            self.settled = true;
        } else if let Some((from, t)) = self.early_announce.take() {
            if self.room.as_ref().is_some_and(|r| r.host == from) {
                self.topology = t;
                self.settled = true;
            }
        }
        self.early_announce = None;
    }

    /// The room changed (`room_updated`, a resume, an update's reply): follow
    /// its topology if it states one, and keep links right if its host changed.
    fn room_changed(&mut self, raw: &Value, now: f64) {
        if let Some(t) = raw.get("topology").filter(|t| !t.is_null()) {
            self.topology = Topology::parse(t);
            self.settled = true;
        }
        self.reconcile(now);
    }

    fn settle(&mut self, t: Topology, now: f64) {
        self.topology = t;
        self.settled = true;
        self.reconcile(now);
    }

    /// A host's topology announcement.
    fn on_announce(&mut self, from: u16, data: &Value, now: f64) {
        let t = Topology::parse(&data["topology"]);
        match self.room.as_ref().map(|r| r.host) {
            None => self.early_announce = Some((from, t)),
            Some(host) if host == from && host != self.me().unwrap_or(0) => {
                if !self.settled || self.topology != t {
                    self.settle(t, now);
                }
            }
            _ => {}
        }
    }

    /// Make the links match the topology: add the missing ones (and have
    /// their offerer start now), drop the ones it doesn't have. Also how a
    /// star rebuilds around a new host, should the room's host change.
    fn reconcile(&mut self, now: f64) {
        let Some(room) = self.room.as_ref() else {
            return;
        };
        let me = room.you;
        let members: Vec<u16> = room
            .members
            .iter()
            .map(|m| m.mid)
            .filter(|m| *m != me)
            .collect();
        for mid in self.peers.keys().copied().collect::<Vec<_>>() {
            if !self.wants_link(mid) {
                self.drop_peer(mid);
            }
        }
        for mid in members {
            if self.wants_link(mid) && !self.peers.contains_key(&mid) {
                self.add_peer(mid, now);
                // Its offers may have gone unanswered while we had no link.
                self.kick_unopened(mid, now);
            }
        }
    }

    /// The host tells a member the room's topology (members ignore the
    /// others'; engines from before topologies ignore it entirely).
    fn announce(&mut self, mid: u16) {
        if self.is_host() && self.online() {
            let t = self.topology.as_str();
            self.text(json!({"t": "signal", "to": mid, "data": {"pc": "net", "topology": t}}));
        }
    }
    fn announce_all(&mut self) {
        for mid in self.peers.keys().copied().collect::<Vec<_>>() {
            self.announce(mid);
        }
    }

    /// Route the link's due datagrams onto their paths and surface its events.
    fn flush_link(&mut self, mid: u16, now: f64) {
        let Some((ws, events)) = self.poll_link(mid, now) else {
            return;
        };
        if matches!(self.sock, Sock::Up) && !ws.is_empty() {
            for f in relay_frames(mid, ws) {
                self.out.push_back(Action::SendBinary(f));
            }
        }
        self.link_events(mid, events);
    }

    /// Whether a flush to `n` members frames their ws relay traffic together
    /// (`flush_links`): only when the edge takes `RELAY_MULTI` and there are
    /// at least two. Otherwise each link flushes on its own, as always.
    fn multi_flush(&self, n: usize) -> bool {
        self.relay_multi && n >= 2 && matches!(self.sock, Sock::Up)
    }

    /// `flush_link` for several members at once. Where the edge takes
    /// `RELAY_MULTI`, their ws relay frames are built together
    /// (`relay_multi_frames`), so an unreliable frame several of them get
    /// alike goes up once; otherwise each link flushes on its own.
    fn flush_links(&mut self, mids: &[u16], now: f64) {
        if !self.multi_flush(mids.len()) {
            for &mid in mids {
                self.flush_link(mid, now);
            }
            return;
        }
        let mut ws_out: Vec<(u16, Vec<Vec<u8>>)> = Vec::with_capacity(mids.len());
        let mut link_events: Vec<(u16, Vec<LinkEvent>)> = Vec::with_capacity(mids.len());
        for &mid in mids {
            if let Some((ws, events)) = self.poll_link(mid, now) {
                ws_out.push((mid, ws));
                link_events.push((mid, events));
            }
        }
        for f in relay_multi_frames(ws_out) {
            self.out.push_back(Action::SendBinary(f));
        }
        for (mid, events) in link_events {
            self.link_events(mid, events);
        }
    }

    /// One link's due datagrams: those for WebRTC paths are queued here, the
    /// ws relay's are returned, with the link's events.
    fn poll_link(&mut self, mid: u16, now: f64) -> Option<(Vec<Vec<u8>>, Vec<LinkEvent>)> {
        let p = self.peers.get_mut(&mid)?;
        let datagrams = p.link.poll(now);
        let mut events = Vec::new();
        while let Some(e) = p.link.next_event() {
            if let LinkEvent::Switched { from, to, .. } = &e {
                p.stats.switched(*from, *to, now);
            }
            events.push(e);
        }
        p.stats.observe(&p.link, now);
        if !p.connected && p.link.connected_at.is_some() {
            p.connected = true;
            events.insert(
                0,
                LinkEvent::Switched {
                    from: p.link.current(),
                    to: p.link.current(),
                    rtt: None,
                },
            );
        }
        let mut ws: Vec<Vec<u8>> = Vec::new();
        let holes = self.blackholed;
        for (path, d) in datagrams {
            if holes[path as usize] {
                continue;
            }
            match path {
                PathId::Ws => ws.push(d),
                _ => self.out.push_back(Action::PcSend {
                    mid,
                    path,
                    bytes: d,
                }),
            }
        }
        Some((ws, events))
    }

    /// Surface one link's events.
    fn link_events(&mut self, mid: u16, events: Vec<LinkEvent>) {
        for e in events {
            match e {
                LinkEvent::Message { reliable, bytes } => self.emit(Event::Message {
                    from: mid,
                    reliable,
                    bytes,
                }),
                LinkEvent::Switched { from, to, .. } if from == to => {
                    self.emit(Event::PeerConnected { mid, path: to })
                }
                LinkEvent::Switched { from, to, rtt } => {
                    self.emit(Event::PathChanged { mid, from, to, rtt })
                }
            }
        }
    }
}

/// Pack the datagrams one flush has for `mid`'s ws relay path into as few
/// relay frames as fit, in order.
///
/// Coalescing is per link and per flush only: nothing is held back for a
/// later flush. The two delivery classes never share a frame: ARQ traffic
/// (reliable data and its acks) goes in one run of frames, unreliable
/// messages and link probes (pings, pongs) in another, so a frame the relay
/// drops never takes the other class with it. Within a class the order is
/// kept, and the class whose first datagram came first goes first.
///
/// Losing one coalesced unreliable frame (the relay drops whole frames over
/// its per-sender budget) loses every unreliable message in it; that is
/// accepted: unreliable means the game copes with loss, and one frame
/// instead of many is what keeps the sender under the budget. Reliable data
/// in a dropped frame is resent by the ARQ.
///
/// A frame's payload stays within `MAX_RELAY_PAYLOAD` and a bundle within
/// `MAX_BUNDLE_COUNT` datagrams; more becomes several frames. A frame of one
/// datagram is a plain `RELAY_FRAME`, byte for byte what a lone send was
/// before. A single datagram too big for the relay goes out alone as before
/// (the edge drops it; the ARQ fragments reliable data well below that).
fn relay_frames(mid: u16, datagrams: Vec<Vec<u8>>) -> Vec<Vec<u8>> {
    relay_chunks(datagrams)
        .iter()
        .map(|chunk| relay_frame(mid, chunk))
        .collect()
}

/// `relay_frames`' split, before framing: the datagrams of each frame.
fn relay_chunks(datagrams: Vec<Vec<u8>>) -> Vec<Vec<Vec<u8>>> {
    let arq = |d: &[u8]| matches!(d.first(), Some(&REL) | Some(&ACK));
    let mut classes: [Vec<Vec<u8>>; 2] = [Vec::new(), Vec::new()];
    let mut first: Option<usize> = None;
    for d in datagrams {
        let c = arq(&d) as usize;
        first.get_or_insert(c);
        classes[c].push(d);
    }
    let order = match first {
        Some(1) => [1, 0],
        _ => [0, 1],
    };
    let mut frames: Vec<Vec<Vec<u8>>> = Vec::new();
    for c in order {
        let mut chunk: Vec<Vec<u8>> = Vec::new();
        // The bundle payload so far: its count byte plus each [len][bytes].
        let mut size = 1;
        for d in std::mem::take(&mut classes[c]) {
            let add = 2 + d.len();
            if !chunk.is_empty()
                && (chunk.len() >= MAX_BUNDLE_COUNT || size + add > MAX_RELAY_PAYLOAD)
            {
                frames.push(std::mem::take(&mut chunk));
                size = 1;
            }
            size += add;
            chunk.push(d);
        }
        if !chunk.is_empty() {
            frames.push(chunk);
        }
    }
    frames
}

/// The ws relay frames of one flush to several members, on an edge that
/// takes `RELAY_MULTI`. Each member's datagrams split as `relay_frames`
/// does. A member's first frame of its unreliable class, when every
/// datagram in it is an unreliable message (`UNREL`: no pings, pongs,
/// reliable data or acks), is shared: when two or more members would get
/// it byte for byte alike, it goes up once, as a `RELAY_MULTI` listing them
/// (at most `RELAY_MULTI_MAX` a frame), where the first of them had it, and
/// the edge hands each the plain frame it would have got. Only the first of
/// the class, so no member's unreliable frames change order; the ARQ class
/// is independent of it, as in `relay_frames`. Everything else stays the
/// member's own frame, in its order.
fn relay_multi_frames(ws_out: Vec<(u16, Vec<Vec<u8>>)>) -> Vec<Vec<u8>> {
    let arq = |d: &[u8]| matches!(d.first(), Some(&REL) | Some(&ACK));
    // Each member's frames as (kind, payload, shareable).
    let mut per: Vec<(u16, Vec<(u8, Vec<u8>, bool)>)> = Vec::with_capacity(ws_out.len());
    for (mid, ws) in ws_out {
        let mut first_unrel = true;
        let frames = relay_chunks(ws)
            .into_iter()
            .map(|chunk| {
                let class_unrel = !chunk.first().is_some_and(|d| arq(d));
                let share = class_unrel
                    && first_unrel
                    && chunk.iter().all(|d| d.first() == Some(&UNREL));
                if class_unrel {
                    first_unrel = false;
                }
                let mut f = relay_frame(mid, &chunk);
                let kind = f[0];
                f.drain(..3);
                (kind, f, share)
            })
            .collect();
        per.push((mid, frames));
    }
    // The members each shareable frame goes to.
    // (members, sent yet)
    let mut groups: HashMap<(u8, &[u8]), (Vec<u16>, bool)> = HashMap::new();
    for (mid, frames) in &per {
        for (kind, payload, share) in frames {
            if *share {
                groups.entry((*kind, payload.as_slice())).or_default().0.push(*mid);
            }
        }
    }
    let plain = |kind: u8, to: u16, payload: &[u8]| {
        let mut f = Vec::with_capacity(3 + payload.len());
        f.push(kind);
        f.extend_from_slice(&to.to_be_bytes());
        f.extend_from_slice(payload);
        f
    };
    let mut out = Vec::new();
    for (mid, frames) in &per {
        for (kind, payload, share) in frames {
            let key = (*kind, payload.as_slice());
            let Some((mids, sent)) = groups.get_mut(&key).filter(|g| *share && g.0.len() >= 2)
            else {
                out.push(plain(*kind, *mid, payload));
                continue;
            };
            // Sent with the first member that had it.
            if std::mem::replace(sent, true) {
                continue;
            }
            // A hard check, whatever chose it: a RELAY_MULTI carries
            // unreliable messages only, never reliable data, an ack, a
            // ping or a pong. Anything else goes as per-member frames.
            if !multi_payload_unreliable(*kind, payload) {
                for m in mids.iter() {
                    out.push(plain(*kind, *m, payload));
                }
                continue;
            }
            for list in mids.chunks(RELAY_MULTI_MAX) {
                if let [one] = list {
                    out.push(plain(*kind, *one, payload));
                    continue;
                }
                let mut f = Vec::with_capacity(3 + 2 * list.len() + payload.len());
                f.push(RELAY_MULTI);
                f.push(*kind);
                f.push(list.len() as u8);
                for m in list {
                    f.extend_from_slice(&m.to_be_bytes());
                }
                f.extend_from_slice(payload);
                out.push(f);
            }
        }
    }
    out
}

/// Whether a relay payload of `kind` holds unreliable messages (`UNREL`)
/// only: a `RELAY_FRAME`'s one datagram, or every datagram of a
/// `RELAY_BUNDLE` (`[n]{[len u16 LE][bytes]}`, read in full; a malformed one
/// is not). The last check before anything goes up as a `RELAY_MULTI`.
fn multi_payload_unreliable(kind: u8, payload: &[u8]) -> bool {
    match kind {
        RELAY_FRAME => payload.first() == Some(&UNREL),
        RELAY_BUNDLE => {
            let Some((&n, mut rest)) = payload.split_first() else {
                return false;
            };
            if n == 0 {
                return false;
            }
            for _ in 0..n {
                if rest.len() < 2 {
                    return false;
                }
                let len = u16::from_le_bytes([rest[0], rest[1]]) as usize;
                rest = &rest[2..];
                if rest.len() < len || rest.first() != Some(&UNREL) {
                    return false;
                }
                rest = &rest[len..];
            }
            rest.is_empty()
        }
        _ => false,
    }
}

/// One relay frame to `mid`: `RELAY_FRAME` for one datagram, else a
/// `RELAY_BUNDLE` (`[0x02][to][n]{[len u16 LE][bytes]}`).
fn relay_frame(mid: u16, chunk: &[Vec<u8>]) -> Vec<u8> {
    if let [one] = chunk {
        let mut f = Vec::with_capacity(one.len() + 3);
        f.push(RELAY_FRAME);
        f.extend_from_slice(&mid.to_be_bytes());
        f.extend_from_slice(one);
        return f;
    }
    let len: usize = chunk.iter().map(|d| 2 + d.len()).sum();
    let mut f = Vec::with_capacity(4 + len);
    f.push(RELAY_BUNDLE);
    f.extend_from_slice(&mid.to_be_bytes());
    f.push(chunk.len() as u8);
    for d in chunk {
        f.extend_from_slice(&(d.len() as u16).to_le_bytes());
        f.extend_from_slice(d);
    }
    f
}

/// A `leave` for one seat of a room, on the socket.
fn leave_frame(code: &str, mid: Value, id: u32, close: bool) -> Value {
    let mut v = json!({"t": "leave", "code": code, "mid": mid, "id": id});
    if close {
        v["close"] = json!(true);
    }
    v
}

#[cfg(test)]
mod tests;

/// A conn the edge may name in a welcome (PROTOCOL.md "Connecting"):
/// 16-64 of `[A-Za-z0-9_-]`, so it goes into a URL as it is.
fn valid_conn(c: &str) -> bool {
    (16..=64).contains(&c.len())
        && c.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// A fresh random conn of the engine's own (18 of `[A-Za-z0-9_-]`, 108
/// bits). Not needed against an edge that mints: leave `Config::conn` empty.
pub fn new_conn_id() -> String {
    let mut b = [0u8; 18];
    let _ = getrandom::fill(&mut b);
    b.iter()
        .map(|x| {
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_"[(*x & 63) as usize]
                as char
        })
        .collect()
}

/// A random seed for the reconnect jitter (never 0: xorshift would stay 0).
fn seed() -> u64 {
    let mut b = [0u8; 8];
    let _ = getrandom::fill(&mut b);
    u64::from_le_bytes(b) | 1
}
