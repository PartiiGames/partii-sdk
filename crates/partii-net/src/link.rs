//! A link to one peer: up to three paths (ws relay, TURN, direct), each
//! pinged and measured, with traffic on the best healthy one.
//!
//! - Play starts on whatever is open first (the ws relay is open the moment
//!   both peers are in the room).
//! - A better path takes over only when it scores better by ≥10% and ≥5 ms
//!   for a full second. Score = RTT, plus `WS_PENALTY_MS` for the ws relay,
//!   so a healthy WebRTC path wins unless it is clearly slower.
//! - A WebRTC path quiet past `suspect_after` (400 ms on a steady path,
//!   up to `SUSPECT_MAX_MS` on one that has been stalling) hands play to a
//!   stand-in until it answers again; one quiet past `dead_after` (1 s, or
//!   its learned stall plus two pings) loses traffic for good, and gets it
//!   back only after answering for `REPROMOTE_HOLD_MS`.
//! - Reliable messages ride the link's ARQ, so a switch never loses or
//!   reorders them.
//!
//! Sans-IO: the driver feeds datagrams and open/close changes in, and sends
//! what `poll` returns.

use crate::arq::{self, Ack, Fragment};
use std::collections::VecDeque;

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
#[serde(rename_all = "lowercase")]
pub enum PathId {
    Ws = 0,
    Turn = 1,
    Direct = 2,
}

impl PathId {
    pub const ALL: [PathId; 3] = [PathId::Ws, PathId::Turn, PathId::Direct];
    pub fn name(self) -> &'static str {
        match self {
            PathId::Ws => "ws",
            PathId::Turn => "turn",
            PathId::Direct => "direct",
        }
    }
}

pub const PING_MS: f64 = 250.0;
pub const DEAD_MS: f64 = 1000.0;
/// The ws relay costs an edge request per packet, so while it is not
/// carrying play it is pinged rarely (the session socket has its own
/// keepalive) and judged over a longer window.
pub const WS_IDLE_PING_MS: f64 = 2000.0;
pub const WS_IDLE_DEAD_MS: f64 = 6000.0;
pub const SWITCH_HOLD_MS: f64 = 1000.0;
/// Leaving the ws relay for WebRTC needs less proof (the relay is the
/// expensive last rung, and a flap back costs nothing but a few packets).
pub const LEAVE_WS_HOLD_MS: f64 = 250.0;
/// The ws relay is the last rung: every packet is an edge request and it
/// rides TCP. Score it this much worse so play leaves it for any healthy
/// WebRTC path that is not clearly slower.
pub const WS_PENALTY_MS: f64 = 25.0;
/// A WebRTC path that has not answered a ping for this long is suspect:
/// pongs come every `PING_MS` while it is healthy, so this is one missed
/// pong plus jitter. Until it answers again (or `DEAD_MS` fails it over),
/// play rides the ws relay, so a dead path costs ~0.4 s of play, not 1 s+.
pub const SUSPECT_MS: f64 = 400.0;
/// A path that stalls now and then (phone Wi-Fi, LTE handoffs) earns a
/// longer suspect window: the longest recent gap between its pongs plus
/// this margin (one more ping, so a lost pong after a stall is covered), up
/// to `SUSPECT_MAX_MS`. The peak decays by `GAP_PEAK_DECAY` per pong (to
/// ~60% after a minute without stalls), so a steady path goes back to
/// `SUSPECT_MS`.
pub const SUSPECT_MARGIN_MS: f64 = 250.0;
pub const SUSPECT_MAX_MS: f64 = 1100.0;
pub const GAP_PEAK_DECAY: f64 = 0.998;
/// A WebRTC path is dead (play switches off it for good) after `DEAD_MS`
/// without a pong, or, on a path that has been stalling, its recent peak
/// gap plus two pings (two missed pongs past its worst normal stall), up to
/// `DEAD_MAX_MS`. Play does not wait for that: the stand-in has it from
/// `suspect_after`.
pub const DEAD_MAX_MS: f64 = 2500.0;
/// Play goes back to a path it switched off as dead within the last
/// `REPROMOTE_WINDOW_MS` only after it has answered (and scored better) for
/// `REPROMOTE_HOLD_MS`, so a path that keeps dying does not flap. Each
/// further death within `REPROMOTE_FORGET_MS` doubles the window (up to
/// `REPROMOTE_WINDOW_MAX_MS`), and while it runs any other healthy path is
/// preferred to it.
pub const REPROMOTE_WINDOW_MS: f64 = 10_000.0;
pub const REPROMOTE_WINDOW_MAX_MS: f64 = 120_000.0;
pub const REPROMOTE_FORGET_MS: f64 = 180_000.0;
pub const REPROMOTE_HOLD_MS: f64 = 1500.0;
/// After a stall (a pong gap past `SUSPECT_MS`) a path's RTT runs high for
/// a while (queues drain, SCTP backs off), so for `SETTLE_MS` play does not
/// leave it just because another path scores better: that swapped turn and
/// direct after every stall on the Fly jitter run.
pub const SETTLE_MS: f64 = 3000.0;

pub(crate) const PING: u8 = 0x10;
pub(crate) const PONG: u8 = 0x11;
pub(crate) const UNREL: u8 = 0x20;
pub(crate) const REL: u8 = 0x30;
pub(crate) const ACK: u8 = 0x31;

#[derive(Debug, Clone, Default)]
pub struct PathState {
    pub open: bool,
    /// Smoothed round trip (ms) once a pong has come back.
    pub rtt: Option<f64>,
    pub last_pong: Option<f64>,
    last_ping: f64,
    ping_seq: u32,
    pub pings: u64,
    pub pongs: u64,
    /// The longest recent gap between pongs (ms), decaying (`GAP_PEAK_DECAY`).
    pub gap_peak: f64,
    /// When the last pong gap past `SUSPECT_MS` ended.
    pub stalled_at: Option<f64>,
    /// Raw round trips (ms) since the last net-stats report took them
    /// (`netstats.rs`), at most `RTT_SAMPLES_MAX` (later ones overwrite).
    pub(crate) samples: Vec<f32>,
}

/// How many raw RTT samples a path keeps between two net-stats reports.
pub const RTT_SAMPLES_MAX: usize = 512;

impl PathState {
    pub fn healthy(&self, now: f64) -> bool {
        self.healthy_within(now, DEAD_MS)
    }
    fn healthy_within(&self, now: f64, dead: f64) -> bool {
        self.open && self.last_pong.is_some_and(|t| now - t < dead)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum LinkEvent {
    Message {
        reliable: bool,
        bytes: Vec<u8>,
    },
    Switched {
        from: PathId,
        to: PathId,
        rtt: Option<f64>,
    },
}

pub struct Link {
    pub paths: [PathState; 3],
    current: PathId,
    candidate: Option<(PathId, f64)>,
    tx: arq::Sender,
    rx: arq::Receiver,
    out: VecDeque<(PathId, Vec<u8>)>,
    unrel: VecDeque<Vec<u8>>,
    events: VecDeque<LinkEvent>,
    /// Ever had a usable path (the peer counts as connected from then on).
    pub connected_at: Option<f64>,
    /// Paths this link may use (`Config::paths`); a path left out never
    /// opens and its datagrams are ignored.
    allowed: [bool; 3],
    /// When play last moved onto the ws relay (it is judged by its idle
    /// window until it answers a ping sent after that).
    ws_since: f64,
    /// When play last switched off each path because it went quiet.
    demoted_at: [f64; 3],
    demotions: [u32; 3],
    /// Times play took a stand-in while the current path was suspect
    /// (`stand_in`), when the one in progress began, and the total time
    /// spent on stand-ins (ms). For stats.
    pub detours: u64,
    detour_from: Option<f64>,
    pub detour_ms: f64,
}

impl Default for Link {
    fn default() -> Self {
        Self {
            paths: Default::default(),
            current: PathId::Ws,
            candidate: None,
            tx: arq::Sender::default(),
            rx: arq::Receiver::default(),
            out: VecDeque::new(),
            unrel: VecDeque::new(),
            events: VecDeque::new(),
            connected_at: None,
            ws_since: f64::NEG_INFINITY,
            demoted_at: [f64::NEG_INFINITY; 3],
            demotions: [0; 3],
            detours: 0,
            detour_from: None,
            detour_ms: 0.0,
            allowed: [true; 3],
        }
    }
}

impl Link {
    pub fn current(&self) -> PathId {
        self.current
    }
    pub fn path(&self, p: PathId) -> &PathState {
        &self.paths[p as usize]
    }
    /// Is path `p` alive, judged by its own ping cadence?
    fn alive(&self, p: PathId, now: f64) -> bool {
        // An idle ws relay is pinged every WS_IDLE_PING_MS: right after play
        // fails over to it, its last pong is that old, which is no sign of
        // trouble (it was a second failover onto a dying path).
        let idle = self.current != PathId::Ws
            || self
                .path(PathId::Ws)
                .last_pong
                .is_some_and(|t| t < self.ws_since);
        let dead = if p == PathId::Ws && idle {
            WS_IDLE_DEAD_MS
        } else if p == PathId::Ws {
            DEAD_MS
        } else {
            self.dead_after(p)
        };
        self.path(p).healthy_within(now, dead)
    }
    fn path_mut(&mut self, p: PathId) -> &mut PathState {
        &mut self.paths[p as usize]
    }
    /// The raw RTT samples path `p` measured since the last call.
    pub fn take_rtt_samples(&mut self, p: PathId) -> Vec<f32> {
        std::mem::take(&mut self.path_mut(p).samples)
    }
    pub fn retransmits(&self) -> u64 {
        self.tx.retransmits
    }
    pub fn pending_reliable(&self) -> usize {
        self.tx.in_flight()
    }

    /// Use only these paths (an empty list allows all). For probes and
    /// tests that measure one path on its own.
    pub fn restrict(&mut self, only: &[PathId], now: f64) {
        for p in PathId::ALL {
            let ok = only.is_empty() || only.contains(&p);
            if !ok {
                self.set_open(p, false, now);
            }
            self.allowed[p as usize] = ok;
        }
    }
    pub fn allows(&self, p: PathId) -> bool {
        self.allowed[p as usize]
    }

    pub fn set_open(&mut self, p: PathId, open: bool, now: f64) {
        if open && !self.allowed[p as usize] {
            return;
        }
        let s = self.path_mut(p);
        if s.open == open {
            return;
        }
        s.open = open;
        if open {
            // Ping at once so the path gets measured quickly.
            s.last_ping = f64::NEG_INFINITY;
        } else {
            s.last_pong = None;
            s.rtt = None;
            s.gap_peak = 0.0;
        }
        self.select(now);
    }

    pub fn send(&mut self, reliable: bool, bytes: &[u8]) {
        if reliable {
            self.tx.send(bytes);
        } else {
            self.unrel.push_back(bytes.to_vec());
        }
    }

    pub fn next_event(&mut self) -> Option<LinkEvent> {
        self.events.pop_front()
    }

    /// Take one datagram that arrived on path `p`.
    pub fn on_datagram(&mut self, p: PathId, d: &[u8], now: f64) {
        if !self.allowed[p as usize] {
            return;
        }
        let Some((&kind, body)) = d.split_first() else {
            return;
        };
        match kind {
            PING if body.len() == 12 => {
                let mut pong = vec![PONG];
                pong.extend_from_slice(body);
                self.out.push_back((p, pong));
            }
            PONG if body.len() == 12 => {
                let sent = f64::from_le_bytes(body[4..12].try_into().unwrap());
                let sample = (now - sent).max(0.0);
                let s = self.path_mut(p);
                s.pongs += 1;
                if let Some(prev) = s.last_pong {
                    s.gap_peak = (now - prev).max(s.gap_peak * GAP_PEAK_DECAY);
                    if now - prev > SUSPECT_MS {
                        s.stalled_at = Some(now);
                    }
                }
                if s.samples.len() < RTT_SAMPLES_MAX {
                    s.samples.push(sample as f32);
                } else {
                    let i = (s.pongs as usize) % RTT_SAMPLES_MAX;
                    s.samples[i] = sample as f32;
                }
                s.last_pong = Some(now);
                s.rtt = Some(match s.rtt {
                    None => sample,
                    Some(r) => 0.8 * r + 0.2 * sample,
                });
                self.select(now);
            }
            UNREL => self.events.push_back(LinkEvent::Message {
                reliable: false,
                bytes: body.to_vec(),
            }),
            REL if body.len() >= 5 => {
                let seq = u32::from_le_bytes(body[0..4].try_into().unwrap());
                let f = Fragment {
                    seq,
                    flags: body[4],
                    payload: body[5..].to_vec(),
                };
                for m in self.rx.on_data(f) {
                    self.events.push_back(LinkEvent::Message {
                        reliable: true,
                        bytes: m,
                    });
                }
            }
            ACK if body.len() == 12 => {
                let next = u32::from_le_bytes(body[0..4].try_into().unwrap());
                let bits = u64::from_le_bytes(body[4..12].try_into().unwrap());
                self.tx.on_ack(Ack { next, bits }, now);
            }
            _ => {}
        }
    }

    /// Everything due on the wire now, tagged with the path to send it on.
    pub fn poll(&mut self, now: f64) -> Vec<(PathId, Vec<u8>)> {
        self.select(now);
        let mut out: Vec<(PathId, Vec<u8>)> = self.out.drain(..).collect();
        let cur = self.current;
        for p in PathId::ALL {
            let every = if p == PathId::Ws && cur != PathId::Ws {
                WS_IDLE_PING_MS
            } else {
                PING_MS
            };
            let s = self.path_mut(p);
            if s.open && now - s.last_ping >= every {
                s.last_ping = now;
                s.ping_seq = s.ping_seq.wrapping_add(1);
                s.pings += 1;
                let mut d = vec![PING];
                d.extend_from_slice(&s.ping_seq.to_le_bytes());
                d.extend_from_slice(&now.to_le_bytes());
                out.push((p, d));
            }
        }
        if !self.usable(cur, now) {
            // Nothing to carry traffic yet; reliable data waits in the ARQ.
            self.unrel.clear();
            return out;
        }
        // A suspect WebRTC path keeps its pings (they tell when it is back)
        // but play goes over the ws relay meanwhile.
        let stand_in = self.stand_in(now);
        match (stand_in.is_some(), self.detour_from) {
            (true, None) => {
                self.detours += 1;
                self.detour_from = Some(now);
            }
            (false, Some(t)) => {
                self.detour_ms += now - t;
                self.detour_from = None;
            }
            _ => {}
        }
        let cur = stand_in.unwrap_or(cur);
        for b in self.unrel.drain(..) {
            let mut d = Vec::with_capacity(b.len() + 1);
            d.push(UNREL);
            d.extend_from_slice(&b);
            out.push((cur, d));
        }
        for f in self.tx.poll(now) {
            let mut d = Vec::with_capacity(f.payload.len() + 6);
            d.push(REL);
            d.extend_from_slice(&f.seq.to_le_bytes());
            d.push(f.flags);
            d.extend_from_slice(&f.payload);
            out.push((cur, d));
        }
        if self.rx.ack_due {
            let a = self.rx.ack();
            let mut d = vec![ACK];
            d.extend_from_slice(&a.next.to_le_bytes());
            d.extend_from_slice(&a.bits.to_le_bytes());
            out.push((cur, d));
        }
        out
    }

    /// How long the current path may stay quiet before play takes a
    /// stand-in: `SUSPECT_MS` on a steady path, longer on one that has been
    /// stalling (its recent pong-gap peak plus a margin).
    pub fn suspect_after(&self) -> f64 {
        let peak = self.path(self.current).gap_peak;
        if peak <= PING_MS + 100.0 {
            SUSPECT_MS
        } else {
            (peak + SUSPECT_MARGIN_MS).clamp(SUSPECT_MS, SUSPECT_MAX_MS)
        }
    }

    /// Did play switch off `p` as dead lately (`REPROMOTE_WINDOW_MS`,
    /// doubled for each further death)?
    fn on_probation(&self, p: PathId, now: f64) -> bool {
        let i = p as usize;
        let n = self.demotions[i].max(1) - 1;
        let window =
            (REPROMOTE_WINDOW_MS * 2f64.powi(n.min(8) as i32)).min(REPROMOTE_WINDOW_MAX_MS);
        now - self.demoted_at[i] < window
    }

    /// How long WebRTC path `p` may go without a pong before it is dead.
    pub fn dead_after(&self, p: PathId) -> f64 {
        (self.path(p).gap_peak + 2.0 * PING_MS).clamp(DEAD_MS, DEAD_MAX_MS)
    }

    /// Is the current WebRTC path quiet past `suspect_after`?
    pub fn suspect(&self, now: f64) -> bool {
        let cur = self.current;
        cur != PathId::Ws
            && self
                .path(cur)
                .last_pong
                .is_some_and(|t| now - t > self.suspect_after())
    }

    /// While the current path is suspect: the path that carries play
    /// instead (the best other path still answering, else the ws relay).
    fn stand_in(&self, now: f64) -> Option<PathId> {
        if !self.suspect(now) {
            return None;
        }
        let score = |p: PathId| {
            self.path(p).rtt.unwrap_or(f64::MAX) + if p == PathId::Ws { WS_PENALTY_MS } else { 0.0 }
        };
        PathId::ALL
            .into_iter()
            .filter(|p| *p != self.current && *p != PathId::Ws)
            .filter(|p| {
                self.path(*p).open
                    && self
                        .path(*p)
                        .last_pong
                        .is_some_and(|t| now - t <= SUSPECT_MS)
            })
            .min_by(|a, b| score(*a).total_cmp(&score(*b)))
            .or_else(|| self.alive(PathId::Ws, now).then_some(PathId::Ws))
    }

    /// Can `p` carry traffic? A healthy path can. The ws relay can as soon
    /// as it is open (it runs over a reliable socket the edge already
    /// checked), so play starts before the first pong.
    fn usable(&self, p: PathId, now: f64) -> bool {
        let s = self.path(p);
        self.alive(p, now) || (p == PathId::Ws && s.open && s.last_pong.is_none())
    }

    fn select(&mut self, now: f64) {
        let cur = self.current;
        let cur_ok = self.usable(cur, now);
        if cur_ok && self.connected_at.is_none() {
            self.connected_at = Some(now);
        }
        let score = |p: PathId| {
            self.path(p)
                .rtt
                .map(|r| r + if p == PathId::Ws { WS_PENALTY_MS } else { 0.0 })
        };
        let pick = |on_probation: bool| {
            PathId::ALL
                .into_iter()
                .filter(|p| {
                    *p != cur && self.alive(*p, now) && self.on_probation(*p, now) == on_probation
                })
                .min_by(|a, b| {
                    score(*a)
                        .unwrap_or(f64::MAX)
                        .total_cmp(&score(*b).unwrap_or(f64::MAX))
                })
        };
        // A path that died lately comes after every other healthy one.
        let best = pick(false).or_else(|| pick(true));
        if !cur_ok {
            // Fail over now: the best measured path that is still answering,
            // else the ws relay. A WebRTC path quiet past SUSPECT_MS usually
            // died with the current one (same network): skip it rather than
            // fail over twice.
            let fresh = |p: PathId| {
                p == PathId::Ws
                    || self
                        .path(p)
                        .last_pong
                        .is_some_and(|t| now - t <= SUSPECT_MS)
            };
            let to = best
                .filter(|p| fresh(*p))
                .or_else(|| self.usable(PathId::Ws, now).then_some(PathId::Ws))
                .or(best)
                .filter(|p| *p != cur);
            if let Some(to) = to {
                let i = cur as usize;
                if now - self.demoted_at[i] > REPROMOTE_FORGET_MS {
                    self.demotions[i] = 0;
                }
                self.demotions[i] += 1;
                self.demoted_at[i] = now;
                self.switch(to, now);
            }
            return;
        }
        // Only a path that is answering now is worth moving play to.
        let Some(b) = best.filter(|p| {
            *p == PathId::Ws
                || self
                    .path(*p)
                    .last_pong
                    .is_some_and(|t| now - t <= SUSPECT_MS)
        }) else {
            self.candidate = None;
            return;
        };
        // (Not the ws relay: it is the last rung, and idle it is pinged
        // only every WS_IDLE_PING_MS, so its gaps say nothing.)
        if cur != PathId::Ws
            && self
                .path(cur)
                .stalled_at
                .is_some_and(|t| now - t < SETTLE_MS)
        {
            self.candidate = None;
            return;
        }
        let (rb, rc) = (score(b).unwrap_or(f64::MAX), score(cur));
        let better = match rc {
            // Current not measured yet (fresh ws): any measured path is better.
            None => true,
            Some(rc) => rb < rc * 0.9 && rb < rc - 5.0,
        };
        if !better {
            self.candidate = None;
            return;
        }
        match self.candidate {
            Some((c, since)) if c == b => {
                let hold = if self.on_probation(b, now) {
                    REPROMOTE_HOLD_MS
                } else if cur == PathId::Ws {
                    LEAVE_WS_HOLD_MS
                } else {
                    SWITCH_HOLD_MS
                };
                if now - since >= hold || rc.is_none() {
                    self.switch(b, now);
                }
            }
            _ => {
                self.candidate = Some((b, now));
                if rc.is_none() {
                    self.switch(b, now);
                }
            }
        }
    }

    fn switch(&mut self, to: PathId, now: f64) {
        let from = self.current;
        self.current = to;
        self.candidate = None;
        if to == PathId::Ws {
            self.ws_since = now;
            // Measure it now rather than at the idle cadence.
            self.path_mut(PathId::Ws).last_ping = f64::NEG_INFINITY;
        }
        self.tx.rush();
        if self.connected_at.is_none() && self.usable(to, now) {
            self.connected_at = Some(now);
        }
        self.events.push_back(LinkEvent::Switched {
            from,
            to,
            rtt: self.path(to).rtt,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Two links joined by three simulated paths, each with its own one-way
    /// delay and an up/down switch.
    struct Sim {
        a: Link,
        b: Link,
        delay: [f64; 3],
        up: [bool; 3],
        q: Vec<(f64, bool, PathId, Vec<u8>)>, // (deliver at, to_b, path, bytes)
        now: f64,
        got_a: Vec<LinkEvent>,
        got_b: Vec<LinkEvent>,
        /// Per path: windows (start, end) in which packets stall and are
        /// all delivered at the end (a Wi-Fi / LTE hiccup), and a loss rate.
        stalls: [Vec<(f64, f64)>; 3],
        /// Stalls drop packets (a firewall / dead radio) instead of holding them.
        stall_drop: bool,
        loss: [f64; 3],
        rng: u64,
        /// Detours: times a's play left its current path for a stand-in.
        detour: bool,
        detours: u32,
        detour_ms: f64,
    }

    impl Sim {
        fn new(delay: [f64; 3]) -> Self {
            Self {
                a: Link::default(),
                b: Link::default(),
                delay,
                up: [false; 3],
                q: vec![],
                now: 0.0,
                got_a: vec![],
                got_b: vec![],
                stalls: Default::default(),
                stall_drop: false,
                loss: [0.0; 3],
                rng: 0x9E37_79B9_7F4A_7C15,
                detour: false,
                detours: 0,
                detour_ms: 0.0,
            }
        }
        fn rand(&mut self) -> f64 {
            self.rng ^= self.rng << 13;
            self.rng ^= self.rng >> 7;
            self.rng ^= self.rng << 17;
            (self.rng >> 11) as f64 / (1u64 << 53) as f64
        }
        fn open(&mut self, p: PathId, open: bool) {
            self.up[p as usize] = open;
            self.a.set_open(p, open, self.now);
            self.b.set_open(p, open, self.now);
        }
        /// The path silently stops carrying packets (still "open").
        fn blackhole(&mut self, p: PathId) {
            self.up[p as usize] = false;
        }
        fn step(&mut self, ms: f64) {
            let end = self.now + ms;
            while self.now < end {
                for (to_b, out) in [
                    (true, self.a.poll(self.now)),
                    (false, self.b.poll(self.now)),
                ] {
                    for (p, d) in out {
                        let i = p as usize;
                        if !self.up[i] || (self.loss[i] > 0.0 && self.rand() < self.loss[i]) {
                            continue;
                        }
                        let mut at = self.now + self.delay[i];
                        if self.stall_drop {
                            // Dropped if it is on the wire at any time in a stall.
                            if self.stalls[i].iter().any(|(s, e)| *s < at && self.now < *e) {
                                continue;
                            }
                        } else if let Some((_, e)) = self.stalls[i]
                            .iter()
                            .find(|(s, e)| *s <= self.now && self.now < *e)
                        {
                            at = at.max(*e + self.delay[i]);
                        }
                        self.q.push((at, to_b, p, d));
                    }
                }
                let now = self.now;
                let on_detour = self.a.stand_in(now).is_some();
                if on_detour {
                    self.detour_ms += 2.0;
                    if !self.detour {
                        self.detours += 1;
                    }
                }
                self.detour = on_detour;
                let (mut due, rest): (Vec<_>, Vec<_>) =
                    self.q.drain(..).partition(|(t, ..)| *t <= now);
                due.sort_by(|x, y| x.0.total_cmp(&y.0));
                self.q = rest;
                for (_, to_b, p, d) in due {
                    if to_b {
                        self.b.on_datagram(p, &d, now);
                    } else {
                        self.a.on_datagram(p, &d, now);
                    }
                }
                while let Some(e) = self.a.next_event() {
                    self.got_a.push(e);
                }
                while let Some(e) = self.b.next_event() {
                    self.got_b.push(e);
                }
                self.now += 2.0;
            }
        }
        fn msgs_b(&self, reliable: bool) -> Vec<Vec<u8>> {
            self.got_b
                .iter()
                .filter_map(|e| match e {
                    LinkEvent::Message { reliable: r, bytes } if *r == reliable => {
                        Some(bytes.clone())
                    }
                    _ => None,
                })
                .collect()
        }
    }

    #[test]
    fn plays_on_the_ws_relay_at_once() {
        let mut s = Sim::new([40.0, 20.0, 5.0]);
        s.open(PathId::Ws, true);
        s.a.send(true, b"hello");
        s.a.send(false, b"pos");
        s.step(100.0);
        assert_eq!(s.msgs_b(true), vec![b"hello".to_vec()]);
        assert_eq!(s.msgs_b(false), vec![b"pos".to_vec()]);
        assert_eq!(s.a.current(), PathId::Ws);
        assert!(s.a.connected_at.unwrap() < 1.0);
    }

    #[test]
    fn moves_to_turn_then_direct_as_they_measure_faster() {
        let mut s = Sim::new([40.0, 20.0, 5.0]);
        s.open(PathId::Ws, true);
        s.step(500.0);
        s.open(PathId::Turn, true);
        s.step(100.0);
        assert_eq!(
            s.a.current(),
            PathId::Ws,
            "holds briefly before leaving the relay"
        );
        s.step(600.0);
        assert_eq!(s.a.current(), PathId::Turn);
        s.open(PathId::Direct, true);
        s.step(1500.0);
        assert_eq!(s.a.current(), PathId::Direct);
        // 10 ms round trip plus the sim's 2 ms step on each hop.
        let rtt = s.a.path(PathId::Direct).rtt.unwrap();
        assert!((9.0..17.0).contains(&rtt), "rtt {rtt}");
    }

    #[test]
    fn stays_put_when_the_other_path_is_barely_faster() {
        let mut s = Sim::new([40.0, 20.0, 19.0]);
        s.open(PathId::Ws, true);
        s.open(PathId::Turn, true);
        s.step(2500.0);
        assert_eq!(s.a.current(), PathId::Turn);
        s.open(PathId::Direct, true);
        s.step(3000.0);
        assert_eq!(
            s.a.current(),
            PathId::Turn,
            "19 vs 20 ms is not worth a switch"
        );
    }

    #[test]
    fn fails_over_from_a_dead_path_without_losing_reliable_messages() {
        let mut s = Sim::new([40.0, 20.0, 5.0]);
        for p in PathId::ALL {
            s.open(p, true);
        }
        s.step(3000.0);
        assert_eq!(s.a.current(), PathId::Direct);
        for i in 0..200u32 {
            s.a.send(true, &i.to_le_bytes());
        }
        s.step(4.0);
        s.blackhole(PathId::Direct);
        let t0 = s.now;
        s.step(1600.0);
        assert_eq!(s.a.current(), PathId::Turn, "failed over");
        let switched_at = s.got_a.iter().rposition(|e| {
            matches!(
                e,
                LinkEvent::Switched {
                    to: PathId::Turn,
                    ..
                }
            )
        });
        assert!(switched_at.is_some());
        s.step(2000.0);
        let want: Vec<Vec<u8>> = (0..200u32).map(|i| i.to_le_bytes().to_vec()).collect();
        assert_eq!(s.msgs_b(true), want, "all reliable messages, in order");
        assert!(s.now - t0 < 4000.0);
    }

    #[test]
    fn play_moves_to_ws_while_the_current_path_is_suspect() {
        let mut s = Sim::new([40.0, 20.0, 5.0]);
        s.open(PathId::Ws, true);
        s.open(PathId::Direct, true);
        s.step(3000.0);
        assert_eq!(s.a.current(), PathId::Direct);
        s.blackhole(PathId::Direct);
        let t0 = s.now;
        let before = s.msgs_b(false).len();
        let mut first = None;
        let mut i = 0u32;
        while s.now - t0 < 1500.0 {
            s.a.send(false, &i.to_le_bytes());
            i += 1;
            s.step(10.0);
            if first.is_none() && s.msgs_b(false).len() > before {
                first = Some(s.now - t0);
            }
        }
        let gap = first.expect("play resumed");
        assert!(gap < 700.0, "play resumed after {gap} ms");
        // A path that answers again takes play back without a switch.
        s.up[PathId::Direct as usize] = true;
        s.step(600.0);
        assert!(!s.a.suspect(s.now));
    }

    /// tankii's worry: a path that is alive but jittery (450 ms stalls every
    /// 3-5 s, 2% loss: phone Wi-Fi, LTE handoffs) must not flip play to the
    /// ws relay and back several times a minute. Two minutes of it.
    fn jittery(sim: &mut Sim, p: PathId, from: f64, ms: f64) {
        let mut t = from + 1000.0;
        while t < from + ms {
            sim.stalls[p as usize].push((t, t + 450.0));
            t += 3000.0 + 2000.0 * sim.rand();
        }
        sim.loss[p as usize] = 0.02;
    }

    #[test]
    fn a_jittery_but_alive_path_keeps_play() {
        let mut s = Sim::new([60.0, 30.0, 20.0]);
        s.open(PathId::Ws, true);
        s.open(PathId::Direct, true);
        s.step(3000.0);
        assert_eq!(s.a.current(), PathId::Direct);
        let t0 = s.now;
        jittery(&mut s, PathId::Direct, t0, 120_000.0);
        let stalls = s.stalls[PathId::Direct as usize].len();
        let seen = s.got_a.len();
        let mut sent = 0u32;
        while s.now - t0 < 120_000.0 {
            s.a.send(true, &sent.to_le_bytes());
            sent += 1;
            s.step(34.0);
        }
        s.step(3000.0);
        let switches = s.got_a[seen..]
            .iter()
            .filter(|e| matches!(e, LinkEvent::Switched { .. }))
            .count();
        eprintln!(
            "jitter: {stalls} stalls in 2 min -> {} detours ({:.0} ms on ws), {switches} switches",
            s.detours, s.detour_ms
        );
        assert_eq!(s.a.current(), PathId::Direct);
        assert!(switches == 0, "{switches} switches");
        assert!(s.detours <= 2, "{} detours in 2 min", s.detours);
        // Reliable data arrives complete and IN ORDER through all of it.
        let want: Vec<Vec<u8>> = (0..sent).map(|i| i.to_le_bytes().to_vec()).collect();
        assert_eq!(s.msgs_b(true), want);
    }

    /// A path that was jittery and then dies for real: play still reaches
    /// the ws relay within the (longer) learned window.
    #[test]
    fn a_jittery_path_that_dies_still_fails_over_fast() {
        let mut s = Sim::new([60.0, 30.0, 20.0]);
        s.open(PathId::Ws, true);
        s.open(PathId::Direct, true);
        s.step(3000.0);
        let t0 = s.now;
        jittery(&mut s, PathId::Direct, t0, 20_000.0);
        s.step(20_000.0);
        assert_eq!(s.a.current(), PathId::Direct);
        let window = s.a.suspect_after();
        s.blackhole(PathId::Direct);
        let t1 = s.now;
        let before = s.msgs_b(false).len();
        let mut first = None;
        let mut i = 0u32;
        while s.now - t1 < 2000.0 {
            s.a.send(false, &i.to_le_bytes());
            i += 1;
            s.step(10.0);
            if first.is_none() && s.msgs_b(false).len() > before {
                first = Some(s.now - t1);
            }
        }
        let gap = first.expect("play resumed");
        eprintln!("jittery then dead: window {window:.0} ms, play resumed after {gap:.0} ms");
        assert!(gap < SUSPECT_MAX_MS, "play resumed after {gap} ms");
    }

    /// The same over 10 seeds and 300 / 450 / 600 ms stalls (tankii's
    /// 300-600 ms range), in two worlds: Wi-Fi-like stalls that hold packets
    /// on a short link (direct only), and firewall-like stalls that DROP
    /// every UDP packet (turn and direct together) on a 180 ms link, as the
    /// Fly jitter run does. Prints detours and switches per minute.
    #[test]
    fn jitter_sweep_stays_under_one_switch_a_minute() {
        // (world, one-way delays, stalls drop, stalls hit turn too, turn open)
        for (world, delay, drop, both, turn) in [
            ("hold, 40 ms", [60.0, 30.0, 20.0], false, false, false),
            ("drop, 180 ms", [100.0, 90.0, 90.0], true, true, true),
            // turn over TLS (TCP) rides out UDP stalls: direct's RTT
            // spikes after each one while turn's stays put.
            ("hold, turn steady", [60.0, 45.0, 40.0], false, false, true),
        ] {
            for stall in [300.0, 450.0, 600.0] {
                let (mut detours, mut switches) = (0u32, 0usize);
                for seed in 1..=10u64 {
                    let mut s = Sim::new(delay);
                    s.rng = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15);
                    s.stall_drop = drop;
                    s.open(PathId::Ws, true);
                    if turn {
                        s.open(PathId::Turn, true);
                    }
                    s.open(PathId::Direct, true);
                    s.step(3000.0);
                    let t0 = s.now;
                    let mut t = t0 + 1000.0;
                    let udp = if both {
                        vec![PathId::Turn, PathId::Direct]
                    } else {
                        vec![PathId::Direct]
                    };
                    while t < t0 + 120_000.0 {
                        for p in &udp {
                            s.stalls[*p as usize].push((t, t + stall));
                        }
                        t += 3000.0 + 2000.0 * s.rand();
                    }
                    for p in &udp {
                        s.loss[*p as usize] = 0.02;
                    }
                    let seen = s.got_a.len();
                    let mut i = 0u32;
                    while s.now - t0 < 120_000.0 {
                        s.a.send(true, &i.to_le_bytes());
                        i += 1;
                        s.step(34.0);
                    }
                    s.step(3000.0);
                    detours += s.detours;
                    let n = s.got_a[seen..]
                        .iter()
                        .filter(|e| matches!(e, LinkEvent::Switched { .. }))
                        .count();
                    // About the first stall only, before the path's window
                    // is learned: off and back (rarely a third, as turn and
                    // direct trade places).
                    assert!(
                        n <= 3,
                        "{world} {stall} ms seed {seed}: {n} switches in 2 min"
                    );
                    switches += n;
                    let want: Vec<Vec<u8>> = (0..i).map(|n| n.to_le_bytes().to_vec()).collect();
                    assert_eq!(
                        s.msgs_b(true),
                        want,
                        "order kept, {world} {stall} seed {seed}"
                    );
                }
                let (dpm, spm) = (detours as f64 / 20.0, switches as f64 / 20.0);
                eprintln!("jitter sweep [{world}]: {stall} ms stalls -> {dpm:.2} detours/min, {spm:.2} switches/min");
                let cap = if stall < 500.0 { 0.5 } else { 1.2 };
                assert!(spm <= cap, "{world} {stall} ms: {spm} switches/min");
                if stall < 500.0 {
                    assert!(dpm <= 2.0, "{world} {stall} ms: {dpm} detours/min");
                }
            }
        }
    }

    /// A path that died and answers again gets play back after
    /// `REPROMOTE_HOLD_MS` of answering (not at once: it may be flapping).
    #[test]
    fn a_path_that_died_gets_play_back_after_the_hold() {
        let mut s = Sim::new([40.0, 20.0, 5.0]);
        s.open(PathId::Ws, true);
        s.open(PathId::Direct, true);
        s.step(3000.0);
        s.blackhole(PathId::Direct);
        s.step(3000.0);
        assert_eq!(s.a.current(), PathId::Ws);
        s.up[PathId::Direct as usize] = true;
        let t0 = s.now;
        while s.a.current() != PathId::Direct && s.now - t0 < 5000.0 {
            s.step(10.0);
        }
        let back = s.now - t0;
        eprintln!("promote back after a death: {back:.0} ms");
        assert_eq!(s.a.current(), PathId::Direct);
        assert!(
            (REPROMOTE_HOLD_MS..REPROMOTE_HOLD_MS + 600.0).contains(&back),
            "{back} ms"
        );
    }

    /// Fly jitter run 3, gru: turn scored best but kept dying (1-2 s
    /// blackouts), direct was healthy and a little slower. Play went ws ->
    /// turn -> ws every 10 s. A path that keeps dying stays on probation
    /// longer each time, and any healthy path beats it meanwhile.
    #[test]
    fn a_fast_path_that_keeps_dying_loses_play_for_longer_each_time() {
        let mut s = Sim::new([80.0, 70.0, 80.0]);
        s.stall_drop = true;
        s.open(PathId::Ws, true);
        s.open(PathId::Turn, true);
        s.open(PathId::Direct, true);
        s.step(3000.0);
        assert_eq!(s.a.current(), PathId::Turn);
        let t0 = s.now;
        let mut t = t0 + 2000.0;
        while t < t0 + 120_000.0 {
            s.stalls[PathId::Turn as usize].push((t, t + 1500.0));
            t += 8000.0 + 4000.0 * s.rand();
        }
        let seen = s.got_a.len();
        let mut i = 0u32;
        while s.now - t0 < 120_000.0 {
            s.a.send(true, &i.to_le_bytes());
            i += 1;
            s.step(34.0);
        }
        s.step(3000.0);
        let sw: Vec<(PathId, PathId)> = s.got_a[seen..]
            .iter()
            .filter_map(|e| match e {
                LinkEvent::Switched { from, to, .. } => Some((*from, *to)),
                _ => None,
            })
            .collect();
        eprintln!("dying fast path: {} switches in 2 min: {sw:?}", sw.len());
        assert!(
            sw.iter().all(|(_, to)| *to != PathId::Ws),
            "a healthy direct path takes play, not ws"
        );
        assert!(sw.len() <= 6, "{} switches", sw.len());
        let want: Vec<Vec<u8>> = (0..i).map(|n| n.to_le_bytes().to_vec()).collect();
        assert_eq!(s.msgs_b(true), want);
    }

    #[test]
    fn falls_back_to_ws_when_every_webrtc_path_dies() {
        let mut s = Sim::new([40.0, 20.0, 5.0]);
        for p in PathId::ALL {
            s.open(p, true);
        }
        s.step(3000.0);
        assert_eq!(s.a.current(), PathId::Direct);
        s.blackhole(PathId::Direct);
        s.blackhole(PathId::Turn);
        let seen = s.got_a.len();
        s.step(1500.0);
        assert_eq!(s.a.current(), PathId::Ws);
        assert!(
            !s.got_a[seen..].iter().any(|e| matches!(
                e,
                LinkEvent::Switched {
                    to: PathId::Turn,
                    ..
                }
            )),
            "never fails over onto the silent TURN path on the way"
        );
        s.a.send(true, b"still here");
        s.step(500.0);
        assert!(s.msgs_b(true).contains(&b"still here".to_vec()));
    }

    #[test]
    fn leaves_a_fast_ws_relay_for_webrtc() {
        // Even when the relay is quick, a healthy WebRTC path takes over.
        let mut s = Sim::new([3.0, 20.0, 1.0]);
        s.open(PathId::Ws, true);
        s.step(600.0);
        s.open(PathId::Direct, true);
        s.step(1500.0);
        assert_eq!(s.a.current(), PathId::Direct);
        assert_eq!(s.b.current(), PathId::Direct);
    }

    #[test]
    fn the_idle_ws_relay_is_pinged_rarely_but_still_catches_a_failover() {
        let mut s = Sim::new([40.0, 20.0, 5.0]);
        s.open(PathId::Ws, true);
        s.open(PathId::Direct, true);
        s.step(2000.0);
        assert_eq!(s.a.current(), PathId::Direct);
        let before = s.a.path(PathId::Ws).pings;
        s.step(10_000.0);
        let ws_pings = s.a.path(PathId::Ws).pings - before;
        assert!(ws_pings <= 6, "idle relay pinged {ws_pings} times in 10 s");
        s.blackhole(PathId::Direct);
        s.step(1500.0);
        assert_eq!(s.a.current(), PathId::Ws, "still the fallback");
        s.a.send(true, b"after");
        s.step(500.0);
        assert!(s.msgs_b(true).contains(&b"after".to_vec()));
    }

    #[test]
    fn a_closed_path_drops_out_immediately() {
        let mut s = Sim::new([40.0, 20.0, 5.0]);
        s.open(PathId::Ws, true);
        s.open(PathId::Turn, true);
        s.step(2500.0);
        assert_eq!(s.a.current(), PathId::Turn);
        s.open(PathId::Turn, false);
        assert_eq!(s.a.current(), PathId::Ws);
    }

    #[test]
    fn nothing_open_means_reliable_data_waits() {
        let mut s = Sim::new([40.0, 20.0, 5.0]);
        s.a.send(true, b"queued");
        s.step(200.0);
        assert!(s.msgs_b(true).is_empty());
        s.open(PathId::Turn, true);
        s.step(500.0);
        assert_eq!(s.msgs_b(true), vec![b"queued".to_vec()]);
    }
}
