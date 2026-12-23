//! The browser driver: the same core as natively, with the browser's own
//! WebSocket and RTCPeerConnection doing the I/O. Rust games compiled to wasm
//! use `Engine`, which has the native `Engine`'s API, so one code path serves
//! both. JavaScript uses `WebEngine` (wasm-bindgen): `poll()` returns the
//! events since the last call as a JSON array. Browsers relay over TURN on
//! every transport, TLS/443 included.

use crate::core::{Action, Config, Core, Event, IceServer, TICK_MS};
use crate::link::PathId;
use js_sys::{Array, Object, Reflect, Uint8Array};
use serde_json::{json, Value};
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use wasm_bindgen::prelude::*;
use wasm_bindgen::JsCast;
use wasm_bindgen_futures::{spawn_local, JsFuture};
use web_sys::{
    BinaryType, RtcConfiguration, RtcDataChannel, RtcDataChannelEvent,
    RtcDataChannelInit, RtcIceCandidateInit, RtcIceTransportPolicy, RtcPeerConnection,
    RtcPeerConnectionIceEvent, RtcSdpType, RtcSessionDescriptionInit, WebSocket,
};

/// A JS event handler this engine set. Kept (never `forget()`), so that once
/// its object is let go (`drop_pc`, `drop_socket`) the handler is detached
/// and freed, and with it everything it captured: a forgotten handler that
/// captured its peer connection kept every closed one alive (staging
/// 2026-12-05: 48 made in 6 min, 45 closed, 0 collected).
type Handler = Closure<dyn FnMut(JsValue)>;

struct Pc {
    gen: u32,
    pc: RtcPeerConnection,
    dc: Option<RtcDataChannel>,
    remote_set: bool,
    pending: Vec<Value>,
    /// The pc's and its channel's handlers (freed in `drop_pc`).
    handlers: Vec<Handler>,
}

/// Let a peer connection go: detach every handler on it and its channel,
/// close both, then free the handlers (and what they captured). A handler
/// running right now (a state change that led here) is freed once it returns.
fn drop_pc(p: Pc) {
    p.pc.set_onicecandidate(None);
    p.pc.set_onconnectionstatechange(None);
    p.pc.set_ondatachannel(None);
    if let Some(dc) = &p.dc {
        dc.set_onopen(None);
        dc.set_onmessage(None);
        dc.set_onclose(None);
        dc.close();
    }
    p.pc.close();
    drop(p.handlers);
}

struct Inner {
    core: Core,
    ws: Option<WebSocket>,
    /// The socket's handlers (freed with it in `drop_socket`).
    ws_handlers: Vec<Handler>,
    ws_epoch: u32,
    pcs: HashMap<(u16, PathId), Pc>,
    events: Vec<Event>,
    /// The tick interval (handle and callback) until `close`.
    tick: Option<(i32, Closure<dyn FnMut()>)>,
    /// `close` was called: nothing more is done.
    closed: bool,
    /// Promises from `leave_wait` (resolved with whether the edge has the
    /// leave, once it is over).
    leave_waiters: Vec<js_sys::Function>,
    /// The current socket fired `open` (a browser never says why an
    /// upgrade failed, so a no-conn socket that never opened is probed).
    ws_opened: bool,
    /// A mint probe (`probe_mint`) is on its way.
    probing: bool,
}

type Shared = Rc<RefCell<Inner>>;

fn now() -> f64 {
    js_sys::Date::now()
}

fn path_name(p: PathId) -> &'static str {
    p.name()
}

/// Run the core's actions (and any they lead to).
fn perform(sh: &Shared) {
    loop {
        if sh.borrow().closed {
            return;
        }
        let actions = sh.borrow_mut().core.drain();
        if actions.is_empty() {
            settle_leave(sh);
            return;
        }
        for a in actions {
            match a {
                Action::Connect { url } => connect(sh, url),
                Action::SendText(t) => {
                    if let Some(ws) = &sh.borrow().ws {
                        let _ = ws.send_with_str(&t);
                    }
                }
                Action::SendBinary(b) => {
                    if let Some(ws) = &sh.borrow().ws {
                        let _ = ws.send_with_u8_array(&b);
                    }
                }
                Action::CreatePc {
                    mid,
                    path,
                    gen,
                    offerer,
                    ice,
                    relay_only,
                } => create_pc(sh, mid, path, gen, offerer, ice, relay_only),
                Action::PcSignal {
                    mid,
                    path,
                    gen,
                    signal,
                } => pc_signal(sh, mid, path, gen, signal),
                Action::ClosePc { mid, path } => {
                    let p = sh.borrow_mut().pcs.remove(&(mid, path));
                    if let Some(p) = p {
                        drop_pc(p);
                    }
                }
                Action::PcSend { mid, path, bytes } => {
                    if let Some(dc) = sh
                        .borrow()
                        .pcs
                        .get(&(mid, path))
                        .and_then(|p| p.dc.as_ref())
                    {
                        if dc.ready_state() == web_sys::RtcDataChannelState::Open
                            && dc.buffered_amount() < 512 * 1024
                        {
                            let _ = dc.send_with_u8_array(&bytes);
                        }
                    }
                }
                Action::Emit(e) => sh.borrow_mut().events.push(e),
                Action::PostLeave { url, body } => post_leave(sh, url, body),
            }
        }
    }
}

/// Resolve `leave_wait` promises once the leave is over.
fn settle_leave(sh: &Shared) {
    let waiters = {
        let mut i = sh.borrow_mut();
        if i.leave_waiters.is_empty() || i.core.leaving() {
            return;
        }
        std::mem::take(&mut i.leave_waiters)
    };
    let landed = sh.borrow().core.leave_landed().unwrap_or(false);
    for f in waiters {
        let _ = f.call1(&JsValue::NULL, &JsValue::from_bool(landed));
    }
}

/// `POST /v1/leave` (PROTOCOL.md "Leaving"): a `fetch` with `keepalive`
/// (it outlives a closing page) and a string body (`text/plain`: no CORS
/// preflight). The outcome goes to the core.
fn post_leave(sh: &Shared, url: String, body: String) {
    let Some(win) = web_sys::window() else {
        sh.borrow_mut().core.on_leave_posted(false);
        return;
    };
    let init = web_sys::RequestInit::new();
    init.set_method("POST");
    init.set_body(&JsValue::from_str(&body));
    // web-sys has no setter for it; RequestInit is a plain dictionary.
    let _ = Reflect::set(&init, &"keepalive".into(), &JsValue::TRUE);
    let p = win.fetch_with_str_and_init(&url, &init);
    let s = sh.clone();
    spawn_local(async move {
        let ok = match JsFuture::from(p).await {
            Ok(r) => r
                .dyn_into::<web_sys::Response>()
                .map(|r| r.ok())
                .unwrap_or(false),
            Err(_) => false,
        };
        if s.borrow().closed {
            return;
        }
        s.borrow_mut().core.on_leave_posted(ok);
        perform(&s);
    });
}

/// Let a socket go at once: its handlers are detached first, so nothing it
/// does later (a close handshake that never finishes, a late error) reaches
/// the engine, and it is never counted as the conn's socket again; then the
/// handlers are freed. The close is only a courtesy to the edge, which
/// closes older sockets of a conn itself when a newer one arrives.
fn drop_socket(ws: WebSocket, handlers: Vec<Handler>) {
    ws.set_onopen(None);
    ws.set_onmessage(None);
    ws.set_onclose(None);
    ws.set_onerror(None);
    let _ = ws.close();
    drop(handlers);
}

/// Take the current socket and its handlers out of the engine.
fn take_socket(sh: &Shared) -> Option<(WebSocket, Vec<Handler>)> {
    let mut i = sh.borrow_mut();
    let h = std::mem::take(&mut i.ws_handlers);
    i.ws.take().map(|ws| (ws, h))
}

/// The current socket failed or closed (`code` when a close said one): it
/// is let go and the core hears it once. Later events from it are dropped
/// by epoch.
fn socket_down(sh: &Shared, code: Option<u16>) {
    let probe = {
        let i = sh.borrow();
        !i.ws_opened && !i.probing && i.core.conn().is_empty()
    };
    sh.borrow_mut().ws_epoch += 1;
    if let Some((ws, h)) = take_socket(sh) {
        drop_socket(ws, h);
    }
    sh.borrow_mut().core.on_socket_closed_code(now(), code);
    perform(sh);
    if probe {
        probe_mint(sh);
    }
}

/// A socket with no conn failed before it opened, and a browser never says
/// why: ask the edge the same path without an upgrade. 400 is an edge from
/// before minting (it refuses the missing conn first): the core switches to
/// a conn of its own and reconnects at once. Anything else (426 from an
/// edge that mints, no answer while offline) leaves the usual backoff.
fn probe_mint(sh: &Shared) {
    let Some(win) = web_sys::window() else { return };
    let url = sh.borrow().core.mint_probe_url();
    sh.borrow_mut().probing = true;
    let p = win.fetch_with_str(&url);
    let s = sh.clone();
    spawn_local(async move {
        let status = match JsFuture::from(p).await {
            Ok(r) => r.dyn_into::<web_sys::Response>().map(|r| r.status()).unwrap_or(0),
            Err(_) => 0,
        };
        s.borrow_mut().probing = false;
        if s.borrow().closed || status != 400 {
            return;
        }
        let had = !s.borrow().core.conn().is_empty();
        s.borrow_mut().core.on_mint_refused(now());
        if !had && !s.borrow().core.conn().is_empty() {
            web_sys::console::warn_1(&JsValue::from_str(
                "partii: the edge doesn't mint conns (400 to a connect with no conn); using one of our own for this session",
            ));
        }
        perform(&s);
    });
}

fn connect(sh: &Shared, url: String) {
    // One live socket per conn: the old one goes before the new one opens,
    // whatever state its close is in.
    if let Some((ws, h)) = take_socket(sh) {
        drop_socket(ws, h);
    }
    sh.borrow_mut().ws_opened = false;
    let Ok(ws) = WebSocket::new(&url) else {
        sh.borrow_mut().core.on_socket_closed(now());
        return;
    };
    ws.set_binary_type(BinaryType::Arraybuffer);
    let epoch = {
        let mut i = sh.borrow_mut();
        i.ws_epoch += 1;
        i.ws_epoch
    };
    let live = move |sh: &Shared| sh.borrow().ws_epoch == epoch;
    let mut handlers: Vec<Handler> = Vec::new();
    {
        let s = sh.clone();
        let f = Handler::new(move |_e: JsValue| {
            if live(&s) {
                s.borrow_mut().ws_opened = true;
                s.borrow_mut().core.on_socket_open(now());
                perform(&s);
            }
        });
        ws.set_onopen(Some(f.as_ref().unchecked_ref()));
        handlers.push(f);
    }
    {
        let s = sh.clone();
        let f = Handler::new(move |e: JsValue| {
            if !live(&s) {
                return;
            }
            let Ok(d) = Reflect::get(&e, &"data".into()) else {
                return;
            };
            if let Some(t) = d.as_string() {
                s.borrow_mut().core.on_text(&t, now());
            } else if let Ok(buf) = d.dyn_into::<js_sys::ArrayBuffer>() {
                s.borrow_mut()
                    .core
                    .on_binary(&Uint8Array::new(&buf).to_vec(), now());
            }
            perform(&s);
        });
        ws.set_onmessage(Some(f.as_ref().unchecked_ref()));
        handlers.push(f);
    }
    {
        let s = sh.clone();
        let f = Handler::new(move |e: JsValue| {
            if live(&s) {
                // The close code (1013: try again later) decides the backoff.
                let code = Reflect::get(&e, &"code".into())
                    .ok()
                    .and_then(|v| v.as_f64())
                    .map(|c| c as u16);
                socket_down(&s, code);
            }
        });
        ws.set_onclose(Some(f.as_ref().unchecked_ref()));
        handlers.push(f);
    }
    {
        // A failed handshake (refused, 5xx, DNS) is an error and, in
        // browsers, a close after it. Some runtimes (Node's WebSocket on a
        // failed upgrade) fire only the error: the error alone counts as the
        // close, so the engine always backs off and retries.
        let s = sh.clone();
        let f = Handler::new(move |_e: JsValue| {
            if live(&s) {
                socket_down(&s, None);
            }
        });
        ws.set_onerror(Some(f.as_ref().unchecked_ref()));
        handlers.push(f);
    }
    let mut i = sh.borrow_mut();
    i.ws = Some(ws);
    i.ws_handlers = handlers;
}

fn rtc_config(ice: &[IceServer], relay_only: bool) -> RtcConfiguration {
    let cfg = RtcConfiguration::new();
    let servers = Array::new();
    for s in ice {
        let o = Object::new();
        let urls = Array::new();
        for u in &s.urls {
            urls.push(&JsValue::from_str(u));
        }
        let _ = Reflect::set(&o, &"urls".into(), &urls);
        if let Some(u) = &s.username {
            let _ = Reflect::set(&o, &"username".into(), &JsValue::from_str(u));
        }
        if let Some(c) = &s.credential {
            let _ = Reflect::set(&o, &"credential".into(), &JsValue::from_str(c));
        }
        servers.push(&o);
    }
    cfg.set_ice_servers(&servers);
    if relay_only {
        cfg.set_ice_transport_policy(RtcIceTransportPolicy::Relay);
    }
    cfg
}

/// Wire a data channel's events to the core; the handlers are returned for
/// the pc entry to keep (and free in `drop_pc`).
fn wire_channel(sh: &Shared, mid: u16, path: PathId, gen: u32, dc: &RtcDataChannel) -> Vec<Handler> {
    dc.set_binary_type(web_sys::RtcDataChannelType::Arraybuffer);
    let mut handlers = Vec::new();
    {
        let s = sh.clone();
        let f = Handler::new(move |_e: JsValue| {
            s.borrow_mut().core.on_pc_open(mid, path, gen, now());
            perform(&s);
            read_candidates(&s, mid, path, gen);
        });
        dc.set_onopen(Some(f.as_ref().unchecked_ref()));
        handlers.push(f);
    }
    {
        let s = sh.clone();
        let f = Handler::new(move |e: JsValue| {
            let Ok(d) = Reflect::get(&e, &"data".into()) else {
                return;
            };
            if let Ok(buf) = d.dyn_into::<js_sys::ArrayBuffer>() {
                s.borrow_mut()
                    .core
                    .on_pc_data(mid, path, &Uint8Array::new(&buf).to_vec(), now());
                perform(&s);
            }
        });
        dc.set_onmessage(Some(f.as_ref().unchecked_ref()));
        handlers.push(f);
    }
    {
        let s = sh.clone();
        let f = Handler::new(move |_e: JsValue| {
            s.borrow_mut().core.on_pc_closed(mid, path, gen, now());
            perform(&s);
        });
        dc.set_onclose(Some(f.as_ref().unchecked_ref()));
        handlers.push(f);
    }
    handlers
}

/// The selected ICE candidate pair's local and remote types, from an
/// RTCStatsReport: the transport's `selectedCandidatePairId`, else a
/// `selected` (Firefox) or nominated, succeeded candidate pair.
fn selected_types(report: &JsValue) -> Option<(String, String)> {
    let map: &js_sys::Map = report.unchecked_ref();
    let mut by_id: HashMap<String, JsValue> = HashMap::new();
    map.for_each(&mut |v, k| {
        if let Some(k) = k.as_string() {
            by_id.insert(k, v);
        }
    });
    let get = |o: &JsValue, k: &str| Reflect::get(o, &JsValue::from_str(k)).ok();
    let text = |o: &JsValue, k: &str| get(o, k).and_then(|v| v.as_string());
    let pair = by_id
        .values()
        .filter(|v| text(v, "type").as_deref() == Some("transport"))
        .find_map(|t| text(t, "selectedCandidatePairId"))
        .and_then(|id| by_id.get(&id).cloned())
        .or_else(|| {
            by_id
                .values()
                .find(|v| {
                    text(v, "type").as_deref() == Some("candidate-pair")
                        && (get(v, "selected").and_then(|b| b.as_bool()) == Some(true)
                            || (get(v, "nominated").and_then(|b| b.as_bool()) == Some(true)
                                && text(v, "state").as_deref() == Some("succeeded")))
                })
                .cloned()
        })?;
    let kind = |id_key: &str| {
        text(&pair, id_key)
            .and_then(|id| by_id.get(&id).cloned())
            .and_then(|c| text(&c, "candidateType"))
    };
    Some((kind("localCandidateId")?, kind("remoteCandidateId")?))
}

/// Read which candidate types path `path` of `mid` settled on (for the
/// network stats; only the types, never an address).
fn read_candidates(sh: &Shared, mid: u16, path: PathId, gen: u32) {
    let Some(pc) = sh
        .borrow()
        .pcs
        .get(&(mid, path))
        .filter(|p| p.gen == gen)
        .map(|p| p.pc.clone())
    else {
        return;
    };
    let s = sh.clone();
    spawn_local(async move {
        let Ok(report) = JsFuture::from(pc.get_stats()).await else {
            return;
        };
        if let Some((local, remote)) = selected_types(&report) {
            s.borrow_mut()
                .core
                .on_pc_candidates(mid, path, gen, &local, &remote);
        }
    });
}

/// Does this page have WebRTC (`RTCPeerConnection` is a function)?
fn webrtc_present() -> bool {
    js_sys::Reflect::get(&js_sys::global(), &JsValue::from_str("RTCPeerConnection"))
        .is_ok_and(|v| v.is_function())
}

/// Says once per page that play goes over the relay, and why.
fn no_webrtc_note(why: &str) {
    thread_local!(static SAID: std::cell::Cell<bool> = const { std::cell::Cell::new(false) });
    if !SAID.with(|s| s.replace(true)) {
        web_sys::console::info_1(&JsValue::from_str(&format!(
            "partii: no WebRTC here ({why}): the WebSocket relay carries play"
        )));
    }
}

fn js_error_text(e: &JsValue) -> String {
    e.dyn_ref::<js_sys::Error>()
        .map(|e| String::from(e.name()) + ": " + &String::from(e.message()))
        .or_else(|| e.as_string())
        .unwrap_or_else(|| "error".into())
        .chars()
        .take(120)
        .collect()
}

fn create_pc(
    sh: &Shared,
    mid: u16,
    path: PathId,
    gen: u32,
    offerer: bool,
    ice: Vec<IceServer>,
    relay_only: bool,
) {
    let pc = match RtcPeerConnection::new_with_configuration(&rtc_config(&ice, relay_only)) {
        Ok(pc) => pc,
        Err(e) => {
            // No WebRTC on this page after all (a browser or runtime with it
            // switched off throws here): relay only from now on, at once.
            let _ = (mid, path, gen);
            no_webrtc_note(&format!(
                "new RTCPeerConnection threw ({})",
                js_error_text(&e)
            ));
            sh.borrow_mut().core.webrtc_unavailable(now());
            return;
        }
    };
    let mut handlers: Vec<Handler> = Vec::new();
    {
        let s = sh.clone();
        let f = Handler::new(move |e: JsValue| {
            let e: RtcPeerConnectionIceEvent = e.unchecked_into();
            if let Some(c) = e.candidate() {
                let cand = json!({"candidate": c.candidate(), "sdpMid": c.sdp_mid(), "sdpMLineIndex": c.sdp_m_line_index()});
                s.borrow_mut().core.on_pc_signal(
                    mid,
                    path,
                    gen,
                    json!({"type": "cand", "cand": cand}),
                );
                perform(&s);
            }
        });
        pc.set_onicecandidate(Some(f.as_ref().unchecked_ref()));
        handlers.push(f);
    }
    {
        // The pc is read from the event's target, not captured: a handler
        // holding its own pc kept it alive.
        let s = sh.clone();
        let f = Handler::new(move |e: JsValue| {
            use web_sys::RtcPeerConnectionState as St;
            let Ok(t) = Reflect::get(&e, &"target".into()) else {
                return;
            };
            let Ok(pc) = t.dyn_into::<RtcPeerConnection>() else {
                return;
            };
            if matches!(pc.connection_state(), St::Failed | St::Closed) {
                s.borrow_mut().core.on_pc_closed(mid, path, gen, now());
                perform(&s);
            }
        });
        pc.set_onconnectionstatechange(Some(f.as_ref().unchecked_ref()));
        handlers.push(f);
    }
    let mut dc = None;
    if offerer {
        let init = RtcDataChannelInit::new();
        init.set_ordered(false);
        init.set_max_retransmits(0);
        let ch = pc.create_data_channel_with_data_channel_dict("d", &init);
        handlers.extend(wire_channel(sh, mid, path, gen, &ch));
        dc = Some(ch);
    } else {
        let s = sh.clone();
        let f = Handler::new(move |e: JsValue| {
            let e: RtcDataChannelEvent = e.unchecked_into();
            let ch = e.channel();
            let hs = wire_channel(&s, mid, path, gen, &ch);
            let kept = {
                let mut i = s.borrow_mut();
                match i.pcs.get_mut(&(mid, path)) {
                    Some(p) if p.gen == gen => {
                        p.dc = Some(ch.clone());
                        p.handlers.extend(hs);
                        None
                    }
                    _ => Some(hs),
                }
            };
            if let Some(hs) = kept {
                // Its pc is gone (or replaced): let the channel go too.
                ch.set_onopen(None);
                ch.set_onmessage(None);
                ch.set_onclose(None);
                ch.close();
                drop(hs);
                return;
            }
            if ch.ready_state() == web_sys::RtcDataChannelState::Open {
                s.borrow_mut().core.on_pc_open(mid, path, gen, now());
                perform(&s);
                read_candidates(&s, mid, path, gen);
            }
        });
        pc.set_ondatachannel(Some(f.as_ref().unchecked_ref()));
        handlers.push(f);
    }
    let old = sh.borrow_mut().pcs.insert(
        (mid, path),
        Pc {
            gen,
            pc: pc.clone(),
            dc,
            remote_set: false,
            pending: Vec::new(),
            handlers,
        },
    );
    if let Some(old) = old {
        // A path rebuilt without a ClosePc first: the old pc still goes.
        drop_pc(old);
    }
    if offerer {
        let s = sh.clone();
        spawn_local(async move {
            let Ok(offer) = JsFuture::from(pc.create_offer()).await else {
                return;
            };
            let sdp = Reflect::get(&offer, &"sdp".into())
                .ok()
                .and_then(|v| v.as_string())
                .unwrap_or_default();
            let desc = RtcSessionDescriptionInit::new(RtcSdpType::Offer);
            desc.set_sdp(&sdp);
            if JsFuture::from(pc.set_local_description(&desc))
                .await
                .is_err()
            {
                return;
            }
            s.borrow_mut()
                .core
                .on_pc_signal(mid, path, gen, json!({"type": "offer", "sdp": sdp}));
            perform(&s);
        });
    }
}

fn add_candidate(pc: &RtcPeerConnection, c: &Value) {
    let init = RtcIceCandidateInit::new(c["candidate"].as_str().unwrap_or(""));
    if let Some(m) = c["sdpMid"].as_str() {
        init.set_sdp_mid(Some(m));
    }
    if let Some(i) = c["sdpMLineIndex"].as_u64() {
        init.set_sdp_m_line_index(Some(i as u16));
    }
    let _ = pc.add_ice_candidate_with_opt_rtc_ice_candidate_init(Some(&init));
}

fn pc_signal(sh: &Shared, mid: u16, path: PathId, gen: u32, signal: Value) {
    let Some(pc) = sh
        .borrow()
        .pcs
        .get(&(mid, path))
        .filter(|p| p.gen == gen)
        .map(|p| p.pc.clone())
    else {
        return;
    };
    match signal["type"].as_str() {
        Some("cand") => {
            let mut i = sh.borrow_mut();
            let Some(p) = i.pcs.get_mut(&(mid, path)) else {
                return;
            };
            if p.remote_set {
                add_candidate(&pc, &signal["cand"]);
            } else {
                p.pending.push(signal["cand"].clone());
            }
        }
        Some(kind @ ("offer" | "answer")) => {
            let s = sh.clone();
            let is_offer = kind == "offer";
            let sdp = signal["sdp"].as_str().unwrap_or("").to_string();
            spawn_local(async move {
                let desc = RtcSessionDescriptionInit::new(if is_offer {
                    RtcSdpType::Offer
                } else {
                    RtcSdpType::Answer
                });
                desc.set_sdp(&sdp);
                if JsFuture::from(pc.set_remote_description(&desc))
                    .await
                    .is_err()
                {
                    return;
                }
                let pending = {
                    let mut i = s.borrow_mut();
                    match i.pcs.get_mut(&(mid, path)) {
                        Some(p) => {
                            p.remote_set = true;
                            std::mem::take(&mut p.pending)
                        }
                        None => return,
                    }
                };
                for c in &pending {
                    add_candidate(&pc, c);
                }
                if is_offer {
                    let Ok(answer) = JsFuture::from(pc.create_answer()).await else {
                        return;
                    };
                    let sdp = Reflect::get(&answer, &"sdp".into())
                        .ok()
                        .and_then(|v| v.as_string())
                        .unwrap_or_default();
                    let d = RtcSessionDescriptionInit::new(RtcSdpType::Answer);
                    d.set_sdp(&sdp);
                    if JsFuture::from(pc.set_local_description(&d)).await.is_err() {
                        return;
                    }
                    s.borrow_mut().core.on_pc_signal(
                        mid,
                        path,
                        gen,
                        json!({"type": "answer", "sdp": sdp}),
                    );
                    perform(&s);
                }
            });
        }
        _ => {}
    }
}

/// The engine for Rust games built for the web: the native `Engine`'s API on
/// the browser's event loop (the browser runs it; nothing blocks).
///
/// A page without WebRTC (no `RTCPeerConnection`, or a constructor that
/// throws: a browser or runtime with WebRTC switched off) plays over the
/// WebSocket relay only, from the start: no hang, no error, no ICE timeout.
pub struct Engine {
    sh: Shared,
}

impl Engine {
    /// Start connecting. Events (starting with `Online`) arrive via `poll`.
    /// An empty `cfg.conn` (faster) lets the edge mint the session's id;
    /// [`Engine::conn`] says it once the engine is online.
    pub fn start(mut cfg: Config) -> Self {
        if !cfg.no_webrtc && !webrtc_present() {
            no_webrtc_note("RTCPeerConnection isn't defined");
            cfg.no_webrtc = true;
        }
        let sh: Shared = Rc::new(RefCell::new(Inner {
            core: Core::new(cfg),
            ws: None,
            ws_handlers: Vec::new(),
            ws_epoch: 0,
            pcs: HashMap::new(),
            events: Vec::new(),
            tick: None,
            closed: false,
            leave_waiters: Vec::new(),
            ws_opened: false,
            probing: false,
        }));
        let s = sh.clone();
        let tick = Closure::<dyn FnMut()>::new(move || {
            if s.borrow().closed {
                return;
            }
            s.borrow_mut().core.tick(now());
            perform(&s);
        });
        if let Some(win) = web_sys::window() {
            if let Ok(id) = win.set_interval_with_callback_and_timeout_and_arguments_0(
                tick.as_ref().unchecked_ref(),
                TICK_MS as i32,
            ) {
                sh.borrow_mut().tick = Some((id, tick));
            }
        }
        Engine { sh }
    }

    /// Stop this engine without leaving: the tick stops and the session
    /// socket and peer connections close, so another engine can take over
    /// the same `conn` (its resume keeps the seat). Nothing is sent and no
    /// more events arrive. Idempotent; dropping the engine does the same.
    pub fn close(&self) {
        let (tick, ws, ws_handlers, pcs) = {
            let mut i = self.sh.borrow_mut();
            if i.closed {
                return;
            }
            i.closed = true;
            // Late events from the socket are dropped by epoch.
            i.ws_epoch += 1;
            (i.tick.take(), i.ws.take(), std::mem::take(&mut i.ws_handlers), std::mem::take(&mut i.pcs))
        };
        // Nothing more will happen: a leave_wait still waiting hears false.
        let waiters = std::mem::take(&mut self.sh.borrow_mut().leave_waiters);
        for f in waiters {
            let _ = f.call1(&JsValue::NULL, &JsValue::FALSE);
        }
        if let (Some((id, _)), Some(win)) = (&tick, web_sys::window()) {
            win.clear_interval_with_handle(*id);
        }
        // The callback held the engine (a cycle); with the interval
        // cleared it can go.
        drop(tick);
        if let Some(ws) = ws {
            drop_socket(ws, ws_handlers);
        }
        for (_, p) in pcs {
            drop_pc(p);
        }
    }

    /// The session's id: the config's, or the one the edge minted (empty
    /// until the first welcome). A fresh engine started with it resumes
    /// this one's seat.
    pub fn conn(&self) -> String {
        self.sh.borrow().core.conn().to_string()
    }

    /// A fresh random connection id (one per page load). Not needed: an
    /// empty `conn` lets the edge mint one, which connects faster.
    pub fn new_conn_id() -> String {
        crate::core::new_conn_id()
    }

    /// Every event since the last call.
    pub fn poll(&self) -> Vec<Event> {
        std::mem::take(&mut self.sh.borrow_mut().events)
    }

    fn act<R>(&self, f: impl FnOnce(&mut Core) -> R) -> R {
        let r = f(&mut self.sh.borrow_mut().core);
        perform(&self.sh);
        r
    }

    pub fn create_with(
        &self,
        game: &str,
        kind: &str,
        name: &str,
        meta: Value,
        settings: Value,
    ) -> u32 {
        self.act(|c| c.create_with(game, kind, name, meta, settings))
    }
    pub fn member_update(&self, name: Option<&str>, meta: Option<Value>) -> u32 {
        self.act(|c| c.member_update(name, meta))
    }
    pub fn create(
        &self,
        game: &str,
        max_members: Option<u32>,
        kind: &str,
        name: &str,
        meta: Value,
    ) -> u32 {
        self.act(|c| c.create(game, max_members, kind, name, meta))
    }
    pub fn join(&self, code: &str, kind: &str, name: &str, meta: Value) -> u32 {
        self.act(|c| c.join(code, kind, name, meta))
    }
    pub fn join_with(
        &self,
        code: &str,
        kind: &str,
        name: &str,
        meta: Value,
        settings: Value,
    ) -> u32 {
        self.act(|c| c.join_with(code, kind, name, meta, settings))
    }
    /// Leave the room. Returns at once; the leave is made sure of in the
    /// background (an ack on the socket, else `POST /v1/leave`; PROTOCOL.md
    /// "Leaving"). A quit path that must know it went awaits `leave_wait`.
    pub fn leave(&self) {
        self.act(|c| {
            c.leave();
        })
    }
    /// Leave the room; the future ends when the leave is over (acked, or
    /// sent by `POST /v1/leave` when no ack came within ~300 ms or the
    /// socket was down), within about 500 ms whatever the network does.
    /// `true` when the edge is known to have it.
    pub fn leave_wait(&self) -> impl std::future::Future<Output = bool> {
        self.leave_done(false)
    }
    /// Host only: leave and end the room for everyone, also one with
    /// `handover` (where `leave` passes the host on). See `Core::close_room`.
    pub fn close_room(&self) {
        self.act(|c| {
            c.close_room();
        })
    }
    /// `close_room`; the future ends as `leave_wait`'s does.
    pub fn close_room_wait(&self) -> impl std::future::Future<Output = bool> {
        self.leave_done(true)
    }
    fn leave_done(&self, close: bool) -> impl std::future::Future<Output = bool> {
        let p = self.leave_promise(close);
        async move {
            JsFuture::from(p)
                .await
                .ok()
                .and_then(|v| v.as_bool())
                .unwrap_or(false)
        }
    }
    /// `leave_wait` as a Promise of a boolean (for `WebEngine::leave`).
    fn leave_promise(&self, close: bool) -> js_sys::Promise {
        let sh = self.sh.clone();
        js_sys::Promise::new(&mut |resolve, _reject| {
            if sh.borrow().closed {
                let _ = resolve.call1(&JsValue::NULL, &JsValue::FALSE);
                return;
            }
            if close {
                sh.borrow_mut().core.close_room();
            } else {
                sh.borrow_mut().core.leave();
            }
            sh.borrow_mut().leave_waiters.push(resolve);
            perform(&sh);
        })
    }
    pub fn update(&self, patch: Value) -> u32 {
        self.act(|c| c.update(patch))
    }
    pub fn kick(&self, mid: u16) {
        self.act(|c| {
            c.kick(mid);
        })
    }
    /// Send to a member (`crate::core::BROADCAST` for everyone).
    pub fn send(&self, to: u16, reliable: bool, bytes: Vec<u8>) {
        self.act(|c| c.send(to, reliable, &bytes, now()))
    }
    /// Queue for a member without sending; `flush` sends everything queued,
    /// one relay frame per member and class where it fits. Queue a tick's
    /// messages, then flush once at the end of the tick.
    pub fn queue(&self, to: u16, reliable: bool, bytes: Vec<u8>) {
        self.sh.borrow_mut().core.queue(to, reliable, &bytes)
    }
    /// Send everything `queue`d now.
    pub fn flush(&self) {
        self.act(|c| c.flush(now()))
    }
    pub fn report(&self, metrics: Value) {
        self.act(|c| c.report(metrics))
    }
    /// The app is going to the background: hold the seat. See `Core::away`.
    pub fn away(&self) -> u32 {
        self.act(|c| c.away())
    }
    /// Back in the foreground on a socket that never dropped. See `Core::back`.
    pub fn back(&self) -> u32 {
        self.act(|c| c.back())
    }
    /// Sign in on the live connection (or `None` to sign out). See `Core::auth`.
    pub fn auth(&self, token: Option<String>) -> u32 {
        self.act(|c| c.auth(token))
    }
    pub fn online(&self) -> bool {
        self.sh.borrow().core.online()
    }
    /// Link state per member (path in use, RTT per path).
    pub fn stats(&self) -> Value {
        self.sh.borrow().core.stats()
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        self.close();
    }
}

/// The engine for web pages (JavaScript). One per page.
#[wasm_bindgen]
pub struct WebEngine {
    e: Engine,
}

#[wasm_bindgen]
impl WebEngine {
    /// `config`: `{edge, key, conn?, client?, player_token?, no_webrtc?, away?, can_host?, no_net_stats?}` (JSON).
    /// Leave `conn` out (faster): the edge mints the session's id, and `conn()` says it once online.
    /// `"away": true` opts in to the away grace (off by default). `"can_host": true`: this game can take
    /// over as host in a room created with `"handover"` (a `host_changed` event; off by default). `"no_net_stats": true`
    /// stops the room network stats reports (on by default; PROTOCOL.md "Network stats").
    #[wasm_bindgen(constructor)]
    pub fn new(config: &str) -> Result<WebEngine, JsValue> {
        let cfg: Config =
            serde_json::from_str(config).map_err(|e| JsValue::from_str(&format!("config: {e}")))?;
        web_sys::window().ok_or("no window")?;
        Ok(WebEngine {
            e: Engine::start(cfg),
        })
    }

    /// Events since the last call, as a JSON array.
    pub fn poll(&self) -> String {
        serde_json::to_string(&self.e.poll()).unwrap_or_else(|_| "[]".into())
    }

    pub fn create(&self, game: &str, max_members: u32, kind: &str, name: &str, meta: &str) -> u32 {
        self.e.create(
            game,
            Some(max_members),
            kind,
            name,
            serde_json::from_str(meta).unwrap_or(Value::Null),
        )
    }

    pub fn join(&self, code: &str, kind: &str, name: &str, meta: &str) -> u32 {
        self.e.join(
            code,
            kind,
            name,
            serde_json::from_str(meta).unwrap_or(Value::Null),
        )
    }

    /// `join` with extra fields as JSON, e.g. `{"net_version":"a1b2c3d4e5f6"}`.
    #[wasm_bindgen(js_name = joinWith)]
    pub fn join_with(&self, code: &str, kind: &str, name: &str, meta: &str, settings: &str) -> u32 {
        self.e.join_with(
            code,
            kind,
            name,
            serde_json::from_str(meta).unwrap_or(Value::Null),
            serde_json::from_str(settings).unwrap_or(Value::Null),
        )
    }

    /// `create` with room settings as JSON, e.g. `{"max_members":32,"kinds":{"game":{"joinable":false}},"away_grace_ms":60000}`.
    /// Rooms are a star (members link to the host only) unless the settings say `"topology":"mesh"`.
    /// `"handover":{"kinds":["game"]}` passes the host on when the host goes, instead of closing the room.
    #[wasm_bindgen(js_name = createWith)]
    pub fn create_with(
        &self,
        game: &str,
        kind: &str,
        name: &str,
        meta: &str,
        settings: &str,
    ) -> u32 {
        self.e.create_with(
            game,
            kind,
            name,
            serde_json::from_str(meta).unwrap_or(Value::Null),
            serde_json::from_str(settings).unwrap_or(Value::Null),
        )
    }

    /// Host only: change the room (`{"joinable":false}`, `{"kinds":{...}}`, `{"meta":...}`, `{"away_grace_ms":60000}`).
    /// Returns the request id: the reply is an `updated` or `failed` event with that `req`.
    pub fn update(&self, patch: &str) -> u32 {
        self.e
            .update(serde_json::from_str(patch).unwrap_or(Value::Null))
    }

    /// Host only.
    pub fn kick(&self, mid: u16) {
        self.e.kick(mid)
    }

    /// Change your own name and/or meta (JSON `{"name":..,"meta":..}`); the others get `member_updated`.
    /// Returns the request id: the reply is an `updated` or `failed` event with that `req`.
    #[wasm_bindgen(js_name = memberUpdate)]
    pub fn member_update(&self, patch: &str) -> u32 {
        let v: Value = serde_json::from_str(patch).unwrap_or(Value::Null);
        self.e
            .member_update(v["name"].as_str(), v.get("meta").cloned())
    }

    /// Leave the room. Returns a Promise that resolves (to `true` when the
    /// edge is known to have the leave) once the leave is over: acked on the
    /// socket, or sent once as `POST /v1/leave` (keepalive) when no ack came
    /// within ~300 ms or the socket was down. Always within about 500 ms, so
    /// a quit path can `await engine.leave()` before closing the page.
    pub fn leave(&self) -> js_sys::Promise {
        self.e.leave_promise(false)
    }

    /// Host only: leave and end the room for everyone (`room_closed`,
    /// `ended`), also a room with `handover`, where `leave()` passes the host
    /// on. Returns a Promise like `leave()`'s.
    #[wasm_bindgen(js_name = closeRoom)]
    pub fn close_room(&self) -> js_sys::Promise {
        self.e.leave_promise(true)
    }

    /// The session's id (`conn`): the config's, or the one the edge minted
    /// ("" until the first `online`). A fresh `WebEngine` with it as `conn`
    /// resumes this one's seat.
    pub fn conn(&self) -> String {
        self.e.conn()
    }

    /// Stop this engine WITHOUT leaving the room: clears its tick and closes
    /// its socket and peer connections, so a fresh `WebEngine` on the same
    /// `conn` resumes the seat instead of the two evicting each other
    /// (4000 "replaced"). No more events arrive. `free()` also does this.
    pub fn close(&self) {
        self.e.close()
    }

    /// The page is going to the background (`visibilitychange` to hidden,
    /// `pagehide`): hold this seat for the room's `away_grace_ms`. The reply
    /// is an `away_held` event (`{req, reason, until, grace_ms}`) or `failed`
    /// (`not_enabled` without `"away": true` in the config).
    pub fn away(&self) -> u32 {
        self.e.away()
    }

    /// Back in the foreground (visible again, `pageshow`) on a socket that
    /// survived; a reconnect is back on its own. A no-op when not away.
    pub fn back(&self) -> u32 {
        self.e.back()
    }

    /// Sign in on this live connection without reconnecting: a player token
    /// (`"pt_…"`), or `null`/`undefined` to sign out. Returns the request id;
    /// the reply is an `authed` event (`{req, signed_in, player_id, changed}`)
    /// or `auth_failed` (`{req, code: "bad_token" | "player_mismatch" |
    /// "rate_limited" | "offline" | …, message, retry_after_ms}`). Once
    /// accepted, reconnects send this token in their hello.
    pub fn auth(&self, token: Option<String>) -> u32 {
        self.e.auth(token)
    }

    /// Send bytes to a member (0xFFFF = everyone).
    pub fn send(&self, to: u16, reliable: bool, bytes: &[u8]) {
        self.e.send(to, reliable, bytes.to_vec())
    }

    /// Queue bytes for a member (0xFFFF = everyone) without sending them.
    /// Call `flush` at the end of the tick: everything queued for one member
    /// goes out together (one relay frame per class where it fits) instead
    /// of one frame per message.
    pub fn queue(&self, to: u16, reliable: bool, bytes: &[u8]) {
        self.e.queue(to, reliable, bytes.to_vec())
    }

    /// Send everything `queue`d now.
    pub fn flush(&self) {
        self.e.flush()
    }

    pub fn online(&self) -> bool {
        self.e.online()
    }

    /// Link state per member, as JSON.
    pub fn stats(&self) -> String {
        self.e.stats().to_string()
    }

    #[wasm_bindgen(js_name = pathName)]
    pub fn path_name_of(id: u8) -> String {
        path_name(match id {
            1 => PathId::Turn,
            2 => PathId::Direct,
            _ => PathId::Ws,
        })
        .into()
    }
}
