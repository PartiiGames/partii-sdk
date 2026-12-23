use super::*;

fn core(no_webrtc: bool) -> Core {
    Core::new(Config {
        edge: "https://edge.example".into(),
        key: "pk".into(),
        conn: "c".repeat(20),
        client: "t".into(),
        player_token: None,
        no_webrtc,
        away: false,
        paths: vec![],
        no_net_stats: false,
        can_host: false,
    })
}

fn online(c: &mut Core, relay: &str) {
    c.tick(0.0);
    c.on_socket_open(0.0);
    let ice = if relay == "turn" {
        json!([{"urls": ["stun:s:3478", "turn:t:3478", "turns:t:443"], "username": "u", "credential": "p"}])
    } else {
        json!([])
    };
    c.on_text(
        &json!({"t": "welcome", "resumed": false, "relay": relay, "ice_servers": ice}).to_string(),
        0.0,
    );
    c.drain();
    established(c);
}

/// An established session: its socket has been up for `SOCK_STABLE_MS`, so a
/// drop is a dropped socket (reconnect at once), not a failed connect.
fn established(c: &mut Core) {
    c.up_at = -SOCK_STABLE_MS;
}

fn room(you: u16, mids: &[u16]) -> Value {
    json!({
        "code": "ABCDE", "game": "g", "host": 1, "you": you, "joinable": true, "max_members": 8, "meta": null,
        "members": mids.iter().map(|m| json!({"mid": m, "kind": "game", "name": "", "meta": null, "status": "active"})).collect::<Vec<_>>()
    })
}

fn texts(actions: &[Action]) -> Vec<Value> {
    actions
        .iter()
        .filter_map(|a| {
            if let Action::SendText(t) = a {
                serde_json::from_str(t).ok()
            } else {
                None
            }
        })
        .collect()
}
fn events(actions: &[Action]) -> Vec<Event> {
    actions
        .iter()
        .filter_map(|a| {
            if let Action::Emit(e) = a {
                Some(e.clone())
            } else {
                None
            }
        })
        .collect()
}

#[test]
fn derives_the_socket_url() {
    assert_eq!(
        core(true).url(),
        format!("wss://edge.example/v1/connect?conn={}", "c".repeat(20))
    );
    let mut c = core(true);
    c.cfg.edge = "http://127.0.0.1:8787/".into();
    assert!(c.url().starts_with("ws://127.0.0.1:8787/v1/connect?conn="));
}

#[test]
fn connects_then_says_hello_then_goes_online() {
    let mut c = core(true);
    c.tick(0.0);
    assert!(matches!(c.drain()[..], [Action::Connect { .. }]));
    c.on_socket_open(0.0);
    let hello = texts(&c.drain());
    assert_eq!(hello[0]["t"], "hello");
    assert_eq!(hello[0]["v"], 1);
    c.on_text(
        r#"{"t":"welcome","resumed":false,"relay":"ws","ice_servers":[]}"#,
        1.0,
    );
    assert_eq!(
        events(&c.drain()),
        vec![Event::Online {
            resumed: false,
            relay: "ws".into()
        }]
    );
    assert!(c.online());
}

#[test]
fn a_create_before_online_is_sent_once_the_socket_is_up() {
    let mut c = core(true);
    let id = c.create("g", Some(4), "game", "Ann", Value::Null);
    assert!(events(&c.drain()).is_empty(), "held, not failed");
    online_keep(&mut c);
    let sent = texts(&c.drain());
    let create = sent
        .iter()
        .find(|t| t["t"] == "create")
        .expect("create sent after welcome");
    assert_eq!(create["id"], id);
    assert_eq!(create["name"], "Ann");
}

#[test]
fn a_held_join_fails_offline_when_partii_stays_unreachable() {
    let mut c = core(true);
    let id = c.join("ABCDE", "game", "", Value::Null);
    c.tick(0.0);
    c.drain();
    c.tick(OFFLINE_QUEUE_MS - 1.0);
    assert!(events(&c.drain())
        .iter()
        .all(|e| !matches!(e, Event::Failed { .. })));
    c.tick(OFFLINE_QUEUE_MS + 1.0);
    assert!(events(&c.drain())
        .iter()
        .any(|e| matches!(e, Event::Failed { req, code, .. } if *req == id && code == "offline")));
}

#[test]
fn other_requests_still_fail_fast_while_offline() {
    let mut c = core(true);
    let id = c.kick(2);
    assert!(
        matches!(&events(&c.drain())[0], Event::Failed { req, code, .. } if *req == id && code == "offline")
    );
}

/// Like `online`, but leaves the actions for the caller to inspect.
fn online_keep(c: &mut Core) {
    c.tick(0.0);
    c.on_socket_open(0.0);
    c.on_text(
        r#"{"t":"welcome","resumed":false,"relay":"ws","ice_servers":[]}"#,
        0.0,
    );
    established(c);
}

#[test]
fn create_then_member_joins_and_packets_flow_over_ws() {
    let mut c = core(true);
    online(&mut c, "ws");
    let id = c.create("g", Some(4), "game", "H", Value::Null);
    assert_eq!(texts(&c.drain())[0]["t"], "create");
    c.on_text(
        &json!({"t": "ok", "id": id, "room": room(1, &[1])}).to_string(),
        5.0,
    );
    assert!(
        matches!(&events(&c.drain())[0], Event::Created { req, room } if *req == id && room.you == 1)
    );
    c.on_text(&json!({"t": "member_joined", "member": {"mid": 2, "kind": "game", "name": "G", "meta": null, "status": "active"}}).to_string(), 6.0);
    let ev = events(&c.drain());
    assert!(ev.contains(&Event::PeerConnected {
        mid: 2,
        path: PathId::Ws
    }));
    assert!(ev
        .iter()
        .any(|e| matches!(e, Event::MemberJoined { member } if member.mid == 2)));
    c.send(2, true, b"hi", 7.0);
    let frames: Vec<Vec<u8>> = c
        .drain()
        .into_iter()
        .filter_map(|a| {
            if let Action::SendBinary(b) = a {
                Some(b)
            } else {
                None
            }
        })
        .collect();
    assert!(frames
        .iter()
        .any(|f| f[0] == RELAY_FRAME && f[1..3] == [0, 2] && f.ends_with(b"hi")));
}

#[test]
fn incoming_relay_frames_become_messages() {
    let mut a = core(true);
    let mut b = core(true);
    for (c, you) in [(&mut a, 1u16), (&mut b, 2u16)] {
        online(c, "ws");
        let id = c.join("ABCDE", "game", "", Value::Null);
        c.drain();
        c.on_text(
            &json!({"t": "ok", "id": id, "room": room(you, &[1, 2])}).to_string(),
            0.0,
        );
        c.drain();
    }
    a.send(2, true, b"reliable", 1.0);
    a.send(2, false, b"fast", 1.0);
    for act in a.drain() {
        if let Action::SendBinary(f) = act {
            let mut rewritten = f.clone();
            rewritten[1..3].copy_from_slice(&1u16.to_be_bytes()); // the edge stamps the sender
            b.on_binary(&rewritten, 2.0);
        }
    }
    let got: Vec<(bool, Vec<u8>)> = events(&b.drain())
        .into_iter()
        .filter_map(|e| {
            if let Event::Message {
                reliable,
                bytes,
                from: 1,
            } = e
            {
                Some((reliable, bytes))
            } else {
                None
            }
        })
        .collect();
    assert!(got.contains(&(true, b"reliable".to_vec())));
    assert!(got.contains(&(false, b"fast".to_vec())));
}

#[test]
fn the_lower_member_offers_turn_and_direct() {
    let mut c = core(false);
    online(&mut c, "turn");
    let id = c.join("ABCDE", "game", "", Value::Null);
    c.drain();
    c.on_text(
        &json!({"t": "ok", "id": id, "room": room(1, &[1, 3])}).to_string(),
        0.0,
    );
    c.tick(1.0);
    let creates: Vec<(PathId, bool, bool, usize)> = c
        .drain()
        .into_iter()
        .filter_map(|a| {
            if let Action::CreatePc {
                path,
                offerer,
                relay_only,
                ice,
                ..
            } = a
            {
                Some((path, offerer, relay_only, ice.len()))
            } else {
                None
            }
        })
        .collect();
    assert!(creates.contains(&(PathId::Turn, true, true, 1)));
    // Direct gets STUN only.
    assert!(creates.contains(&(PathId::Direct, true, false, 1)));
}

#[test]
fn the_higher_member_waits_for_offers_and_answers_them() {
    let mut c = core(false);
    online(&mut c, "turn");
    let id = c.join("ABCDE", "game", "", Value::Null);
    c.drain();
    c.on_text(
        &json!({"t": "ok", "id": id, "room": room(2, &[1, 2])}).to_string(),
        0.0,
    );
    c.tick(1.0);
    assert!(!c
        .drain()
        .iter()
        .any(|a| matches!(a, Action::CreatePc { .. })));
    c.on_text(&json!({"t": "signal", "from": 1, "data": {"pc": "turn", "gen": 1, "type": "offer", "sdp": "x"}}).to_string(), 2.0);
    let acts = c.drain();
    assert!(acts.iter().any(|a| matches!(
        a,
        Action::CreatePc {
            mid: 1,
            path: PathId::Turn,
            gen: 1,
            offerer: false,
            ..
        }
    )));
    assert!(acts.iter().any(|a| matches!(
        a,
        Action::PcSignal {
            mid: 1,
            path: PathId::Turn,
            gen: 1,
            ..
        }
    )));
    // A stale generation is ignored; a newer offer rebuilds.
    c.on_text(
        &json!({"t": "signal", "from": 1, "data": {"pc": "turn", "gen": 0, "type": "offer"}})
            .to_string(),
        3.0,
    );
    assert!(c.drain().is_empty());
    c.on_text(
        &json!({"t": "signal", "from": 1, "data": {"pc": "turn", "gen": 2, "type": "offer"}})
            .to_string(),
        4.0,
    );
    assert!(c.drain().iter().any(|a| matches!(
        a,
        Action::CreatePc {
            gen: 2,
            offerer: false,
            ..
        }
    )));
}

#[test]
fn a_failed_path_is_rebuilt_with_backoff_by_the_offerer() {
    let mut c = core(false);
    online(&mut c, "turn");
    let id = c.join("ABCDE", "game", "", Value::Null);
    c.drain();
    c.on_text(
        &json!({"t": "ok", "id": id, "room": room(1, &[1, 2])}).to_string(),
        0.0,
    );
    c.tick(1.0);
    c.drain();
    c.on_pc_open(2, PathId::Turn, 1, 100.0);
    c.on_pc_closed(2, PathId::Turn, 1, 200.0);
    c.tick(500.0);
    assert!(
        !c.drain().iter().any(|a| matches!(
            a,
            Action::CreatePc {
                path: PathId::Turn,
                ..
            }
        )),
        "waits out the backoff"
    );
    c.tick(1300.0);
    assert!(c.drain().iter().any(|a| matches!(
        a,
        Action::CreatePc {
            path: PathId::Turn,
            gen: 2,
            ..
        }
    )));
}

#[test]
fn a_dropped_socket_reconnects_and_resumes_the_room() {
    let mut c = core(true);
    online(&mut c, "ws");
    let id = c.join("ABCDE", "game", "", Value::Null);
    c.drain();
    c.on_text(
        &json!({"t": "ok", "id": id, "room": room(2, &[1, 2])}).to_string(),
        0.0,
    );
    c.drain();
    let pending = c.update(json!({"joinable": false}));
    c.on_socket_closed(100.0);
    let ev = events(&c.drain());
    assert!(ev.contains(&Event::Offline));
    assert!(ev
        .iter()
        .any(|e| matches!(e, Event::Failed { req, .. } if *req == pending)));
    assert!(!c.link(1).unwrap().path(PathId::Ws).open);
    c.tick(100.0);
    assert!(
        matches!(c.drain()[..], [Action::Connect { .. }]),
        "first retry is immediate"
    );
    c.on_socket_closed(120.0);
    c.tick(200.0);
    assert!(c.drain().is_empty(), "second retry waits");
    c.tick(retry_at(&c));
    assert!(matches!(c.drain()[..], [Action::Connect { .. }]));
    c.on_socket_open(0.0);
    c.drain();
    c.on_text(&json!({"t": "welcome", "resumed": true, "relay": "ws", "ice_servers": [], "room": room(2, &[1, 2])}).to_string(), 450.0);
    assert!(events(&c.drain()).contains(&Event::Online {
        resumed: true,
        relay: "ws".into()
    }));
    assert_eq!(c.room().unwrap().you, 2);
    assert!(c.link(1).unwrap().path(PathId::Ws).open);
}

#[test]
fn a_fresh_session_after_a_long_drop_closes_the_room() {
    let mut c = core(true);
    online(&mut c, "ws");
    let id = c.join("ABCDE", "game", "", Value::Null);
    c.drain();
    c.on_text(
        &json!({"t": "ok", "id": id, "room": room(2, &[1, 2])}).to_string(),
        0.0,
    );
    c.on_socket_closed(1.0);
    c.tick(2.0);
    c.on_socket_open(0.0);
    c.drain();
    c.on_text(
        r#"{"t":"welcome","resumed":false,"relay":"ws","ice_servers":[]}"#,
        3.0,
    );
    assert!(events(&c.drain()).contains(&Event::RoomClosed {
        reason: "expired".into()
    }));
    assert!(c.room().is_none());
}

#[test]
fn suspended_members_lose_the_ws_path_until_they_resume() {
    let mut c = core(true);
    online(&mut c, "ws");
    let id = c.join("ABCDE", "game", "", Value::Null);
    c.drain();
    c.on_text(
        &json!({"t": "ok", "id": id, "room": room(1, &[1, 2])}).to_string(),
        0.0,
    );
    c.on_text(r#"{"t":"member_suspended","mid":2}"#, 1.0);
    assert!(!c.link(2).unwrap().path(PathId::Ws).open);
    c.on_text(r#"{"t":"member_resumed","mid":2}"#, 2.0);
    assert!(c.link(2).unwrap().path(PathId::Ws).open);
    assert_eq!(c.room().unwrap().members[1].status, "active");
}

#[test]
fn a_silent_socket_is_pinged_then_replaced() {
    let mut c = core(true);
    online(&mut c, "ws");
    c.tick(1200.0);
    assert!(c.drain().contains(&Action::SendText("ping".into())));
    c.on_text("pong", 1300.0);
    c.tick(3000.0);
    assert!(c.online(), "a pong keeps it alive");
    c.tick(5000.0);
    let acts = c.drain();
    assert!(acts
        .iter()
        .any(|a| matches!(a, Action::Emit(Event::Offline))));
    assert!(
        acts.iter().any(|a| matches!(a, Action::Connect { .. })),
        "reconnects at once"
    );
}

#[test]
fn a_resume_restarts_unopened_paths_at_once() {
    // Offerer side: a failed path waiting out its backoff restarts on resume.
    let mut c = core(false);
    online(&mut c, "turn");
    let id = c.join("ABCDE", "game", "", Value::Null);
    c.drain();
    c.on_text(
        &json!({"t": "ok", "id": id, "room": room(1, &[1, 2])}).to_string(),
        0.0,
    );
    c.tick(1.0);
    c.drain();
    c.on_pc_closed(2, PathId::Turn, 1, 100.0);
    c.on_pc_closed(2, PathId::Turn, 1, 100.0);
    c.on_text(r#"{"t":"member_suspended","mid":2}"#, 200.0);
    c.on_text(r#"{"t":"member_resumed","mid":2}"#, 300.0);
    c.tick(310.0);
    assert!(
        c.drain().iter().any(|a| matches!(
            a,
            Action::CreatePc {
                path: PathId::Turn,
                ..
            }
        )),
        "no backoff wait after a resume"
    );

    // Answerer side: asks the offerer to restart.
    let mut g = core(false);
    online(&mut g, "turn");
    let id = g.join("ABCDE", "game", "", Value::Null);
    g.drain();
    g.on_text(
        &json!({"t": "ok", "id": id, "room": room(2, &[1, 2])}).to_string(),
        0.0,
    );
    g.drain();
    g.on_text(r#"{"t":"member_resumed","mid":1}"#, 50.0);
    let asks: Vec<Value> = texts(&g.drain())
        .into_iter()
        .filter(|t| t["t"] == "signal" && t["data"]["type"] == "restart")
        .collect();
    assert_eq!(asks.len(), 2, "turn and direct");
}

#[test]
fn the_room_comes_before_its_peers() {
    let mut c = core(true);
    online(&mut c, "ws");
    let id = c.join("ABCDE", "game", "", Value::Null);
    c.drain();
    c.on_text(
        &json!({"t": "ok", "id": id, "room": room(2, &[1, 2])}).to_string(),
        0.0,
    );
    let ev = events(&c.drain());
    let joined = ev
        .iter()
        .position(|e| matches!(e, Event::Joined { .. }))
        .unwrap();
    let peer = ev
        .iter()
        .position(|e| matches!(e, Event::PeerConnected { mid: 1, .. }))
        .unwrap();
    assert!(joined < peer, "{ev:?}");
    c.on_text(&json!({"t": "member_joined", "member": {"mid": 3, "kind": "game", "name": "", "meta": null, "status": "active"}}).to_string(), 1.0);
    let ev = events(&c.drain());
    let joined = ev
        .iter()
        .position(|e| matches!(e, Event::MemberJoined { .. }))
        .unwrap();
    let peer = ev
        .iter()
        .position(|e| matches!(e, Event::PeerConnected { mid: 3, .. }))
        .unwrap();
    assert!(joined < peer, "{ev:?}");
}

#[test]
fn queued_sends_go_out_as_one_bundled_relay_frame() {
    let mut a = core(true);
    online(&mut a, "ws");
    let id = a.join("ABCDE", "game", "", Value::Null);
    a.drain();
    a.on_text(
        &json!({"t": "ok", "id": id, "room": room(1, &[1, 2])}).to_string(),
        0.0,
    );
    a.drain();
    a.queue(2, false, b"one");
    a.queue(2, false, b"two");
    a.queue(2, true, b"three");
    a.flush(1.0);
    let frames: Vec<Vec<u8>> = a
        .drain()
        .into_iter()
        .filter_map(|x| {
            if let Action::SendBinary(f) = x {
                Some(f)
            } else {
                None
            }
        })
        .collect();
    // Unreliable (with any due ping) in one bundle, reliable in its own frame.
    assert_eq!(frames.len(), 2, "{frames:?}");
    assert_eq!(frames[0][0], RELAY_BUNDLE);
    assert_eq!(frames[1][0], RELAY_FRAME);
    // The receiver unpacks every datagram.
    let mut b = core(true);
    online(&mut b, "ws");
    let id = b.join("ABCDE", "game", "", Value::Null);
    b.drain();
    b.on_text(
        &json!({"t": "ok", "id": id, "room": room(2, &[1, 2])}).to_string(),
        0.0,
    );
    b.drain();
    for f in &frames {
        let mut f = f.clone();
        f[1..3].copy_from_slice(&1u16.to_be_bytes());
        b.on_binary(&f, 2.0);
    }
    let got: Vec<Vec<u8>> = events(&b.drain())
        .into_iter()
        .filter_map(|e| {
            if let Event::Message { bytes, .. } = e {
                Some(bytes)
            } else {
                None
            }
        })
        .collect();
    assert!(
        got.contains(&b"one".to_vec())
            && got.contains(&b"two".to_vec())
            && got.contains(&b"three".to_vec()),
        "{got:?}"
    );
}

#[test]
fn create_with_sends_room_settings_and_the_room_keeps_its_kinds() {
    let mut c = core(true);
    online(&mut c, "ws");
    let id = c.create_with(
        "g",
        "game",
        "Ann",
        Value::Null,
        json!({"max_members": 32, "kinds": {"game": {"joinable": false}}, "t": "nope"}),
    );
    let sent = texts(&c.drain());
    assert_eq!(
        sent[0]["t"], "create",
        "settings never override the message type"
    );
    assert_eq!(sent[0]["max_members"], 32);
    assert_eq!(sent[0]["kinds"], json!({"game": {"joinable": false}}));
    let mut r = room(1, &[1]);
    r["kinds"] = json!({"game": {"joinable": false}});
    c.on_text(&json!({"t": "ok", "id": id, "room": r}).to_string(), 1.0);
    assert_eq!(
        c.room().unwrap().kinds,
        Some(json!({"game": {"joinable": false}}))
    );
    // The old create still sends max_members.
    c.create("g", Some(4), "game", "", Value::Null);
    assert_eq!(texts(&c.drain())[0]["max_members"], 4);
}

#[test]
fn a_busy_refusal_says_how_long_to_wait_before_it_fails() {
    let mut c = core(true);
    online(&mut c, "ws");
    let id = c.join("ABCDE", "phone", "", Value::Null);
    c.drain();
    c.on_text(&json!({"t": "err", "id": id, "code": "rate_limited", "message": "busy", "retry_after_ms": 12000}).to_string(), 1.0);
    let evs = events(&c.drain());
    assert_eq!(
        evs[0],
        Event::RateLimited {
            req: id,
            retry_after_ms: 12000
        }
    );
    assert!(
        matches!(&evs[1], Event::Failed { req, code, .. } if *req == id && code == "rate_limited")
    );
}

#[test]
fn members_rename_themselves() {
    let mut c = core(true);
    online(&mut c, "ws");
    let id = c.join("ABCDE", "game", "", Value::Null);
    c.on_text(
        &json!({"t": "ok", "id": id, "room": room(2, &[1, 2])}).to_string(),
        1.0,
    );
    c.drain();
    let up = c.member_update(Some("Sam"), Some(json!({"color": "red"})));
    let sent = texts(&c.drain());
    assert_eq!(
        sent[0],
        json!({"t": "member_update", "id": up, "name": "Sam", "meta": {"color": "red"}})
    );
    c.on_text(&json!({"t": "ok", "id": up, "member": {"mid": 2, "kind": "game", "name": "Sam", "meta": {"color": "red"}, "status": "active"}}).to_string(), 2.0);
    assert_eq!(c.room().unwrap().members[1].name, "Sam");
    c.on_text(r#"{"t":"member_updated","member":{"mid":1,"kind":"game","name":"Host","meta":null,"status":"active"}}"#, 3.0);
    assert!(events(&c.drain())
        .iter()
        .any(|e| matches!(e, Event::MemberUpdated { member } if member.name == "Host")));
    assert_eq!(c.room().unwrap().members[0].name, "Host");
}

#[test]
fn each_update_is_answered_by_its_id() {
    let mut c = in_room(1, &[1, 2]);
    c.drain();
    let listed = c.update(json!({"meta": {"listing": {"name": "Ada's room"}}}));
    let refused = c.update(json!({"meta": {"listing": {"name": ""}}}));
    let renamed = c.member_update(Some("Ada"), None);
    c.drain();
    // The refusal overtakes the first one's answer.
    c.on_text(
        &json!({"t": "err", "id": refused, "code": "listing_rejected", "message": "meta.listing.name: 1-40 characters", "field": "listing.name"}).to_string(),
        3.0,
    );
    assert_eq!(
        events(&c.drain()),
        [Event::Failed {
            req: refused,
            code: "listing_rejected".into(),
            message: "meta.listing.name: 1-40 characters".into(),
            field: Some("listing.name".into()),
        }]
    );
    let mut now = room(1, &[1, 2]);
    now["meta"] = json!({"listing": {"name": "Ada's room"}});
    c.on_text(&json!({"t": "ok", "id": listed, "room": now}).to_string(), 4.0);
    assert!(matches!(&events(&c.drain())[..], [Event::Updated { req, room }]
        if *req == listed && room.meta["listing"]["name"] == "Ada's room"));
    // Your own member: the room comes with the new name in it.
    let me = json!({"mid": 1, "kind": "game", "name": "Ada", "meta": null, "status": "active"});
    c.on_text(&json!({"t": "ok", "id": renamed, "member": me}).to_string(), 5.0);
    assert!(matches!(&events(&c.drain())[..], [Event::Updated { req, room }]
        if *req == renamed && room.members[0].name == "Ada" && room.meta["listing"]["name"] == "Ada's room"));
    // No other request's ok is an update.
    let kick = c.kick(2);
    c.on_text(&json!({"t": "ok", "id": kick}).to_string(), 6.0);
    assert!(events(&c.drain()).is_empty());
}

#[test]
fn the_host_keeps_its_reclaim_token_through_room_updates() {
    let mut c = core(true);
    online(&mut c, "ws");
    let id = c.create("g", None, "game", "", Value::Null);
    let mut r = room(1, &[1]);
    r["reclaim"] = json!("tok");
    c.on_text(&json!({"t": "ok", "id": id, "room": r}).to_string(), 1.0);
    assert_eq!(c.room().unwrap().reclaim.as_deref(), Some("tok"));
    c.on_text(
        &json!({"t": "room_updated", "room": room(1, &[1, 2])}).to_string(),
        2.0,
    );
    assert_eq!(c.room().unwrap().reclaim.as_deref(), Some("tok"));
    let up = c.update(json!({"joinable": false}));
    c.on_text(
        &json!({"t": "ok", "id": up, "room": room(1, &[1, 2])}).to_string(),
        3.0,
    );
    assert_eq!(c.room().unwrap().reclaim.as_deref(), Some("tok"));
}

#[test]
fn a_fresh_engine_on_a_resumed_session_learns_its_room_and_peers() {
    let mut c = core(true);
    c.tick(0.0);
    c.on_socket_open(0.0);
    c.drain();
    c.on_text(&json!({"t": "welcome", "resumed": true, "relay": "ws", "ice_servers": [], "room": room(3, &[1, 3])}).to_string(), 0.0);
    let evs = events(&c.drain());
    assert!(matches!(&evs[0], Event::Resumed { room } if room.you == 3));
    assert!(evs
        .iter()
        .any(|e| matches!(e, Event::Online { resumed: true, .. })));
    assert_eq!(c.me(), Some(3));
    assert!(c.link(1).is_some(), "a link to the host");
}

#[test]
fn hello_says_fresh_only_before_the_first_welcome() {
    let mut c = core(true);
    c.tick(0.0);
    c.on_socket_open(0.0);
    let h = texts(&c.drain());
    assert_eq!(h[0]["fresh"], true);
    assert_eq!(h[0]["caps"], json!(["reset", "net_stats", "relay_multi", "leave_ack"]), "the away grace is opt-in");
    c.on_text(
        r#"{"t":"welcome","resumed":false,"relay":"ws","ice_servers":[]}"#,
        1.0,
    );
    c.on_socket_closed(2.0);
    c.tick(10_000.0);
    c.on_socket_open(10_000.0);
    let again = texts(&c.drain());
    let h2 = again.iter().find(|t| t["t"] == "hello").unwrap();
    assert_eq!(h2["fresh"], false);
}

#[test]
fn a_member_back_from_a_new_engine_gets_a_fresh_link() {
    let mut c = core(true);
    online(&mut c, "ws");
    let id = c.create("g", None, "game", "", Value::Null);
    c.on_text(
        &json!({"t": "ok", "id": id, "room": room(1, &[1, 2])}).to_string(),
        1.0,
    );
    c.drain();
    // Reliable traffic moves the link's sequence on.
    for i in 0..5u8 {
        c.send(2, true, &[i], 2.0);
    }
    c.drain();
    assert!(c.link(2).unwrap().pending_reliable() > 0);
    c.on_text(r#"{"t":"member_suspended","mid":2}"#, 3.0);
    c.on_text(r#"{"t":"member_resumed","mid":2,"reset":true}"#, 4.0);
    assert_eq!(
        c.link(2).unwrap().pending_reliable(),
        0,
        "the old link and its unacked sends are gone"
    );
    assert!(events(&c.drain())
        .iter()
        .any(|e| matches!(e, Event::MemberResumed { mid: 2 })));
}

// ── Away grace (PROTOCOL.md "Away") ──

/// A room as an opted-in reader sees it, joined as `you`.
fn in_room(you: u16, mids: &[u16]) -> Core {
    let mut c = core(true);
    c.cfg.away = true;
    online(&mut c, "ws");
    let id = c.join("ABCDE", "game", "", Value::Null);
    c.drain();
    let mut r = room(you, mids);
    r["away_grace_ms"] = json!(30_000);
    c.on_text(&json!({"t": "ok", "id": id, "room": r}).to_string(), 0.0);
    c.drain();
    c
}

#[test]
fn hello_opts_in_to_away_only_when_asked() {
    let mut c = core(true);
    c.cfg.away = true;
    c.tick(0.0);
    c.on_socket_open(0.0);
    assert_eq!(texts(&c.drain())[0]["caps"], json!(["reset", "away", "net_stats", "relay_multi", "leave_ack"]));
    // The web engine's JSON config may leave every optional field out; away is off then.
    let cfg: Config = serde_json::from_str(r#"{"edge":"https://e","key":"pk"}"#).unwrap();
    assert!(!cfg.away && !cfg.no_webrtc && cfg.conn.is_empty());
    let on: Config = serde_json::from_str(r#"{"edge":"https://e","key":"pk","away":true}"#).unwrap();
    assert!(on.away);
}

#[test]
fn away_and_back_without_opting_in_fail_and_send_nothing() {
    let mut c = core(true);
    online(&mut c, "ws");
    let id = c.join("ABCDE", "game", "", Value::Null);
    c.drain();
    c.on_text(&json!({"t": "ok", "id": id, "room": room(2, &[1, 2])}).to_string(), 0.0);
    c.drain();
    for back in [false, true] {
        let req = if back { c.back() } else { c.away() };
        let acts = c.drain();
        assert!(texts(&acts).is_empty(), "nothing goes to the edge");
        assert!(matches!(&events(&acts)[..], [Event::Failed { req: r, code, .. }] if *r == req && code == "not_enabled"));
    }
    assert!(c.away_hold().is_none() && c.room().is_some());
}

#[test]
fn the_rooms_away_grace_and_away_members_parse() {
    let c = in_room(1, &[1, 2]);
    assert_eq!(c.room().unwrap().away_grace_ms, Some(30_000));
}

#[test]
fn member_away_by_hint_then_back() {
    let mut c = in_room(1, &[1, 2]);
    c.on_text(
        r#"{"t":"member_away","mid":2,"reason":"hint","until":1761500030000,"grace_ms":30000}"#,
        1.0,
    );
    let evs = events(&c.drain());
    assert_eq!(
        evs,
        vec![Event::MemberAway { mid: 2, reason: "hint".into(), until: 1_761_500_030_000, grace_ms: 30_000 }]
    );
    let m = &c.room().unwrap().members[1];
    assert_eq!(m.status, "suspended");
    assert_eq!(m.away, Some(Away { reason: "hint".into(), until: 1_761_500_030_000 }));
    assert!(!c.link(2).unwrap().path(PathId::Ws).open, "the edge drops packets to it");
    // Sending to an away member is no error: reliable data waits for its return.
    c.send(2, true, b"hi", 2.0);
    let acts = c.drain();
    assert!(!events(&acts).iter().any(|e| matches!(e, Event::Error { .. } | Event::Failed { .. })));
    assert!(c.link(2).unwrap().pending_reliable() > 0);
    c.on_text(r#"{"t":"member_back","mid":2}"#, 3.0);
    assert_eq!(events(&c.drain()), vec![Event::MemberBack { mid: 2 }]);
    let m = &c.room().unwrap().members[1];
    assert_eq!((m.status.as_str(), m.away.as_ref()), ("active", None));
    assert!(c.link(2).unwrap().path(PathId::Ws).open, "its link is back");
}

#[test]
fn member_away_dropped_then_back_with_a_reset_restarts_the_link() {
    let mut c = in_room(1, &[1, 2]);
    for i in 0..5u8 {
        c.send(2, true, &[i], 1.0);
    }
    c.drain();
    c.on_text(r#"{"t":"member_away","mid":2,"reason":"dropped","until":5,"grace_ms":30000}"#, 2.0);
    assert!(matches!(
        &events(&c.drain())[..],
        [Event::MemberAway { mid: 2, reason, .. }] if reason == "dropped"
    ));
    assert!(c.link(2).unwrap().pending_reliable() > 0);
    c.on_text(r#"{"t":"member_back","mid":2,"reset":true}"#, 3.0);
    assert_eq!(c.link(2).unwrap().pending_reliable(), 0, "a fresh link");
    assert!(c.link(2).unwrap().path(PathId::Ws).open);
    assert!(events(&c.drain()).contains(&Event::MemberBack { mid: 2 }));
}

#[test]
fn member_away_then_left_on_timeout() {
    let mut c = in_room(1, &[1, 2]);
    c.on_text(r#"{"t":"member_away","mid":2,"reason":"hint","until":5,"grace_ms":5000}"#, 1.0);
    c.on_text(r#"{"t":"member_left","mid":2,"reason":"timeout"}"#, 2.0);
    let evs = events(&c.drain());
    assert_eq!(evs[1], Event::MemberLeft { mid: 2, reason: "timeout".into() });
    assert!(c.link(2).is_none());
    assert_eq!(c.room().unwrap().members.len(), 1);
}

#[test]
fn old_presence_frames_still_give_the_old_events() {
    // An edge from before the away grace (or a member we hear about the old way).
    let mut c = in_room(1, &[1, 2]);
    c.on_text(r#"{"t":"member_suspended","mid":2}"#, 1.0);
    c.on_text(r#"{"t":"member_resumed","mid":2}"#, 2.0);
    assert_eq!(
        events(&c.drain()),
        vec![Event::MemberSuspended { mid: 2 }, Event::MemberResumed { mid: 2 }]
    );
    // A member_away without grace_ms takes the room's grace.
    c.on_text(r#"{"t":"member_away","mid":2,"until":9}"#, 3.0);
    assert!(matches!(
        &events(&c.drain())[..],
        [Event::MemberAway { reason, grace_ms: 30_000, .. }] if reason == "dropped"
    ));
}

#[test]
fn away_and_back_requests_and_their_replies() {
    let mut c = in_room(2, &[1, 2]);
    let id = c.away();
    assert_eq!(texts(&c.drain()), vec![json!({"t": "away", "id": id})]);
    c.on_text(
        &json!({"t": "ok", "id": id, "reason": "hint", "until": 1_761_500_030_000u64, "grace_ms": 30_000}).to_string(),
        1.0,
    );
    assert_eq!(
        events(&c.drain()),
        vec![Event::AwayHeld { req: id, reason: "hint".into(), until: 1_761_500_030_000, grace_ms: 30_000 }]
    );
    assert_eq!(c.away_hold().map(|a| a.until), Some(1_761_500_030_000));
    let b = c.back();
    assert_eq!(texts(&c.drain()), vec![json!({"t": "back", "id": b})]);
    assert!(c.away_hold().is_none());
    c.on_text(&json!({"t": "ok", "id": b}).to_string(), 2.0);
    assert!(events(&c.drain()).is_empty(), "back's ok says nothing more");
    assert!(c.room().is_some());

    // Not in a room: the edge refuses.
    let mut d = core(true);
    d.cfg.away = true;
    online(&mut d, "ws");
    let id = d.away();
    d.drain();
    d.on_text(&json!({"t": "err", "id": id, "code": "not_in_room", "message": "not in a room"}).to_string(), 1.0);
    assert!(matches!(&events(&d.drain())[..], [Event::Failed { req, code, .. }] if *req == id && code == "not_in_room"));
    assert!(d.away_hold().is_none());
}

#[test]
fn away_offline_fails_harmlessly() {
    let mut c = core(true);
    c.cfg.away = true;
    let id = c.away();
    assert!(matches!(&events(&c.drain())[..], [Event::Failed { req, code, .. }] if *req == id && code == "offline"));
}

#[test]
fn away_by_hint_past_the_grace_closes_the_room_with_timeout() {
    let mut c = in_room(2, &[1, 2]);
    let id = c.away();
    c.on_text(&json!({"t": "ok", "id": id, "reason": "hint", "until": 5, "grace_ms": 5000}).to_string(), 1.0);
    c.drain();
    // The socket stayed up past `until`: the seat went.
    c.on_text(r#"{"t":"room_closed","reason":"timeout"}"#, 6000.0);
    assert_eq!(events(&c.drain()), vec![Event::RoomClosed { reason: "timeout".into() }]);
    assert!(c.room().is_none() && c.link(1).is_none() && c.away_hold().is_none());
}

#[test]
fn away_then_a_dropped_socket_resumes_into_the_same_seat() {
    let mut c = in_room(2, &[1, 2]);
    let id = c.away();
    c.on_text(&json!({"t": "ok", "id": id, "reason": "hint", "until": 99, "grace_ms": 30000}).to_string(), 1.0);
    c.on_socket_closed(2.0);
    c.tick(10.0);
    c.on_socket_open(10.0);
    c.drain();
    c.on_text(
        &json!({"t": "welcome", "resumed": true, "relay": "ws", "ice_servers": [], "room": room(2, &[1, 2])}).to_string(),
        11.0,
    );
    let evs = events(&c.drain());
    assert!(!evs.iter().any(|e| matches!(e, Event::RoomClosed { .. })));
    assert!(c.away_hold().is_none(), "the resume is back");
    assert_eq!(c.me(), Some(2));
    assert!(c.link(1).unwrap().path(PathId::Ws).open);
}

#[test]
fn events_serialize_with_snake_case_names() {
    let v = serde_json::to_value(Event::MemberAway { mid: 2, reason: "hint".into(), until: 1, grace_ms: 2 }).unwrap();
    assert_eq!(v, json!({"ev": "member_away", "mid": 2, "reason": "hint", "until": 1, "grace_ms": 2}));
    assert_eq!(serde_json::to_value(Event::MemberBack { mid: 2 }).unwrap(), json!({"ev": "member_back", "mid": 2}));
    assert_eq!(
        serde_json::to_value(Event::AwayHeld { req: 3, reason: "hint".into(), until: 1, grace_ms: 2 }).unwrap()["ev"],
        "away_held"
    );
}

// ── Topology (mesh / star) ──

/// A tiny edge: members 1..=n in one room (1 creates and hosts), signals
/// relayed between their cores, peer connections tracked from the actions.
struct Party {
    cores: BTreeMap<u16, Core>,
    /// Live peer connections: (owner, peer, path).
    pcs: BTreeSet<(u16, u16, PathId)>,
    /// Every pair that ever built a peer connection (owner, peer).
    ever: BTreeSet<(u16, u16)>,
    host: u16,
    now: f64,
    /// Members on an engine from before topologies: they never announce
    /// (their `{"pc": "net"}` signals are dropped) and always mesh.
    old: BTreeSet<u16>,
}

fn member_json(mid: u16) -> Value {
    json!({"mid": mid, "kind": "game", "name": "", "meta": null, "status": "active"})
}

impl Party {
    fn new() -> Self {
        Party {
            cores: BTreeMap::new(),
            pcs: BTreeSet::new(),
            ever: BTreeSet::new(),
            host: 1,
            now: 0.0,
            old: BTreeSet::new(),
        }
    }
    fn mids(&self) -> Vec<u16> {
        self.cores.keys().copied().collect()
    }
    fn room_json(&self, you: u16) -> Value {
        let mut r = room(you, &self.mids());
        r["host"] = json!(self.host);
        r
    }
    /// The next member comes in, asking for `t` (`None`: plain create/join).
    fn add(&mut self, t: Option<Topology>) -> u16 {
        let mid = self.cores.len() as u16 + 1;
        let mut c = core(false);
        online(&mut c, "turn");
        let settings = t.map_or(Value::Null, |t| t.settings());
        let id = if mid == 1 {
            c.create_with("g", "game", "", Value::Null, settings)
        } else {
            c.join_with("ABCDE", "game", "", Value::Null, settings)
        };
        c.drain();
        self.cores.insert(mid, c);
        let r = self.room_json(mid);
        let now = self.now;
        self.cores
            .get_mut(&mid)
            .unwrap()
            .on_text(&json!({"t": "ok", "id": id, "room": r}).to_string(), now);
        let joined = json!({"t": "member_joined", "member": member_json(mid)}).to_string();
        for (other, c) in self.cores.iter_mut() {
            if *other != mid {
                c.on_text(&joined, now);
            }
        }
        self.pump();
        mid
    }
    /// Carry out every core's actions until nothing is left.
    fn pump(&mut self) {
        for _ in 0..50 {
            let mut work = false;
            let mut deliver: Vec<(u16, String)> = Vec::new();
            let mut offers: Vec<(u16, u16, PathId, u32)> = Vec::new();
            for (me, c) in self.cores.iter_mut() {
                for a in c.drain() {
                    work = true;
                    match a {
                        Action::SendText(t) => {
                            let Ok(v) = serde_json::from_str::<Value>(&t) else {
                                continue;
                            };
                            if v["t"] == "signal" {
                                if self.old.contains(me) && v["data"]["pc"] == "net" {
                                    continue;
                                }
                                let to = v["to"].as_u64().unwrap() as u16;
                                deliver.push((
                                    to,
                                    json!({"t": "signal", "from": me, "data": v["data"]})
                                        .to_string(),
                                ));
                            }
                        }
                        Action::CreatePc {
                            mid,
                            path,
                            gen,
                            offerer,
                            ..
                        } => {
                            self.pcs.insert((*me, mid, path));
                            self.ever.insert((*me, mid));
                            if offerer {
                                offers.push((*me, mid, path, gen));
                            }
                        }
                        Action::ClosePc { mid, path } => {
                            self.pcs.remove(&(*me, mid, path));
                        }
                        _ => {}
                    }
                }
            }
            // The offerer's driver makes an offer.
            for (me, mid, path, gen) in offers {
                self.cores.get_mut(&me).unwrap().on_pc_signal(
                    mid,
                    path,
                    gen,
                    json!({"type": "offer", "sdp": "x"}),
                );
            }
            let now = self.now;
            for (to, text) in deliver {
                if let Some(c) = self.cores.get_mut(&to) {
                    c.on_text(&text, now);
                }
            }
            if !work {
                return;
            }
        }
        panic!("the party never settled");
    }
    /// Ticks until `t` ms (past the topology wait), pumping.
    fn run_to(&mut self, t: f64) {
        while self.now < t {
            self.now += 100.0;
            let now = self.now;
            for c in self.cores.values_mut() {
                c.on_text("pong", now); // the edge keeps the sockets alive
                c.tick(now);
            }
            self.pump();
        }
    }
    /// Distinct member pairs with a live peer connection.
    fn pc_pairs(&self) -> BTreeSet<(u16, u16)> {
        self.pcs
            .iter()
            .map(|(a, b, _)| (*a.min(b), *a.max(b)))
            .collect()
    }
    fn links(&self, mid: u16) -> Vec<u16> {
        let c = &self.cores[&mid];
        self.mids().into_iter().filter(|m| c.linked(*m)).collect()
    }
    /// Pairs of non-hosts that ever built a peer connection.
    fn non_host_pcs_ever(&self) -> usize {
        self.ever
            .iter()
            .filter(|(a, b)| *a != self.host && *b != self.host)
            .count()
    }
}

/// Tankii's party: a host, six phones and a remote guest.
fn party(host: Option<Topology>, members: Option<Topology>) -> Party {
    let mut p = Party::new();
    p.add(host);
    for _ in 0..7 {
        p.add(members);
    }
    p.run_to(TOPOLOGY_WAIT_MS + 1_000.0);
    p
}

fn assert_star(p: &Party) {
    let n = p.cores.len();
    let host = p.host;
    let others: Vec<u16> = p.mids().into_iter().filter(|m| *m != host).collect();
    assert_eq!(p.links(host), others, "the host links to everyone");
    for m in &others {
        assert_eq!(p.links(*m), vec![host], "member {m} links to the host only");
        assert_eq!(p.cores[m].topology(), Topology::Star);
    }
    let pairs = p.pc_pairs();
    assert_eq!(pairs.len(), n - 1, "n - 1 links: {pairs:?}");
    assert!(pairs.iter().all(|(a, b)| *a == host || *b == host));
}

/// The party with a host on an old engine: it meshes and never announces.
fn old_host_party(members: Option<Topology>) -> Party {
    let mut p = Party::new();
    p.old.insert(1);
    p.add(Some(Topology::Mesh));
    for _ in 0..7 {
        p.add(members);
    }
    p
}

#[test]
fn a_mesh_links_every_pair() {
    let p = party(Some(Topology::Mesh), None);
    assert_eq!(p.pc_pairs().len(), 8 * 7 / 2);
    assert_eq!(p.cores[&5].topology(), Topology::Mesh);
    assert_eq!(p.links(5).len(), 7);
}

#[test]
fn explicit_mesh_everywhere_still_meshes() {
    let p = party(Some(Topology::Mesh), Some(Topology::Mesh));
    assert_eq!(p.pc_pairs().len(), 8 * 7 / 2);
    assert!(p.cores.values().all(|c| c.topology() == Topology::Mesh));
    assert_eq!(p.cores[&3].stats()["topology"], "mesh");
}

#[test]
fn a_plain_create_is_a_star_and_announces_it() {
    let mut c = core(false);
    online(&mut c, "turn");
    let id = c.create("g", Some(8), "game", "", Value::Null);
    let sent = c.drain();
    // The create itself carries no topology (the edge never needed one).
    assert!(sent.iter().any(|a| matches!(a, Action::SendText(t)
        if t.contains("\"create\"") && !t.contains("topology"))));
    let mut r = room(1, &[1]);
    r["host"] = json!(1);
    c.on_text(&json!({"t": "ok", "id": id, "room": r}).to_string(), 0.0);
    assert_eq!(c.topology(), Topology::Star);
    c.drain();
    c.on_text(
        &json!({"t": "member_joined", "member": member_json(2)}).to_string(),
        1.0,
    );
    let announced = c.drain().into_iter().any(|a| match a {
        Action::SendText(t) => {
            let v: Value = serde_json::from_str(&t).unwrap_or(Value::Null);
            v["t"] == "signal"
                && v["to"] == 2
                && v["data"] == json!({"pc": "net", "topology": "star"})
        }
        _ => false,
    });
    assert!(announced, "the host tells the new member it's a star");
    assert_eq!(Topology::default(), Topology::Star);
}

#[test]
fn by_default_the_whole_party_is_a_star() {
    let p = party(None, None);
    assert_star(&p);
    assert_eq!(p.non_host_pcs_ever(), 0);
}

#[test]
fn members_of_a_silent_old_host_mesh_after_the_wait() {
    let mut p = old_host_party(None);
    p.run_to(TOPOLOGY_WAIT_MS - 200.0);
    // Holding: only links to the host so far.
    assert_eq!(p.non_host_pcs_ever(), 0);
    assert!(p.cores.values().all(|c| c.topology() == Topology::Mesh));
    p.run_to(TOPOLOGY_WAIT_MS + 1_000.0);
    assert_eq!(p.pc_pairs().len(), 8 * 7 / 2, "the room meshes, as old hosts expect");
    assert_eq!(p.links(5).len(), 7);
}

#[test]
fn an_explicit_star_member_keeps_its_choice_with_an_old_host() {
    let mut p = old_host_party(None);
    // One member that asked for a star, among plain ones.
    let s = p.add(Some(Topology::Star));
    p.run_to(TOPOLOGY_WAIT_MS + 1_000.0);
    assert_eq!(p.cores[&s].topology(), Topology::Star);
    assert_eq!(p.links(s), vec![1]);
    assert_eq!(p.cores[&4].topology(), Topology::Mesh);
}

#[test]
fn a_star_has_n_minus_one_links_and_none_between_members() {
    let p = party(Some(Topology::Star), Some(Topology::Star));
    assert_star(&p);
    assert_eq!(p.non_host_pcs_ever(), 0);
    // Both paths (TURN and direct) per link, only to the host.
    assert_eq!(p.pcs.iter().filter(|(a, _, _)| *a == 4).count(), 2);
    assert_eq!(p.cores[&4].stats()["topology"], "star");
}

#[test]
fn members_follow_the_hosts_star_whatever_they_asked_for() {
    // The phones' controller page joins with plain `join` (mesh): the host's
    // announcement makes them a star before any member-to-member link starts.
    let p = party(Some(Topology::Star), None);
    assert_star(&p);
    assert_eq!(
        p.non_host_pcs_ever(),
        0,
        "no phone ever built a link to another phone"
    );
}

#[test]
fn members_asking_for_a_star_follow_a_mesh_host() {
    let p = party(Some(Topology::Mesh), Some(Topology::Star));
    assert_eq!(p.pc_pairs().len(), 8 * 7 / 2);
    assert!(p.cores.values().all(|c| c.topology() == Topology::Mesh));
}

#[test]
fn a_star_rebuilds_around_a_new_host() {
    let mut p = party(Some(Topology::Star), None);
    // Partii's edge closes a room whose host leaves (`host_left` /
    // `host_lost`); should a room ever name a new host, the star follows it.
    p.cores.remove(&1);
    p.host = 2;
    p.pcs.retain(|(a, b, _)| *a != 1 && *b != 1);
    let left = json!({"t": "member_left", "mid": 1, "reason": "left"}).to_string();
    let now = p.now;
    for c in p.cores.values_mut() {
        c.on_text(&left, now);
    }
    for mid in p.mids() {
        let r = p.room_json(mid);
        p.cores
            .get_mut(&mid)
            .unwrap()
            .on_text(&json!({"t": "room_updated", "room": r}).to_string(), now);
    }
    p.pump();
    p.run_to(now + 1_000.0);
    assert_star(&p);
}

#[test]
fn the_host_can_switch_a_running_room_to_a_star() {
    let mut p = party(Some(Topology::Mesh), None);
    assert_eq!(p.pc_pairs().len(), 28);
    p.cores
        .get_mut(&1)
        .unwrap()
        .update(Topology::Star.settings());
    p.pump();
    assert_star(&p);
}

#[test]
fn a_fresh_host_resume_announces_mesh_then_update_makes_a_star() {
    // A default (star) room whose host page reloads as a fresh engine.
    let mut p = party(None, None);
    assert_star(&p);
    p.pcs.retain(|(a, b, _)| *a != 1 && *b != 1);
    let mut c = core(false);
    c.tick(p.now);
    c.on_socket_open(p.now);
    let ice = json!([{"urls": ["stun:s:3478", "turn:t:3478", "turns:t:443"], "username": "u", "credential": "p"}]);
    c.on_text(
        &json!({"t": "welcome", "resumed": true, "relay": "turn", "ice_servers": ice, "room": p.room_json(1)})
            .to_string(),
        p.now,
    );
    assert_eq!(c.topology(), Topology::Mesh);
    // It tells every member the room is a mesh now.
    let acts = c.drain();
    let mut told: Vec<u16> = Vec::new();
    for v in texts(&acts) {
        if v["t"] == "signal" && v["data"]["pc"] == "net" {
            assert_eq!(v["data"]["topology"], "mesh");
            told.push(v["to"].as_u64().unwrap() as u16);
        }
    }
    assert_eq!(told, (2..=8).collect::<Vec<u16>>());
    let now = p.now;
    for to in told {
        p.cores.get_mut(&to).unwrap().on_text(
            &json!({"t": "signal", "from": 1, "data": {"pc": "net", "topology": "mesh"}}).to_string(),
            now,
        );
    }
    // Its fresh peer connections to the members.
    for a in &acts {
        if let Action::CreatePc { mid, path, .. } = a {
            p.pcs.insert((1, *mid, *path));
        }
    }
    p.cores.insert(1, c);
    p.pump();
    p.run_to(now + 1_000.0);
    assert!(p.cores.values().all(|c| c.topology() == Topology::Mesh));
    assert_eq!(p.links(5).len(), 7, "members mesh with the resumed host");
    assert_eq!(p.pc_pairs().len(), 8 * 7 / 2);

    // The host asks for its star back: members go back to one link each.
    p.cores
        .get_mut(&1)
        .unwrap()
        .update(Topology::Star.settings());
    p.pump();
    p.run_to(p.now + 1_000.0);
    assert_star(&p);
}

#[test]
fn a_topology_on_the_rooms_view_wins_at_once() {
    let mut c = core(false);
    online(&mut c, "turn");
    let id = c.join("ABCDE", "game", "", Value::Null);
    c.drain();
    let mut r = room(2, &[1, 2, 3]);
    r["topology"] = json!("star");
    c.on_text(&json!({"t": "ok", "id": id, "room": r}).to_string(), 0.0);
    c.tick(10.0);
    assert!(c.linked(1) && !c.linked(3));
    assert!(!c
        .drain()
        .iter()
        .any(|a| matches!(a, Action::CreatePc { mid: 3, .. })));
}

#[test]
fn without_an_announcement_a_member_meshes_or_keeps_its_own_choice_after_the_wait() {
    // An old host announces nothing. A member with no choice holds its
    // member-to-member offers for TOPOLOGY_WAIT_MS, then meshes (as old hosts
    // expect); the host link starts at once.
    let mut c = core(false);
    online(&mut c, "turn");
    let id = c.join("ABCDE", "game", "", Value::Null);
    c.drain();
    c.on_text(
        &json!({"t": "ok", "id": id, "room": room(2, &[1, 2, 3])}).to_string(),
        0.0,
    );
    c.tick(10.0);
    let acts = c.drain();
    assert!(!acts
        .iter()
        .any(|a| matches!(a, Action::CreatePc { mid: 3, .. })));
    c.tick(TOPOLOGY_WAIT_MS + 10.0);
    assert!(c.drain().iter().any(|a| matches!(
        a,
        Action::CreatePc {
            mid: 3,
            offerer: true,
            ..
        }
    )));
    assert_eq!(c.topology(), Topology::Mesh);

    // A star member stays a star.
    let mut s = core(false);
    online(&mut s, "turn");
    let id = s.join_with("ABCDE", "game", "", Value::Null, Topology::Star.settings());
    s.drain();
    s.on_text(
        &json!({"t": "ok", "id": id, "room": room(2, &[1, 2, 3])}).to_string(),
        0.0,
    );
    s.tick(TOPOLOGY_WAIT_MS + 10.0);
    assert!(s.linked(1) && !s.linked(3));
    assert_eq!(s.topology(), Topology::Star);
}

#[test]
fn a_star_member_ignores_offers_from_other_members() {
    let mut c = core(false);
    online(&mut c, "turn");
    let id = c.join_with("ABCDE", "game", "", Value::Null, Topology::Star.settings());
    c.drain();
    c.on_text(
        &json!({"t": "ok", "id": id, "room": room(3, &[1, 2, 3])}).to_string(),
        0.0,
    );
    c.drain();
    c.on_text(
        &json!({"t": "signal", "from": 2, "data": {"pc": "turn", "gen": 1, "type": "offer"}})
            .to_string(),
        1.0,
    );
    assert!(!c.linked(2));
    assert!(!c
        .drain()
        .iter()
        .any(|a| matches!(a, Action::CreatePc { .. } | Action::PcSignal { .. })));
}

#[test]
fn in_a_star_members_send_to_the_host_and_are_told_when_they_cant() {
    let mut c = core(true);
    online(&mut c, "ws");
    let id = c.join_with("ABCDE", "game", "", Value::Null, Topology::Star.settings());
    c.drain();
    c.on_text(
        &json!({"t": "ok", "id": id, "room": room(2, &[1, 2, 3, 4])}).to_string(),
        0.0,
    );
    c.drain();
    let frames_to = |acts: &[Action]| -> Vec<u16> {
        acts.iter()
            .filter_map(|a| match a {
                Action::SendBinary(b) if b[0] == RELAY_FRAME || b[0] == RELAY_BUNDLE => {
                    Some(u16::from_be_bytes([b[1], b[2]]))
                }
                _ => None,
            })
            .collect()
    };
    // Broadcast reaches the host only.
    c.send(BROADCAST, false, b"all", 5.0);
    let acts = c.drain();
    let to: BTreeSet<u16> = frames_to(&acts).into_iter().collect();
    assert_eq!(to, BTreeSet::from([1]));
    // A member we have no link to: nothing sent, one clear error.
    c.send(3, true, b"hi", 6.0);
    let acts = c.drain();
    assert!(!frames_to(&acts).contains(&3));
    let errs: Vec<Event> = events(&acts)
        .into_iter()
        .filter(|e| matches!(e, Event::Error { .. }))
        .collect();
    assert_eq!(errs.len(), 1);
    assert!(
        matches!(&errs[0], Event::Error { message } if message.contains("star") && message.contains("member 1"))
    );
    c.send(3, true, b"again", 7.0);
    assert!(events(&c.drain()).is_empty(), "said once per member");
    // The host is fine.
    c.send(1, true, b"to host", 8.0);
    assert!(frames_to(&c.drain()).contains(&1));
}

// ── auth: signing in on a live connection ──

fn hello_token(c: &mut Core, now: f64) -> Value {
    c.on_socket_closed(now);
    c.tick(now + 10_000.0);
    c.on_socket_open(now + 10_000.0);
    let t = texts(&c.drain());
    let hello = t.iter().find(|v| v["t"] == "hello").expect("a hello");
    hello.get("player_token").cloned().unwrap_or(Value::Null)
}

#[test]
fn auth_sends_its_frame_with_a_request_id() {
    let mut c = in_room(2, &[1, 2]);
    let id = c.auth(Some("pt_new".into()));
    assert_eq!(texts(&c.drain()), vec![json!({"t": "auth", "id": id, "player_token": "pt_new"})]);
    let out = c.auth(None);
    assert_ne!(out, id);
    let sent = texts(&c.drain());
    assert_eq!(sent, vec![json!({"t": "auth", "id": out, "player_token": null})]);
    assert!(sent[0].get("player_token").is_some(), "sign-out sends an explicit null");
}

#[test]
fn auth_ok_keeps_the_token_for_every_later_hello() {
    let mut c = in_room(2, &[1, 2]);
    assert_eq!(c.player_token(), None);
    let id = c.auth(Some("pt_new".into()));
    c.drain();
    c.on_text(&json!({"t": "ok", "id": id, "signed_in": true, "player_id": "p_1", "changed": true}).to_string(), 1.0);
    assert_eq!(
        events(&c.drain()),
        vec![Event::Authed { req: id, signed_in: true, player_id: Some("p_1".into()), changed: true }]
    );
    assert_eq!(c.player_token(), Some("pt_new"));
    assert!(c.room().is_some(), "same room");
    // A dropped socket: the resume's hello carries the new token.
    assert_eq!(hello_token(&mut c, 2.0), json!("pt_new"));

    // A renewed token: changed false.
    c.on_text(
        &json!({"t": "welcome", "resumed": true, "relay": "ws", "ice_servers": [], "room": room(2, &[1, 2])}).to_string(),
        10_002.0,
    );
    c.drain();
    assert!(c.online() && c.room().is_some());
    let id = c.auth(Some("pt_renewed".into()));
    c.drain();
    c.on_text(&json!({"t": "ok", "id": id, "signed_in": true, "player_id": "p_1", "changed": false}).to_string(), 1.0);
    assert!(matches!(&events(&c.drain())[..], [Event::Authed { changed: false, .. }]));
    assert_eq!(c.player_token(), Some("pt_renewed"));

    // Sign out: later hellos send no token.
    let id = c.auth(None);
    c.drain();
    c.on_text(&json!({"t": "ok", "id": id, "signed_in": false, "changed": true}).to_string(), 1.0);
    assert_eq!(
        events(&c.drain()),
        vec![Event::Authed { req: id, signed_in: false, player_id: None, changed: true }]
    );
    assert_eq!(c.player_token(), None);
    assert_eq!(hello_token(&mut c, 3.0), Value::Null);
}

#[test]
fn auth_refusals_parse_and_keep_the_old_token() {
    for (code, want, retry) in [
        ("bad_token", AuthErrorCode::BadToken, None),
        ("player_mismatch", AuthErrorCode::PlayerMismatch, None),
        ("rate_limited", AuthErrorCode::RateLimited, Some(12_000u64)),
        ("something_new", AuthErrorCode::Other("something_new".into()), None),
    ] {
        let mut c = core(true);
        c.cfg.player_token = Some("pt_old".into());
        online(&mut c, "ws");
        let id = c.auth(Some("pt_other".into()));
        c.drain();
        let mut err = json!({"t": "err", "id": id, "code": code, "message": "no"});
        if let Some(ms) = retry {
            err["retry_after_ms"] = json!(ms);
        }
        c.on_text(&err.to_string(), 1.0);
        assert_eq!(
            events(&c.drain()),
            vec![Event::AuthFailed { req: id, code: want, message: "no".into(), retry_after_ms: retry }],
            "{code}: only AuthFailed (no Failed / RateLimited)"
        );
        assert_eq!(c.player_token(), Some("pt_old"), "{code}");
        assert_eq!(hello_token(&mut c, 2.0), json!("pt_old"), "{code}");
    }
}

#[test]
fn auth_offline_or_dropped_fails_offline_and_keeps_the_old_token() {
    let mut c = core(true);
    c.cfg.player_token = Some("pt_old".into());
    let id = c.auth(Some("pt_new".into()));
    let a = c.drain();
    assert!(texts(&a).is_empty(), "nothing sent while offline");
    assert!(matches!(&events(&a)[..], [Event::AuthFailed { req, code: AuthErrorCode::Offline, .. }] if *req == id));

    online(&mut c, "ws");
    let id = c.auth(Some("pt_new".into()));
    c.drain();
    c.on_socket_closed(1.0);
    assert!(events(&c.drain())
        .iter()
        .any(|e| matches!(e, Event::AuthFailed { req, code: AuthErrorCode::Offline, .. } if *req == id)));
    // A late ok for the dead request (it can't come on a new socket, but be safe) changes nothing.
    c.on_text(&json!({"t": "ok", "id": id, "signed_in": true, "player_id": "p_1", "changed": true}).to_string(), 2.0);
    assert_eq!(c.player_token(), Some("pt_old"));
    assert_eq!(hello_token(&mut c, 3.0), json!("pt_old"));
}

#[test]
fn auth_events_serialize_for_the_web() {
    assert_eq!(
        serde_json::to_value(Event::Authed { req: 7, signed_in: true, player_id: Some("p_1".into()), changed: true }).unwrap(),
        json!({"ev": "authed", "req": 7, "signed_in": true, "player_id": "p_1", "changed": true})
    );
    assert_eq!(
        serde_json::to_value(Event::AuthFailed {
            req: 7,
            code: AuthErrorCode::RateLimited,
            message: "busy".into(),
            retry_after_ms: Some(500)
        })
        .unwrap(),
        json!({"ev": "auth_failed", "req": 7, "code": "rate_limited", "message": "busy", "retry_after_ms": 500})
    );
}

#[test]
fn restricted_paths_only_build_and_use_what_they_allow() {
    // A probe forcing TURN: no direct pc, no answer to a direct offer, and
    // nothing goes out on (or comes in from) the ws relay.
    let mut c = core(false);
    c.cfg.paths = vec![PathId::Turn];
    online(&mut c, "turn");
    let id = c.join("ABCDE", "game", "", Value::Null);
    c.drain();
    c.on_text(
        &json!({"t": "ok", "id": id, "room": room(1, &[1, 3])}).to_string(),
        0.0,
    );
    c.tick(1.0);
    let paths: Vec<PathId> = c
        .drain()
        .into_iter()
        .filter_map(|a| match a {
            Action::CreatePc { path, .. } => Some(path),
            _ => None,
        })
        .collect();
    assert_eq!(paths, vec![PathId::Turn]);
    c.send(3, true, b"x", 2.0);
    assert!(
        !c.drain().iter().any(|a| matches!(a, Action::SendBinary(_))),
        "nothing on the ws relay"
    );
    assert!(!c.link(3).unwrap().path(PathId::Ws).open);
    c.on_binary(
        &[RELAY_FRAME, 0, 3, 0x10, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
        3.0,
    );
    assert!(!c.link(3).unwrap().path(PathId::Ws).open, "ws stays shut");

    let mut d = core(false);
    d.cfg.paths = vec![PathId::Turn];
    online(&mut d, "turn");
    let id = d.join("ABCDE", "game", "", Value::Null);
    d.drain();
    d.on_text(
        &json!({"t": "ok", "id": id, "room": room(2, &[1, 2])}).to_string(),
        0.0,
    );
    d.drain();
    d.on_text(&json!({"t": "signal", "from": 1, "data": {"pc": "direct", "gen": 1, "type": "offer", "sdp": "x"}}).to_string(), 1.0);
    assert!(!d
        .drain()
        .iter()
        .any(|a| matches!(a, Action::CreatePc { .. } | Action::PcSignal { .. })));
}

#[test]
fn a_blackholed_path_drops_both_ways_then_recovers() {
    let mut a = core(true);
    online(&mut a, "ws");
    let id = a.join("ABCDE", "game", "", Value::Null);
    a.drain();
    a.on_text(
        &json!({"t": "ok", "id": id, "room": room(1, &[1, 2])}).to_string(),
        0.0,
    );
    a.drain();
    a.blackhole(PathId::Ws, true);
    a.send(2, false, b"lost", 1.0);
    assert!(!a.drain().iter().any(|x| matches!(x, Action::SendBinary(_))));
    let mut f = vec![RELAY_FRAME, 0, 2, 0x20];
    f.extend_from_slice(b"in");
    a.on_binary(&f, 2.0);
    assert!(!events(&a.drain())
        .iter()
        .any(|e| matches!(e, Event::Message { .. })));
    a.blackhole(PathId::Ws, false);
    a.send(2, false, b"back", 3.0);
    assert!(a
        .drain()
        .iter()
        .any(|x| matches!(x, Action::SendBinary(b) if b.ends_with(b"back"))));
    a.on_binary(&f, 4.0);
    assert!(events(&a.drain())
        .iter()
        .any(|e| matches!(e, Event::Message { bytes, .. } if bytes == b"in")));
}

#[test]
fn stats_carry_the_drivers_ice_report() {
    let mut c = core(false);
    online(&mut c, "turn");
    let id = c.join("ABCDE", "game", "", Value::Null);
    c.drain();
    c.on_text(
        &json!({"t": "ok", "id": id, "room": room(1, &[1, 3])}).to_string(),
        0.0,
    );
    c.tick(1.0);
    let gen = c
        .drain()
        .into_iter()
        .find_map(|a| match a {
            Action::CreatePc {
                path: PathId::Turn,
                gen,
                ..
            } => Some(gen),
            _ => None,
        })
        .unwrap();
    c.on_pc_info(3, PathId::Turn, gen + 1, json!({"local": "stale"}));
    assert!(c.stats()["peers"]["3"]["paths"]["turn"]["ice"].is_null());
    c.on_pc_info(3, PathId::Turn, gen, json!({"local": "relay"}));
    assert_eq!(
        c.stats()["peers"]["3"]["paths"]["turn"]["ice"]["local"],
        "relay"
    );
}

/// relay-world (c'): after a 15 s UDP outage play took 6.7-28.7 s to get
/// back onto WebRTC, because rebuild attempts made during the outage (which
/// never open) ran their full timeout and the backoff grew to 10 s. A path
/// that died after being open retries every second with a short timeout.
#[test]
fn a_path_lost_in_an_outage_is_rebuilt_on_a_short_leash() {
    let mut c = core(false);
    online(&mut c, "turn");
    let id = c.join("ABCDE", "game", "", Value::Null);
    c.drain();
    c.on_text(&json!({"t": "ok", "id": id, "room": room(1, &[1, 2])}).to_string(), 0.0);
    c.tick(1.0);
    c.drain();
    c.on_pc_open(2, PathId::Direct, 1, 100.0);
    // The network goes: the driver closes the pc at 10 s.
    c.on_pc_closed(2, PathId::Direct, 1, 10_000.0);
    let mut starts = Vec::new();
    let mut gen = 1;
    let mut t = 10_000.0;
    while t < 40_000.0 {
        t += 50.0;
        c.on_text("pong", t);
        c.tick(t);
        for a in c.drain() {
            if let Action::CreatePc { path: PathId::Direct, gen: g, .. } = a {
                starts.push(t);
                gen = g;
            }
        }
    }
    // Every attempt times out (still down): one start per 4.5 s + 1 s.
    let gaps: Vec<f64> = starts.windows(2).map(|w| w[1] - w[0]).collect();
    assert!(starts[0] - 10_000.0 <= 1_050.0, "first retry after {} ms", starts[0] - 10_000.0);
    assert!(gaps.iter().all(|g| *g <= 5_600.0), "attempts {gaps:?}");
    // Back up: the next attempt opens.
    c.on_pc_open(2, PathId::Direct, gen, t);
    c.on_pc_closed(2, PathId::Direct, gen, t + 100.0);
    // A new loss starts a new short leash.
    c.on_text("pong", t + 1_200.0);
    c.tick(t + 1_200.0);
    assert!(c.drain().iter().any(|a| matches!(a, Action::CreatePc { path: PathId::Direct, .. })));
}

#[test]
fn a_path_that_never_opened_keeps_the_normal_backoff() {
    let mut c = core(false);
    online(&mut c, "turn");
    let id = c.join("ABCDE", "game", "", Value::Null);
    c.drain();
    c.on_text(&json!({"t": "ok", "id": id, "room": room(1, &[1, 2])}).to_string(), 0.0);
    c.tick(1.0);
    c.drain();
    // Never opened: times out after PC_OPEN_TIMEOUT_MS, then 1 s, 2 s, 4 s...
    let mut starts = Vec::new();
    let mut t = 1.0;
    while t < 40_000.0 {
        t += 50.0;
        c.on_text("pong", t);
        c.tick(t);
        for a in c.drain() {
            if matches!(a, Action::CreatePc { path: PathId::Direct, .. }) {
                starts.push(t);
            }
        }
    }
    let gaps: Vec<f64> = starts.windows(2).map(|w| w[1] - w[0]).collect();
    assert!(gaps.len() >= 2 && gaps[1] > gaps[0] + 500.0, "backoff grows: {gaps:?}");
    assert!(gaps[0] >= PC_OPEN_TIMEOUT_MS, "full timeout: {gaps:?}");
}

/// syd's join on 2026-11-24 failed with `internal: Error: Network
/// connection lost` (a Durable Object call lost in transit). Such a join is
/// sent again (same id, the edge's join is idempotent per conn) with
/// backoff, and the game hears only the final outcome.
#[test]
fn a_join_that_fails_transiently_is_retried_with_backoff() {
    let mut c = core(true);
    online(&mut c, "ws");
    let id = c.join("ABCDE", "game", "Ann", Value::Null);
    let sent = texts(&c.drain());
    assert_eq!(sent.iter().filter(|t| t["t"] == "join").count(), 1);
    let lost = json!({"t": "err", "id": id, "code": "internal", "message": "Error: Network connection lost."}).to_string();
    c.on_text(&lost, 100.0);
    assert!(events(&c.drain()).is_empty(), "no Failed while retrying");
    c.tick(100.0 + JOIN_RETRY_MS - 1.0);
    assert!(texts(&c.drain()).is_empty(), "waits out the backoff");
    c.tick(100.0 + JOIN_RETRY_MS);
    let again = texts(&c.drain());
    assert_eq!(again.len(), 1);
    assert_eq!(again[0]["t"], "join");
    assert_eq!(again[0]["id"], id);
    assert_eq!(again[0]["name"], "Ann");
    // Second failure: twice the wait, then it lands.
    c.on_text(&lost, 400.0);
    c.tick(400.0 + JOIN_RETRY_MS);
    assert!(texts(&c.drain()).is_empty());
    c.tick(400.0 + 2.0 * JOIN_RETRY_MS);
    assert_eq!(texts(&c.drain())[0]["id"], id);
    c.on_text(&json!({"t": "ok", "id": id, "room": room(2, &[1, 2])}).to_string(), 1000.0);
    let evs = events(&c.drain());
    assert!(evs.iter().any(|e| matches!(e, Event::Joined { req, .. } if *req == id)));
    assert!(!evs.iter().any(|e| matches!(e, Event::Failed { .. })));
}

#[test]
fn a_join_gives_up_after_the_cap_and_never_retries_real_refusals() {
    let mut c = core(true);
    online(&mut c, "ws");
    let id = c.join("ABCDE", "game", "", Value::Null);
    c.drain();
    let lost = json!({"t": "err", "id": id, "code": "internal", "message": "lost"}).to_string();
    let mut t = 0.0;
    for _ in 0..JOIN_RETRIES {
        c.on_text(&lost, t);
        t += 1_000.0;
        c.tick(t);
        assert_eq!(texts(&c.drain()).len(), 1, "retried");
    }
    c.on_text(&lost, t);
    let evs = events(&c.drain());
    assert!(evs.iter().any(|e| matches!(e, Event::Failed { req, code, .. } if *req == id && code == "internal")));
    c.tick(t + 1_000.0);
    assert!(texts(&c.drain()).is_empty(), "no retry after the cap");

    // A refusal is not transient: straight to the game.
    let id = c.join("ZZZZZ", "game", "", Value::Null);
    c.drain();
    c.on_text(&json!({"t": "err", "id": id, "code": "not_found", "message": "no room"}).to_string(), t);
    assert!(events(&c.drain()).iter().any(|e| matches!(e, Event::Failed { req, code, .. } if *req == id && code == "not_found")));
    c.tick(t + 1_000.0);
    assert!(texts(&c.drain()).is_empty());
}

#[test]
fn a_join_waiting_for_its_retry_fails_once_when_the_socket_drops() {
    let mut c = core(true);
    online(&mut c, "ws");
    let id = c.join("ABCDE", "game", "", Value::Null);
    c.drain();
    c.on_text(&json!({"t": "err", "id": id, "code": "internal", "message": "lost"}).to_string(), 0.0);
    c.on_socket_closed(10.0);
    let failed = |evs: &[Event]| evs.iter().filter(|e| matches!(e, Event::Failed { req, .. } if *req == id)).count();
    assert_eq!(failed(&events(&c.drain())), 1);
    c.tick(2_000.0);
    let acts = c.drain();
    assert!(texts(&acts).iter().all(|t| t["t"] != "join"), "no retry on a dropped socket");
    assert_eq!(failed(&events(&acts)), 0);
}

// ── Network stats (netstats.rs) ──

/// A member (mid 2) of host 1's room, online on an edge that asks for net stats every `every` ms.
fn member_with_stats(every: Option<u64>) -> Core {
    let mut c = core(false);
    c.tick(0.0);
    c.on_socket_open(0.0);
    let mut w = json!({"t": "welcome", "resumed": false, "relay": "turn", "ice_servers": [{"urls": ["stun:s:3478", "turn:t:3478"], "username": "u", "credential": "p"}]});
    if let Some(ms) = every {
        w["net_stats_ms"] = json!(ms);
    }
    c.on_text(&w.to_string(), 0.0);
    let id = c.join("ABCDE", "game", "", Value::Null);
    c.drain();
    c.on_text(
        &json!({"t": "ok", "id": id, "room": room(2, &[1, 2])}).to_string(),
        0.0,
    );
    c.drain();
    c
}

fn net_stats(actions: &[Action]) -> Vec<Value> {
    texts(actions)
        .into_iter()
        .filter(|t| t["t"] == "net_stats")
        .collect()
}

/// Tick (keeping the socket alive) up to `to` ms, returning every action.
fn run(c: &mut Core, from: f64, to: f64) -> Vec<Action> {
    let mut out = Vec::new();
    let mut t = from;
    while t < to {
        t += 100.0;
        c.on_text("pong", t);
        c.tick(t);
        out.extend(c.drain());
    }
    out
}

#[test]
fn net_stats_report_every_interval_with_the_links_paths() {
    let mut c = member_with_stats(Some(30_000));
    let mut acts = run(&mut c, 0.0, 1_000.0);
    // The direct path opens at 1 s and its candidates are read; the turn path times out.
    let gen = |acts: &[Action], path: PathId| {
        acts.iter()
            .filter_map(|a| match a {
                Action::CreatePc {
                    mid: 1,
                    path: p,
                    gen,
                    ..
                } if *p == path => Some(*gen),
                _ => None,
            })
            .last()
    };
    // mid 2 answers: the host (1) offers. Hand it offers for both paths.
    for pc in ["turn", "direct"] {
        let sig = json!({"t": "signal", "from": 1, "data": {"pc": pc, "gen": 1, "type": "offer", "sdp": "x"}});
        c.on_text(&sig.to_string(), 1_000.0);
    }
    acts.extend(c.drain());
    let g_direct = gen(&acts, PathId::Direct).expect("direct pc");
    c.on_pc_open(1, PathId::Direct, g_direct, 1_000.0);
    c.on_pc_candidates(1, PathId::Direct, g_direct, "srflx", "host");
    c.on_pc_candidates(1, PathId::Direct, g_direct, "bogus", "host");
    let acts = run(&mut c, 1_000.0, 29_000.0);
    assert!(net_stats(&acts).is_empty(), "nothing before the interval");
    let acts = run(&mut c, 29_000.0, 31_000.0);
    let r = net_stats(&acts);
    assert_eq!(r.len(), 1, "one report");
    assert_eq!(r[0]["v"], 1);
    assert_eq!(r[0]["final"], false);
    let links = r[0]["links"].as_array().unwrap();
    assert_eq!(links.len(), 1);
    let l = &links[0];
    assert_eq!(l["mid"], 1);
    assert_eq!(l["new"], true);
    assert_eq!(l["paths"]["direct"]["opened_ms"], 1000);
    assert_eq!(l["paths"]["direct"]["cand"], json!(["srflx", "host"]));
    assert_eq!(l["paths"]["direct"]["open"], true);
    assert_eq!(l["paths"]["ws"]["opened_ms"], 0);
    assert_eq!(l["paths"]["turn"]["fails"], 1, "turn timed out at 12 s");
    let on: u64 = l["on_ms"]
        .as_object()
        .unwrap()
        .values()
        .map(|v| v.as_u64().unwrap())
        .sum();
    assert!(
        (29_000..=31_000).contains(&on),
        "time on paths adds up to the interval: {on}"
    );
    // No addresses, no player ids: only these keys.
    let text = r[0].to_string();
    assert!(
        !text.contains("stun:") && !text.contains("player"),
        "{text}"
    );
    // The next one is 30 s later, without the once-only facts.
    let acts = run(&mut c, 31_000.0, 61_000.0);
    let r2 = net_stats(&acts);
    assert_eq!(r2.len(), 1);
    let l2 = &r2[0]["links"][0];
    assert!(l2.get("new").is_none());
    assert!(l2["paths"]["direct"].get("opened_ms").is_none());
    assert!(l2["paths"]["direct"].get("cand").is_none());
}

#[test]
fn net_stats_final_report_comes_before_leave() {
    let mut c = member_with_stats(Some(30_000));
    run(&mut c, 0.0, 5_000.0);
    c.leave();
    let sent = texts(&c.drain());
    let kinds: Vec<&str> = sent.iter().map(|t| t["t"].as_str().unwrap()).collect();
    assert_eq!(kinds, vec!["net_stats", "leave"]);
    assert_eq!(sent[0]["final"], true);
    assert_eq!(sent[0]["links"][0]["mid"], 1);
}

#[test]
fn net_stats_only_when_the_edge_asks_and_only_from_one_end() {
    // An older edge: no net_stats_ms in its welcome, no report ever.
    let mut c = member_with_stats(None);
    assert!(net_stats(&run(&mut c, 0.0, 70_000.0)).is_empty());
    c.leave();
    assert!(net_stats(&c.drain()).is_empty());
    // Opted out: none either, and the hello doesn't ask.
    let mut c = core(true);
    c.cfg.no_net_stats = true;
    c.tick(0.0);
    c.on_socket_open(0.0);
    assert_eq!(texts(&c.drain())[0]["caps"], json!(["reset", "relay_multi", "leave_ack"]));
    c.on_text(
        r#"{"t":"welcome","resumed":false,"relay":"ws","ice_servers":[],"net_stats_ms":30000}"#,
        0.0,
    );
    let id = c.join("ABCDE", "game", "", Value::Null);
    c.on_text(
        &json!({"t": "ok", "id": id, "room": room(2, &[1, 2])}).to_string(),
        0.0,
    );
    assert!(net_stats(&run(&mut c, 0.0, 40_000.0)).is_empty());
    // The host reports nothing (its members do).
    let mut h = core(true);
    h.tick(0.0);
    h.on_socket_open(0.0);
    h.on_text(
        r#"{"t":"welcome","resumed":false,"relay":"ws","ice_servers":[],"net_stats_ms":30000}"#,
        0.0,
    );
    let id = h.create("g", Some(4), "game", "H", Value::Null);
    h.on_text(
        &json!({"t": "ok", "id": id, "room": room(1, &[1])}).to_string(),
        0.0,
    );
    h.on_text(
        &json!({"t": "member_joined", "member": member_json(2)}).to_string(),
        0.0,
    );
    assert!(h.link(2).is_some());
    assert!(net_stats(&run(&mut h, 0.0, 40_000.0)).is_empty());
}

#[test]
fn net_stats_a_link_that_ends_goes_in_the_next_report() {
    let mut c = core(true);
    c.tick(0.0);
    c.on_socket_open(0.0);
    c.on_text(
        r#"{"t":"welcome","resumed":false,"relay":"ws","ice_servers":[],"net_stats_ms":30000}"#,
        0.0,
    );
    let id = c.join("ABCDE", "game", "", Value::Null);
    let mut r = room(2, &[1, 2, 3]);
    r["topology"] = json!("mesh");
    c.on_text(&json!({"t": "ok", "id": id, "room": r}).to_string(), 0.0);
    run(&mut c, 0.0, 10_000.0);
    assert!(c.link(3).is_some());
    c.on_text(r#"{"t":"member_left","mid":3,"reason":"left"}"#, 10_000.0);
    let acts = run(&mut c, 10_000.0, 31_000.0);
    let rep = net_stats(&acts);
    assert_eq!(rep.len(), 1);
    let links = rep[0]["links"].as_array().unwrap();
    let ended: Vec<&Value> = links.iter().filter(|l| l["ended"] == true).collect();
    assert_eq!(ended.len(), 1);
    assert_eq!(ended[0]["mid"], 3, "2 < 3: mid 2 reports that mesh link");
    assert!(links
        .iter()
        .any(|l| l["mid"] == 1 && l.get("ended").is_none()));
    // ws only: stuck on ws isn't said for an engine that never tries WebRTC.
    assert!(links.iter().all(|l| l.get("stuck_ws").is_none()));
}

#[test]
fn net_stats_never_holds_up_leave() {
    // In a room with a report due: leave goes out in the same drain, right after the
    // final net_stats frame, and nothing waits on an answer to it.
    let mut c = member_with_stats(Some(30_000));
    run(&mut c, 0.0, 29_900.0);
    let id = c.leave();
    let acts = c.drain();
    let sent = texts(&acts);
    assert_eq!(sent.len(), 2);
    assert_eq!((sent[0]["t"].as_str(), sent[0]["final"].as_bool()), (Some("net_stats"), Some(true)));
    assert_eq!(sent[1]["t"], "leave");
    assert_eq!(sent[1]["id"], id);
    assert!(sent[0].get("id").is_none(), "net_stats is not a request: nothing waits for a reply");
    assert!(c.room().is_none(), "out of the room at once, as before");
    assert!(events(&acts).is_empty());
    // No report is due later either: the links are gone with the room.
    assert!(net_stats(&run(&mut c, 29_900.0, 70_000.0)).is_empty());

    // The socket already gone (a phone quitting as its network drops): no net_stats is
    // queued, and leave behaves exactly as it does without stats.
    let mut d = member_with_stats(Some(30_000));
    run(&mut d, 0.0, 5_000.0);
    d.on_socket_closed(5_000.0);
    d.drain();
    let id = d.leave();
    let acts = d.drain();
    assert!(net_stats(&acts).is_empty());
    assert!(matches!(&events(&acts)[..], [Event::Failed { req, code, .. }] if *req == id && code == "offline"));
}

// ── Coalescing per link and flush ──

/// A peer in a room with members 1 and 2 over the ws relay, its first
/// flush (and the ping it carries) already sent.
fn relay_pair(you: u16) -> Core {
    let mut c = core(true);
    online(&mut c, "ws");
    let id = c.join("ABCDE", "game", "", Value::Null);
    c.drain();
    c.on_text(
        &json!({"t": "ok", "id": id, "room": room(you, &[1, 2])}).to_string(),
        0.0,
    );
    c.flush(0.0);
    c.drain();
    c
}

fn binaries(actions: Vec<Action>) -> Vec<Vec<u8>> {
    actions
        .into_iter()
        .filter_map(|a| match a {
            Action::SendBinary(b) => Some(b),
            _ => None,
        })
        .collect()
}

/// The datagrams in one relay frame, as a receiver splits it.
fn unpack(f: &[u8]) -> Vec<Vec<u8>> {
    if f[0] == RELAY_FRAME {
        return vec![f[3..].to_vec()];
    }
    assert_eq!(f[0], RELAY_BUNDLE);
    let n = f[3] as usize;
    let mut out = Vec::new();
    let mut i = 4;
    for _ in 0..n {
        let len = u16::from_le_bytes([f[i], f[i + 1]]) as usize;
        out.push(f[i + 2..i + 2 + len].to_vec());
        i += 2 + len;
    }
    assert_eq!(i, f.len(), "bundle has trailing bytes");
    out
}

/// Feed frames sent to member 2 into `b` (member 2) as if from member 1.
fn deliver(b: &mut Core, frames: &[Vec<u8>], now: f64) -> Vec<(bool, Vec<u8>)> {
    for f in frames {
        let mut f = f.clone();
        f[1..3].copy_from_slice(&1u16.to_be_bytes());
        b.on_binary(&f, now);
    }
    events(&b.drain())
        .into_iter()
        .filter_map(|e| match e {
            Event::Message {
                from: 1,
                reliable,
                bytes,
            } => Some((reliable, bytes)),
            _ => None,
        })
        .collect()
}

#[test]
fn a_lone_send_is_one_plain_relay_frame_as_before() {
    let mut a = relay_pair(1);
    a.send(2, false, b"hi", 1.0);
    assert_eq!(
        binaries(a.drain()),
        vec![vec![RELAY_FRAME, 0, 2, crate::link::UNREL, b'h', b'i']]
    );
}

#[test]
fn a_ticks_sends_to_one_link_go_out_as_one_frame_in_order() {
    let mut a = relay_pair(1);
    for i in 0..3u8 {
        a.queue(2, false, &[b'i', i]);
    }
    a.flush(1.0);
    let frames = binaries(a.drain());
    assert_eq!(frames.len(), 1, "{frames:?}");
    assert_eq!(frames[0][0], RELAY_BUNDLE);
    assert_eq!(frames[0][1..3], [0, 2]);
    let mut b = relay_pair(2);
    let got = deliver(&mut b, &frames, 2.0);
    assert_eq!(
        got,
        (0..3u8).map(|i| (false, vec![b'i', i])).collect::<Vec<_>>()
    );
}

#[test]
fn reliable_and_unreliable_never_share_a_frame() {
    let mut a = relay_pair(1);
    a.queue(2, false, b"u1");
    a.queue(2, true, b"r1");
    a.queue(2, false, b"u2");
    a.queue(2, true, b"r2");
    a.flush(1.0);
    let frames = binaries(a.drain());
    assert_eq!(frames.len(), 2, "{frames:?}");
    use crate::link::{ACK, REL};
    for f in &frames {
        let kinds: Vec<bool> = unpack(f)
            .iter()
            .map(|d| d[0] == REL || d[0] == ACK)
            .collect();
        assert!(
            kinds.iter().all(|k| *k == kinds[0]),
            "a frame mixes classes: {f:?}"
        );
    }
    let mut b = relay_pair(2);
    let got = deliver(&mut b, &frames, 2.0);
    let unrel: Vec<&[u8]> = got.iter().filter(|m| !m.0).map(|m| &m.1[..]).collect();
    let rel: Vec<&[u8]> = got.iter().filter(|m| m.0).map(|m| &m.1[..]).collect();
    assert_eq!(unrel, vec![&b"u1"[..], b"u2"]);
    assert_eq!(rel, vec![&b"r1"[..], b"r2"]);
}

#[test]
fn a_batch_over_the_relay_max_splits_in_order() {
    let mut a = relay_pair(1);
    // 200 × 1 KB unreliable: about 200 KB, so at least 4 frames.
    let msgs: Vec<Vec<u8>> = (0..200u16)
        .map(|i| {
            let mut m = vec![(i % 251) as u8; 1024];
            m[..2].copy_from_slice(&i.to_be_bytes());
            m
        })
        .collect();
    for m in &msgs {
        a.queue(2, false, m);
    }
    a.flush(1.0);
    let frames = binaries(a.drain());
    assert!(frames.len() >= 4, "{}", frames.len());
    for f in &frames {
        assert!(f.len() - 3 <= MAX_RELAY_PAYLOAD, "frame payload {}", f.len() - 3);
    }
    let mut b = relay_pair(2);
    let got = deliver(&mut b, &frames, 2.0);
    assert_eq!(got.len(), msgs.len());
    for (g, m) in got.iter().zip(&msgs) {
        assert_eq!((g.0, &g.1), (false, m));
    }
}

#[test]
fn a_large_reliable_burst_splits_under_the_relay_max_and_arrives_whole() {
    let mut a = relay_pair(1);
    // 300 KB reliable: hundreds of ARQ fragments, more than one frame holds.
    let big: Vec<u8> = (0..300_000u32).map(|i| (i % 253) as u8).collect();
    a.queue(2, true, &big);
    a.queue(2, true, b"after");
    a.flush(1.0);
    let frames = binaries(a.drain());
    assert!(frames.len() >= 5, "{}", frames.len());
    for f in &frames {
        assert!(f.len() - 3 <= MAX_RELAY_PAYLOAD, "frame payload {}", f.len() - 3);
    }
    let mut b = relay_pair(2);
    let got = deliver(&mut b, &frames, 2.0);
    assert_eq!(got, vec![(true, big), (true, b"after".to_vec())]);
}

#[test]
fn relay_frames_split_on_count_size_and_class_keeping_order() {
    use crate::link::{ACK, REL, UNREL};
    let d = |k: u8, i: u16, len: usize| {
        let mut v = vec![k];
        v.extend_from_slice(&i.to_be_bytes());
        v.resize(len.max(3), 7);
        v
    };
    // Count cap: 300 tiny datagrams → 255 + 45.
    let tiny: Vec<Vec<u8>> = (0..300).map(|i| d(UNREL, i, 3)).collect();
    let frames = relay_frames(9, tiny.clone());
    assert_eq!(frames.len(), 2);
    assert_eq!(frames[0][3], 255);
    assert_eq!(frames.iter().flat_map(|f| unpack(f)).collect::<Vec<_>>(), tiny);
    // Size cap: payload exactly at the max fits; one byte more splits.
    let len = (MAX_RELAY_PAYLOAD - 1) / 2 - 2;
    let fit = vec![d(UNREL, 0, len), d(UNREL, 1, len)];
    assert_eq!(relay_frames(9, fit.clone()).len(), 1);
    assert_eq!(relay_frames(9, fit)[0].len() - 3, MAX_RELAY_PAYLOAD - 1);
    let over = vec![d(UNREL, 0, len), d(UNREL, 1, len + 2)];
    let frames = relay_frames(9, over.clone());
    assert_eq!(frames.len(), 2);
    assert!(frames.iter().all(|f| f[0] == RELAY_FRAME));
    assert_eq!(frames.iter().flat_map(|f| unpack(f)).collect::<Vec<_>>(), over);
    // Classes: reliable first here because it came first; each keeps order.
    let mixed = vec![
        d(REL, 0, 8),
        d(UNREL, 1, 8),
        d(ACK, 2, 13),
        d(UNREL, 3, 8),
        d(REL, 4, 8),
    ];
    let frames = relay_frames(9, mixed.clone());
    assert_eq!(frames.len(), 2);
    assert_eq!(
        unpack(&frames[0]),
        vec![mixed[0].clone(), mixed[2].clone(), mixed[4].clone()]
    );
    assert_eq!(unpack(&frames[1]), vec![mixed[1].clone(), mixed[3].clone()]);
    assert!(frames.iter().all(|f| f[1..3] == [0, 9]));
}

// ── RELAY_MULTI: one upload for an unreliable frame several ws members get alike ──

/// The host (member 1) of a room with members 2..=n, everyone on the ws
/// relay, on an edge whose welcome says (or doesn't) `relay_multi`; the
/// first flush and its pings out of the way.
fn multi_host(n: u16, multi: bool) -> Core {
    let mut c = core(true);
    c.tick(0.0);
    c.on_socket_open(0.0);
    let mut w = json!({"t": "welcome", "resumed": false, "relay": "ws", "ice_servers": []});
    if multi {
        w["relay_multi"] = json!(true);
    }
    c.on_text(&w.to_string(), 0.0);
    c.drain();
    let id = c.join("ABCDE", "game", "", Value::Null);
    c.drain();
    let mids: Vec<u16> = (1..=n).collect();
    c.on_text(
        &json!({"t": "ok", "id": id, "room": room(1, &mids)}).to_string(),
        0.0,
    );
    c.flush(1.0);
    c.drain();
    c
}

/// A RELAY_MULTI's inner kind, members and payload.
fn multi_parts(f: &[u8]) -> (u8, Vec<u16>, Vec<u8>) {
    assert_eq!(f[0], RELAY_MULTI);
    let n = f[2] as usize;
    let mids = (0..n)
        .map(|i| u16::from_be_bytes([f[3 + 2 * i], f[4 + 2 * i]]))
        .collect();
    (f[1], mids, f[3 + 2 * n..].to_vec())
}

/// What the edge sends `to` for one client frame: a RELAY_MULTI's plain
/// frame for each member it lists, a plain frame to `to` as it is; frames
/// for other members are left out. From member 1.
fn edge_delivers(frames: &[Vec<u8>], to: u16) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    for f in frames {
        if f[0] == RELAY_MULTI {
            let (kind, mids, payload) = multi_parts(f);
            if mids.contains(&to) {
                let mut d = vec![kind, 0, 1];
                d.extend_from_slice(&payload);
                out.push(d);
            }
        } else if u16::from_be_bytes([f[1], f[2]]) == to {
            let mut d = f.clone();
            d[1..3].copy_from_slice(&1u16.to_be_bytes());
            out.push(d);
        }
    }
    out
}

#[test]
fn hello_asks_for_relay_multi_and_only_its_welcome_turns_it_on() {
    let mut c = core(true);
    c.tick(0.0);
    c.on_socket_open(0.0);
    let caps = texts(&c.drain())[0]["caps"].clone();
    assert!(caps.as_array().unwrap().contains(&json!(RELAY_MULTI_CAP)));
    assert!(!multi_host(3, false).relay_multi);
    assert!(multi_host(3, true).relay_multi);
}

#[test]
fn an_unreliable_send_to_several_ws_members_goes_up_once() {
    let mut c = multi_host(5, true);
    c.send(BROADCAST, false, b"state", 2.0);
    let frames = binaries(c.drain());
    assert_eq!(frames.len(), 1, "{frames:?}");
    let (kind, mids, payload) = multi_parts(&frames[0]);
    assert_eq!(kind, RELAY_FRAME);
    assert_eq!(mids, vec![2, 3, 4, 5]);
    // Exactly the datagram each member's RELAY_FRAME would have carried.
    assert_eq!(payload, [&[crate::link::UNREL][..], b"state"].concat());
}

#[test]
fn a_ticks_unreliable_flush_to_several_members_is_one_multi_bundle() {
    let mut c = multi_host(4, true);
    for i in 0..3u8 {
        c.queue(BROADCAST, false, &[b't', i]);
    }
    c.flush(2.0);
    let frames = binaries(c.drain());
    assert_eq!(frames.len(), 1, "{frames:?}");
    let (kind, mids, _) = multi_parts(&frames[0]);
    assert_eq!(kind, RELAY_BUNDLE);
    assert_eq!(mids, vec![2, 3, 4]);
    // What member 3 gets from the edge is what it got from the bundle before.
    let mut old = multi_host(4, false);
    for i in 0..3u8 {
        old.queue(BROADCAST, false, &[b't', i]);
    }
    old.flush(2.0);
    let before = binaries(old.drain());
    assert_eq!(before.len(), 3);
    assert_eq!(edge_delivers(&frames, 3), edge_delivers(&before, 3));
    let mut b = relay_pair(2);
    let got = deliver(&mut b, &edge_delivers(&frames, 2), 3.0);
    assert_eq!(
        got,
        (0..3u8).map(|i| (false, vec![b't', i])).collect::<Vec<_>>()
    );
}

#[test]
fn every_member_gets_from_the_edge_what_per_member_frames_gave_it() {
    let run = |multi: bool| {
        let mut c = multi_host(5, multi);
        c.queue(BROADCAST, false, b"all");
        c.queue(3, false, b"just 3");
        c.queue(4, true, b"rel 4");
        c.flush(2.0);
        c.send(BROADCAST, false, b"again", 3.0);
        binaries(c.drain())
    };
    let (with, without) = (run(true), run(false));
    assert!(with.iter().any(|f| f[0] == RELAY_MULTI), "{with:?}");
    assert!(without.iter().all(|f| f[0] != RELAY_MULTI));
    assert!(with.len() < without.len());
    for m in 2..=5 {
        assert_eq!(edge_delivers(&with, m), edge_delivers(&without, m), "member {m}");
    }
}

#[test]
fn reliable_stays_per_member_frames() {
    let mut c = multi_host(4, true);
    c.send(BROADCAST, true, b"important", 2.0);
    let frames = binaries(c.drain());
    assert_eq!(frames.len(), 3, "{frames:?}");
    assert!(frames.iter().all(|f| f[0] == RELAY_FRAME));
    let to: Vec<u16> = frames
        .iter()
        .map(|f| u16::from_be_bytes([f[1], f[2]]))
        .collect();
    assert_eq!(to, vec![2, 3, 4]);
}

#[test]
fn a_single_member_gets_a_plain_frame() {
    let mut c = multi_host(4, true);
    c.send(3, false, b"just you", 2.0);
    let frames = binaries(c.drain());
    assert_eq!(
        frames,
        vec![[&[RELAY_FRAME, 0, 3, crate::link::UNREL][..], b"just you"].concat()]
    );
    // A broadcast in a room of two: one other member, a plain frame.
    let mut c = multi_host(2, true);
    c.send(BROADCAST, false, b"x", 2.0);
    let frames = binaries(c.drain());
    assert_eq!(frames.len(), 1);
    assert_eq!(frames[0][..3], [RELAY_FRAME, 0, 2]);
}

#[test]
fn an_old_edge_gets_per_member_frames_as_before() {
    // Its welcome never says relay_multi: an unknown frame kind there is dropped silently.
    let mut c = multi_host(5, false);
    c.send(BROADCAST, false, b"state", 2.0);
    let frames = binaries(c.drain());
    assert_eq!(frames.len(), 4, "{frames:?}");
    for (f, m) in frames.iter().zip(2u16..) {
        assert_eq!(
            *f,
            [&[RELAY_FRAME][..], &m.to_be_bytes(), &[crate::link::UNREL], b"state"].concat()
        );
    }
}

#[test]
fn a_member_with_its_own_unreliable_frame_keeps_it_and_the_rest_share() {
    let mut c = multi_host(4, true);
    c.queue(3, false, b"yours");
    c.queue(BROADCAST, false, b"state");
    c.queue(4, true, b"rel");
    c.flush(2.0);
    let frames = binaries(c.drain());
    let multis: Vec<_> = frames.iter().filter(|f| f[0] == RELAY_MULTI).collect();
    assert_eq!(multis.len(), 1, "{frames:?}");
    // 2 and 4 get "state" alike (4's reliable message is its other class); 3's bundle is its own.
    assert_eq!(multi_parts(multis[0]).1, vec![2, 4]);
    let own: Vec<u16> = frames
        .iter()
        .filter(|f| f[0] != RELAY_MULTI)
        .map(|f| u16::from_be_bytes([f[1], f[2]]))
        .collect();
    assert_eq!(own, vec![3, 4]);
}

#[test]
fn webrtc_members_get_it_on_their_path_and_are_not_in_the_multi() {
    let mut c = multi_host(4, true);
    // Member 3 plays over a direct WebRTC path, its ws path closed.
    {
        let link = &mut c.peers.get_mut(&3).unwrap().link;
        link.restrict(&[PathId::Direct], 2.0);
        link.set_open(PathId::Direct, true, 2.0);
        let mut pong = vec![0x11];
        pong.extend_from_slice(&1u32.to_le_bytes());
        pong.extend_from_slice(&1.5f64.to_le_bytes());
        link.on_datagram(PathId::Direct, &pong, 2.0);
        assert_eq!(link.current(), PathId::Direct);
    }
    c.flush(2.0);
    c.drain();
    c.send(BROADCAST, false, b"state", 3.0);
    let acts = c.drain();
    let pc: Vec<_> = acts
        .iter()
        .filter_map(|a| match a {
            Action::PcSend { mid, path, bytes } => Some((*mid, *path, bytes.clone())),
            _ => None,
        })
        .collect();
    let frames = binaries(acts);
    assert_eq!(frames.len(), 1, "{frames:?}");
    assert_eq!(multi_parts(&frames[0]).1, vec![2, 4]);
    assert!(pc.iter().any(|(m, p, b)| *m == 3 && *p == PathId::Direct && b.ends_with(b"state")), "{pc:?}");
}

#[test]
fn multi_frames_list_at_most_relay_multi_max_members() {
    let ws: Vec<(u16, Vec<Vec<u8>>)> = (2..=40u16)
        .map(|m| (m, vec![[&[crate::link::UNREL][..], b"s"].concat()]))
        .collect();
    let frames = relay_multi_frames(ws);
    assert_eq!(frames.len(), 2, "{frames:?}");
    let (_, a, _) = multi_parts(&frames[0]);
    let (_, b, _) = multi_parts(&frames[1]);
    assert_eq!(a.len(), RELAY_MULTI_MAX);
    assert_eq!(a.into_iter().chain(b).collect::<Vec<_>>(), (2..=40).collect::<Vec<u16>>());
    // A last list of one is that member's plain frame.
    let ws: Vec<(u16, Vec<Vec<u8>>)> = (2..=(RELAY_MULTI_MAX as u16 + 2))
        .map(|m| (m, vec![[&[crate::link::UNREL][..], b"s"].concat()]))
        .collect();
    let frames = relay_multi_frames(ws);
    assert_eq!(frames.len(), 2);
    assert_eq!(frames[1][..3], [RELAY_FRAME, 0, RELAY_MULTI_MAX as u8 + 2]);
}

#[test]
fn pings_and_mixed_frames_are_never_shared() {
    use crate::link::{ACK, PING};
    let unrel = [&[crate::link::UNREL][..], b"s"].concat();
    let ping = vec![PING, 1, 0, 0, 0];
    let ack = vec![ACK, 1, 0, 0, 0];
    let ws = vec![
        (2u16, vec![ping.clone(), unrel.clone()]),
        (3u16, vec![ping.clone(), unrel.clone()]),
        (4u16, vec![ack.clone()]),
        (5u16, vec![ack.clone()]),
    ];
    let frames = relay_multi_frames(ws);
    assert!(frames.iter().all(|f| f[0] != RELAY_MULTI), "{frames:?}");
    assert_eq!(frames.len(), 4);
}

#[test]
fn different_payloads_in_one_flush_each_get_their_own_multi() {
    let mut c = multi_host(5, true);
    c.queue(2, false, b"left");
    c.queue(3, false, b"left");
    c.queue(4, false, b"right");
    c.queue(5, false, b"right");
    c.flush(2.0);
    let frames = binaries(c.drain());
    assert_eq!(frames.len(), 2, "{frames:?}");
    let parts: Vec<_> = frames.iter().map(|f| multi_parts(f)).collect();
    assert_eq!(parts[0].1, vec![2, 3]);
    assert!(parts[0].2.ends_with(b"left"));
    assert_eq!(parts[1].1, vec![4, 5]);
    assert!(parts[1].2.ends_with(b"right"));
}

#[test]
fn a_flush_mixing_reliable_and_unreliable_shares_only_the_unreliable() {
    use crate::link::{ACK, REL};
    let mut c = multi_host(4, true);
    c.queue(BROADCAST, false, b"u1");
    c.queue(BROADCAST, true, b"r1");
    c.queue(BROADCAST, false, b"u2");
    c.queue(BROADCAST, true, b"r2");
    c.flush(2.0);
    let frames = binaries(c.drain());
    let multis: Vec<_> = frames.iter().filter(|f| f[0] == RELAY_MULTI).collect();
    assert_eq!(multis.len(), 1, "{frames:?}");
    let (kind, mids, payload) = multi_parts(multis[0]);
    assert_eq!(mids, vec![2, 3, 4]);
    // The multi: the two unreliable messages and nothing else.
    let mut as_frame = vec![kind, 0, 1];
    as_frame.extend_from_slice(&payload);
    let inside = unpack(&as_frame);
    assert_eq!(
        inside,
        vec![
            [&[crate::link::UNREL][..], b"u1"].concat(),
            [&[crate::link::UNREL][..], b"u2"].concat()
        ]
    );
    assert!(multi_payload_unreliable(kind, &payload));
    // The reliable ones: per member, one frame each, only ARQ traffic.
    let own: Vec<_> = frames.iter().filter(|f| f[0] != RELAY_MULTI).collect();
    let to: Vec<u16> = own.iter().map(|f| u16::from_be_bytes([f[1], f[2]])).collect();
    assert_eq!(to, vec![2, 3, 4], "{frames:?}");
    for f in &own {
        let ds = unpack(f);
        assert!(ds.iter().all(|d| d[0] == REL || d[0] == ACK), "{f:?}");
        assert_eq!(ds.len(), 2);
    }
    // And each member hears all four.
    let mut b = relay_pair(2);
    let got = deliver(&mut b, &edge_delivers(&frames, 2), 3.0);
    let mut got: Vec<_> = got.into_iter().map(|(r, m)| (r, String::from_utf8(m).unwrap())).collect();
    got.sort();
    assert_eq!(
        got,
        vec![
            (false, "u1".into()),
            (false, "u2".into()),
            (true, "r1".into()),
            (true, "r2".into())
        ]
    );
}

#[test]
fn the_multi_check_refuses_anything_but_unreliable_messages() {
    use crate::link::{ACK, PING, PONG, REL, UNREL};
    let bundle = |ds: &[&[u8]]| {
        let mut p = vec![ds.len() as u8];
        for d in ds {
            p.extend_from_slice(&(d.len() as u16).to_le_bytes());
            p.extend_from_slice(d);
        }
        p
    };
    assert!(multi_payload_unreliable(RELAY_FRAME, &[UNREL, 1]));
    assert!(multi_payload_unreliable(RELAY_BUNDLE, &bundle(&[&[UNREL, 1], &[UNREL]])));
    for bad in [REL, ACK, PING, PONG] {
        assert!(!multi_payload_unreliable(RELAY_FRAME, &[bad, 1]));
        assert!(!multi_payload_unreliable(RELAY_BUNDLE, &bundle(&[&[UNREL, 1], &[bad, 1]])));
    }
    assert!(!multi_payload_unreliable(RELAY_FRAME, &[]));
    assert!(!multi_payload_unreliable(RELAY_BUNDLE, &[]));
    assert!(!multi_payload_unreliable(RELAY_BUNDLE, &[0]));
    // Short, or trailing bytes after the count says it is done.
    assert!(!multi_payload_unreliable(RELAY_BUNDLE, &[2, 2, 0, UNREL, 1]));
    let mut extra = bundle(&[&[UNREL, 1]]);
    extra.push(REL);
    assert!(!multi_payload_unreliable(RELAY_BUNDLE, &extra));
    assert!(!multi_payload_unreliable(RELAY_MULTI, &[UNREL]));
}

// ── Session socket connect timeout ──

fn connects(actions: &[Action]) -> usize {
    actions.iter().filter(|a| matches!(a, Action::Connect { .. })).count()
}

#[test]
fn a_socket_stuck_connecting_is_given_up_and_retried_with_backoff() {
    // The edge closed an up socket (1013): the retry is immediate, and its
    // WebSocket then never fires open or close.
    let mut c = core(true);
    online(&mut c, "ws");
    c.on_socket_closed(1_000.0);
    c.drain();
    c.tick(1_000.0);
    assert_eq!(connects(&c.drain()), 1, "first retry is immediate");
    c.tick(1_000.0 + SOCK_CONNECT_TIMEOUT_MS);
    assert!(c.drain().is_empty(), "still waiting at the timeout");
    let gave_up = 1_000.0 + SOCK_CONNECT_TIMEOUT_MS + 10.0;
    c.tick(gave_up);
    assert_eq!(connects(&c.drain()), 0, "a failed connect backs off");
    assert!(matches!(c.sock, Sock::Down { abandoned: true, .. }));
    let at = retry_at(&c);
    assert!((RECONNECT_BACKOFF_MS[1]..=RECONNECT_BACKOFF_MS[1] * (1.0 + RECONNECT_JITTER)).contains(&(at - gave_up)));
    c.tick(at - 10.0);
    assert!(c.drain().is_empty());
    c.tick(at);
    assert_eq!(connects(&c.drain()), 1, "a new attempt per the backoff");
    // The new socket opens and the session resumes.
    c.on_socket_open(gave_up + 300.0);
    assert!(texts(&c.drain()).iter().any(|t| t["t"] == "hello"));
    c.on_text(r#"{"t":"welcome","resumed":true,"relay":"ws","ice_servers":[]}"#, gave_up + 310.0);
    assert!(c.online());
}

#[test]
fn a_late_open_or_close_from_an_abandoned_socket_is_ignored() {
    let mut c = core(true);
    c.tick(0.0);
    assert_eq!(connects(&c.drain()), 1);
    let t = SOCK_CONNECT_TIMEOUT_MS + 1.0;
    c.tick(t);
    c.drain();
    assert!(matches!(c.sock, Sock::Down { abandoned: true, .. }));
    let attempt = c.attempt;
    c.on_socket_open(t + 5.0);
    assert!(c.drain().is_empty(), "no hello on the abandoned socket");
    c.on_socket_closed(t + 6.0);
    assert!(c.drain().is_empty());
    assert_eq!(c.attempt, attempt, "a late close does not back off again");
    assert!(matches!(c.sock, Sock::Down { abandoned: true, .. }));
    // The backoff still runs and the next socket works as usual.
    c.tick(retry_at(&c));
    assert_eq!(connects(&c.drain()), 1);
    c.on_socket_open(t + 300.0);
    assert!(texts(&c.drain()).iter().any(|t| t["t"] == "hello"));
    // A close of the live socket is a real close again.
    c.on_socket_closed(t + 400.0);
    assert_eq!(c.attempt, attempt + 1);
}

#[test]
fn a_socket_that_opens_before_the_timeout_is_kept() {
    let mut c = core(true);
    c.tick(0.0);
    assert_eq!(connects(&c.drain()), 1);
    c.tick(SOCK_CONNECT_TIMEOUT_MS - 10.0);
    assert!(c.drain().is_empty());
    c.on_socket_open(SOCK_CONNECT_TIMEOUT_MS - 5.0);
    assert!(texts(&c.drain()).iter().any(|t| t["t"] == "hello"));
    // Past the connect timeout: the open socket is under the keepalive
    // rules (Hello), not the connect timeout.
    c.tick(SOCK_CONNECT_TIMEOUT_MS + 100.0);
    let acts = c.drain();
    assert_eq!(connects(&acts), 0);
    assert!(matches!(c.sock, Sock::Hello));
    c.on_text(
        r#"{"t":"welcome","resumed":false,"relay":"ws","ice_servers":[]}"#,
        SOCK_CONNECT_TIMEOUT_MS + 200.0,
    );
    assert!(c.online());
}

// ── A held create/join has exactly one outcome ──

fn outcomes(evs: &[Event], id: u32) -> (usize, usize) {
    let failed = evs.iter().filter(|e| matches!(e, Event::Failed { req, .. } if *req == id)).count();
    let joined = evs.iter().filter(|e| matches!(e, Event::Joined { req, .. } if *req == id)).count();
    (failed, joined)
}

/// A join made while Partii is unreachable; connects keep hanging (and are
/// given up per `SOCK_CONNECT_TIMEOUT_MS`) until the socket comes up at `up`.
fn held_join_until(up: f64) -> (Core, u32, Vec<Event>, Vec<Value>) {
    let mut c = core(true);
    let id = c.join("ABCDE", "game", "", Value::Null);
    let mut evs = events(&c.drain());
    let mut sent = Vec::new();
    let mut t = 0.0;
    while t < up {
        c.tick(t);
        evs.extend(events(&c.drain()));
        t += 10.0;
    }
    // Whatever attempt is current opens now.
    if !matches!(c.sock, Sock::Connecting { .. }) {
        c.sock = Sock::Connecting { since: up };
    }
    c.on_socket_open(up);
    c.on_text(r#"{"t":"welcome","resumed":false,"relay":"ws","ice_servers":[]}"#, up);
    let acts = c.drain();
    evs.extend(events(&acts));
    sent.extend(texts(&acts));
    (c, id, evs, sent)
}

#[test]
fn a_held_join_whose_socket_comes_up_in_time_succeeds_once() {
    let (mut c, id, mut evs, sent) = held_join_until(9_000.0);
    assert_eq!(sent.iter().filter(|t| t["t"] == "join" && t["id"] == id).count(), 1);
    c.on_text(&json!({"t": "ok", "id": id, "room": room(2, &[1, 2])}).to_string(), 9_100.0);
    evs.extend(events(&c.drain()));
    // Past the offline deadline: nothing more for it.
    for t in [11_000.0, 20_000.0] {
        c.tick(t);
        evs.extend(events(&c.drain()));
    }
    assert_eq!(outcomes(&evs, id), (0, 1), "one success, no failure");
}

#[test]
fn a_held_join_whose_socket_comes_up_late_fails_once_and_is_not_sent() {
    let (mut c, id, mut evs, sent) = held_join_until(11_000.0);
    assert_eq!(outcomes(&evs, id), (1, 0), "failed once at the deadline");
    assert!(sent.iter().all(|t| t["t"] != "join"), "not sent after failing");
    // It was never sent, so no reply can come; a later drop and the
    // backoff after it fail nothing again.
    c.on_socket_closed(12_000.0);
    evs.extend(events(&c.drain()));
    c.tick(30_000.0);
    evs.extend(events(&c.drain()));
    assert_eq!(outcomes(&evs, id), (1, 0), "no late success, no second failure");
    assert!(c.room().is_none());
}

// ── Leaving (PROTOCOL.md "Leaving"): ack on the socket, else POST once ──

/// A host in room ABCDE on an edge that does (`ack`) or doesn't ack leaves.
fn leave_host(ack: bool) -> Core {
    let mut c = core(true);
    c.tick(0.0);
    c.on_socket_open(0.0);
    let w = if ack {
        json!({"t": "welcome", "resumed": false, "relay": "ws", "ice_servers": [], "leave_ack": true})
    } else {
        json!({"t": "welcome", "resumed": false, "relay": "ws", "ice_servers": []})
    };
    c.on_text(&w.to_string(), 0.0);
    established(&mut c);
    let id = c.create("g", Some(4), "game", "H", Value::Null);
    c.on_text(&json!({"t": "ok", "id": id, "room": room(1, &[1, 2])}).to_string(), 0.0);
    c.drain();
    c
}

fn posts(actions: &[Action]) -> Vec<(String, Value)> {
    actions
        .iter()
        .filter_map(|a| match a {
            Action::PostLeave { url, body } => Some((url.clone(), serde_json::from_str(body).unwrap())),
            _ => None,
        })
        .collect()
}

#[test]
fn leave_on_an_acking_edge_sends_the_code_and_ends_on_the_ack() {
    let mut c = leave_host(true);
    c.tick(1_000.0);
    let id = c.leave();
    let acts = c.drain();
    let sent = texts(&acts);
    assert_eq!(sent, vec![json!({"t": "leave", "code": "ABCDE", "mid": 1, "id": id})]);
    assert!(c.room().is_none(), "out of the room at once");
    assert!(c.leaving());
    assert_eq!(c.leave_landed(), None);
    assert!(events(&acts).is_empty());
    c.on_text(&json!({"t": "ok", "id": id, "left": true, "code": "ABCDE"}).to_string(), 1_050.0);
    assert!(!c.leaving());
    assert_eq!(c.leave_landed(), Some(true));
    // Nothing more: no POST, no event, ever.
    let later = run(&mut c, 1_050.0, 3_000.0);
    assert!(posts(&later).is_empty());
    assert!(events(&later).iter().all(|e| !matches!(e, Event::Failed { .. })));
}

#[test]
fn leave_without_an_ack_posts_once_after_300_ms_and_is_over_by_500() {
    let mut c = leave_host(true);
    c.tick(1_000.0);
    let id = c.leave();
    c.drain();
    c.tick(1_000.0 + LEAVE_ACK_MS - 10.0);
    assert!(posts(&c.drain()).is_empty(), "waits for the ack first");
    c.tick(1_000.0 + LEAVE_ACK_MS);
    let p = posts(&c.drain());
    assert_eq!(p.len(), 1);
    assert_eq!(p[0].0, "https://edge.example/v1/leave");
    assert_eq!(p[0].1, json!({"conn": "c".repeat(20), "key": "pk", "code": "ABCDE", "mid": 1}));
    c.tick(1_000.0 + LEAVE_ACK_MS + 50.0);
    assert!(posts(&c.drain()).is_empty(), "once");
    assert!(c.leaving());
    c.on_leave_posted(true);
    assert!(!c.leaving());
    assert_eq!(c.leave_landed(), Some(true));
    // The socket's ack arriving late changes nothing and says nothing.
    c.on_text(&json!({"t": "ok", "id": id, "left": false}).to_string(), 1_400.0);
    assert!(events(&c.drain()).is_empty());
    assert_eq!(c.leave_landed(), Some(true));

    // A POST that never answers: over at LEAVE_MAX_MS all the same.
    let mut d = leave_host(true);
    d.tick(1_000.0);
    d.leave();
    d.tick(1_000.0 + LEAVE_ACK_MS);
    d.tick(1_000.0 + LEAVE_MAX_MS - 1.0);
    assert!(d.leaving());
    d.tick(1_000.0 + LEAVE_MAX_MS);
    assert!(!d.leaving());
    assert_eq!(d.leave_landed(), Some(false));
}

#[test]
fn leave_posts_at_once_when_the_socket_is_down_or_drops() {
    // Down already (a flooding host between 1006s): no socket leave, the POST now, no Failed.
    let mut c = leave_host(true);
    c.tick(1_000.0);
    c.on_socket_closed(1_000.0);
    c.drain();
    let id = c.leave();
    let acts = c.drain();
    assert!(texts(&acts).iter().all(|t| t["t"] != "leave"));
    assert_eq!(posts(&acts).len(), 1);
    assert!(events(&acts).iter().all(|e| !matches!(e, Event::Failed { req, .. } if *req == id)));
    assert!(c.leaving());

    // Drops right after the leave went on it: the POST goes then, not 300 ms later.
    let mut d = leave_host(true);
    d.tick(1_000.0);
    let id = d.leave();
    d.drain();
    d.on_socket_closed(1_010.0);
    let acts = d.drain();
    assert_eq!(posts(&acts).len(), 1);
    assert!(events(&acts).iter().all(|e| !matches!(e, Event::Failed { req, .. } if *req == id)));
    d.tick(1_000.0 + LEAVE_ACK_MS);
    assert!(posts(&d.drain()).is_empty(), "once");
}

#[test]
fn a_leave_posted_after_a_rejoin_names_the_old_seat() {
    // The leave's ack never comes and the game joins the same code again at once:
    // the POST 300 ms later is for the seat it left, not the new one.
    let mut c = leave_host(true);
    c.tick(1_000.0);
    c.leave();
    let id = c.join("ABCDE", "game", "H", Value::Null);
    c.on_text(&json!({"t": "ok", "id": id, "room": room(3, &[2, 3])}).to_string(), 1_050.0);
    c.drain();
    c.tick(1_000.0 + LEAVE_ACK_MS);
    let p = posts(&c.drain());
    assert_eq!(p.len(), 1);
    assert_eq!(p[0].1["mid"], 1);
    assert_eq!(c.room().map(|r| r.you), Some(3), "still in the new seat");
}

#[test]
fn an_error_reply_to_the_leave_posts_it() {
    let mut c = leave_host(true);
    c.tick(1_000.0);
    let id = c.leave();
    c.drain();
    c.on_text(&json!({"t": "err", "id": id, "code": "internal", "message": "x"}).to_string(), 1_020.0);
    let acts = c.drain();
    assert_eq!(posts(&acts).len(), 1);
    assert!(events(&acts).is_empty());
}

#[test]
fn a_resume_that_finds_the_left_room_leaves_it_again_instead_of_taking_it_back() {
    let mut c = leave_host(true);
    c.tick(1_000.0);
    c.on_socket_closed(1_000.0);
    // The reconnect is already under way (connecting) when the game leaves.
    c.tick(1_000.0);
    assert_eq!(connects(&c.drain()), 1);
    c.leave();
    c.drain();
    c.on_leave_posted(false);
    // The socket comes back and the edge still holds the seat.
    c.tick(2_000.0);
    c.on_socket_open(2_000.0);
    c.drain();
    c.on_text(
        &json!({"t": "welcome", "resumed": true, "relay": "ws", "ice_servers": [], "leave_ack": true, "room": room(1, &[1, 2])}).to_string(),
        2_000.0,
    );
    let acts = c.drain();
    let sent = texts(&acts);
    let leaves: Vec<&Value> = sent.iter().filter(|t| t["t"] == "leave").collect();
    assert_eq!(leaves.len(), 1);
    assert_eq!(leaves[0]["code"], "ABCDE");
    assert_eq!(leaves[0]["mid"], 1, "the seat the edge still holds");
    assert!(c.room().is_none());
    let ev = events(&acts);
    assert!(ev.iter().all(|e| !matches!(e, Event::Resumed { .. })), "{ev:?}");
    assert!(ev.iter().any(|e| matches!(e, Event::Online { resumed: true, .. })));
    // A later room of its own is entered as usual.
    let id = c.create("g", Some(4), "game", "H", Value::Null);
    c.on_text(&json!({"t": "ok", "id": id, "room": room(1, &[1])}).to_string(), 2_100.0);
    assert!(c.room().is_some());
}

#[test]
fn leave_on_an_older_edge_is_exactly_as_before() {
    let mut c = leave_host(false);
    let id = c.leave();
    let acts = c.drain();
    assert_eq!(texts(&acts), vec![json!({"t": "leave", "id": id})]);
    assert!(!c.leaving());
    assert!(posts(&acts).is_empty());
    assert!(posts(&run(&mut c, 0.0, 2_000.0)).is_empty());
}

#[test]
fn leave_during_a_resume_handshake_posts_and_rides_the_resumed_socket() {
    // sandii's flood run (staging, room DQPBM): the host's socket died (1006), the
    // engine reconnected and sent its hello, and the game called leave() before the
    // welcome came back. The leave used to fail `offline` unsent, and the welcome's
    // room was taken back (guests saw the host's links come up again, then
    // host_lost a minute later).
    let mut c = leave_host(true);
    c.tick(1_000.0);
    c.on_socket_closed(1_000.0);
    c.tick(1_000.0);
    c.on_socket_open(1_001.0);
    c.drain(); // the hello
    let id = c.leave();
    let acts = c.drain();
    assert!(texts(&acts).iter().all(|t| t["t"] != "leave"), "not on a socket still in its hello");
    assert_eq!(posts(&acts).len(), 1, "the POST goes at once");
    assert!(events(&acts).iter().all(|e| !matches!(e, Event::Failed { .. })));
    c.on_text(
        &json!({"t": "welcome", "resumed": true, "relay": "ws", "ice_servers": [], "leave_ack": true, "room": room(1, &[1, 2])}).to_string(),
        1_100.0,
    );
    let acts = c.drain();
    let sent = texts(&acts);
    assert_eq!(sent.iter().filter(|t| t["t"] == "leave").count(), 1);
    assert_eq!(sent.iter().find(|t| t["t"] == "leave").unwrap()["id"], id);
    assert!(c.room().is_none() && c.link(2).is_none(), "the room isn't taken back");
    assert!(events(&acts).iter().all(|e| !matches!(e, Event::Resumed { .. } | Event::PeerConnected { .. })));
    c.on_text(&json!({"t": "ok", "id": id, "left": false}).to_string(), 1_150.0);
    assert!(!c.leaving());
    assert_eq!(c.leave_landed(), Some(true));
}

#[test]
fn leave_during_a_reconnect_on_an_older_edge_never_takes_the_seat_back() {
    // sandii A1-linger (room NYKPA): leave() while reconnecting failed `offline`
    // and the resume a second later took the seat back (peer_connected x3).
    let mut c = leave_host(false);
    c.tick(1_000.0);
    c.on_socket_closed(1_000.0);
    c.drain();
    let id = c.leave();
    assert!(matches!(&events(&c.drain())[..], [Event::Failed { req, code, .. }] if *req == id && code == "offline"));
    c.tick(1_250.0);
    c.on_socket_open(1_260.0);
    c.drain();
    c.on_text(
        &json!({"t": "welcome", "resumed": true, "relay": "ws", "ice_servers": [], "room": room(1, &[1, 2])}).to_string(),
        1_300.0,
    );
    let acts = c.drain();
    assert_eq!(texts(&acts).iter().filter(|t| t["t"] == "leave" && t["code"] == "ABCDE").count(), 1, "the leave goes on the resumed socket");
    assert!(c.room().is_none() && c.link(2).is_none());
    assert!(events(&acts).iter().all(|e| !matches!(e, Event::Resumed { .. } | Event::PeerConnected { .. })));
}

#[test]
fn leave_during_a_reconnect_cancels_the_pending_reconnect_and_never_resumes_the_seat() {
    // Down with a reconnect pending (backoff) when the game leaves: the leave goes
    // by POST at once and the pending reconnect is cancelled, so no resume can take
    // the seat back.
    let mut c = leave_host(true);
    c.tick(1_000.0);
    c.on_socket_closed(1_000.0);
    c.drain();
    c.leave();
    assert_eq!(posts(&c.drain()).len(), 1);
    let later = run(&mut c, 1_000.0, 30_000.0);
    assert_eq!(connects(&later), 0, "no reconnect after leave()");
    assert!(c.room().is_none());
    assert!(events(&later).iter().all(|e| !matches!(e, Event::Resumed { .. } | Event::Online { .. } | Event::PeerConnected { .. })));
    // The game asks for a room again: the engine connects for it.
    c.create("g", Some(4), "game", "H", Value::Null);
    c.tick(30_100.0);
    assert_eq!(connects(&c.drain()), 1);

    // The socket drops while the leave waits for its ack: POST, and no reconnect either.
    let mut d = leave_host(true);
    d.tick(1_000.0);
    d.leave();
    d.drain();
    d.on_socket_closed(1_050.0);
    assert_eq!(posts(&d.drain()).len(), 1);
    assert_eq!(connects(&run(&mut d, 1_050.0, 20_000.0)), 0);
}

#[test]
fn leave_acked_or_posted_is_always_over_inside_the_bound() {
    // Acked at any point before LEAVE_ACK_MS: over then, no POST.
    for ack_at in [10.0, 150.0, LEAVE_ACK_MS - 1.0] {
        let mut c = leave_host(true);
        c.tick(1_000.0);
        let id = c.leave();
        c.drain();
        c.tick(1_000.0 + ack_at);
        c.on_text(&json!({"t": "ok", "id": id, "left": true, "code": "ABCDE"}).to_string(), 1_000.0 + ack_at);
        assert!(!c.leaving());
        assert_eq!(c.leave_landed(), Some(true));
        assert!(posts(&run(&mut c, 1_000.0 + ack_at, 2_000.0)).is_empty());
    }
    // No ack: the POST at LEAVE_ACK_MS; the leave is over by LEAVE_MAX_MS whether
    // the POST answers ok, fails, or never answers.
    for answer in [Some(true), Some(false), None] {
        let mut c = leave_host(true);
        c.tick(1_000.0);
        c.leave();
        c.drain();
        let mut t = 1_000.0;
        let mut posted_at = None;
        while c.leaving() && t < 1_000.0 + LEAVE_MAX_MS + 100.0 {
            t += TICK_MS;
            c.tick(t);
            if !posts(&c.drain()).is_empty() {
                posted_at = Some(t - 1_000.0);
                if let Some(ok) = answer {
                    c.on_leave_posted(ok);
                }
            }
        }
        assert_eq!(posted_at, Some(LEAVE_ACK_MS));
        assert!(!c.leaving());
        assert!(t - 1_000.0 <= LEAVE_MAX_MS, "over in {} ms", t - 1_000.0);
        assert_eq!(c.leave_landed(), Some(answer == Some(true)));
    }
}

// ── Reconnect backoff: a socket counts as up only once it has stayed up ──

/// When the core will next connect (its socket is down).
fn retry_at(c: &Core) -> f64 {
    match c.sock {
        Sock::Down { retry_at, .. } => retry_at,
        _ => panic!("socket not down"),
    }
}

fn welcome_at(c: &mut Core, t: f64) {
    c.on_socket_open(t);
    c.on_text(r#"{"t":"welcome","resumed":true,"relay":"ws","ice_servers":[]}"#, t);
    c.drain();
}

#[test]
fn a_socket_that_drops_soon_after_its_welcome_is_a_failed_connect() {
    // Staging 2026-12-05: an overloaded session object welcomed, then dropped
    // the socket again; reconnecting at once each time only fed its queue.
    let mut c = core(true);
    online(&mut c, "ws");
    c.tick(SOCK_STABLE_MS);
    c.on_text(r#"{"t":"pong"}"#, SOCK_STABLE_MS);
    c.on_socket_closed(SOCK_STABLE_MS);
    assert_eq!(retry_at(&c), SOCK_STABLE_MS, "a socket up for SOCK_STABLE_MS reconnects at once");
    c.tick(SOCK_STABLE_MS);
    assert_eq!(connects(&c.drain()), 1);
    let mut t = SOCK_STABLE_MS;
    let mut waits = vec![];
    for _ in 0..6 {
        welcome_at(&mut c, t + 10.0);
        // Up, but for less than SOCK_STABLE_MS: still a failed connect.
        let down = t + 10.0 + SOCK_STABLE_MS - 50.0;
        c.on_socket_closed(down);
        let w = retry_at(&c) - down;
        waits.push(w);
        t = retry_at(&c);
        c.tick(t);
        assert_eq!(connects(&c.drain()), 1);
    }
    for (i, w) in waits.iter().enumerate() {
        let base = RECONNECT_BACKOFF_MS[(i + 1).min(RECONNECT_BACKOFF_MS.len() - 1)];
        assert!((base..=base * (1.0 + RECONNECT_JITTER)).contains(w), "wait {i}: {w} for step {base} ({waits:?})");
    }
    // Up for SOCK_STABLE_MS (ticking, hearing pongs): the next drop starts over, at once.
    welcome_at(&mut c, t + 10.0);
    let mut now = t + 10.0;
    while now < t + 10.0 + SOCK_STABLE_MS {
        now += 100.0;
        c.tick(now);
        c.on_text(r#"{"t":"pong"}"#, now);
    }
    c.on_socket_closed(now);
    assert_eq!(retry_at(&c), now);
}

#[test]
fn a_1013_close_backs_off_however_long_the_socket_was_up() {
    let mut c = core(true);
    online(&mut c, "ws");
    c.tick(SOCK_STABLE_MS);
    c.on_socket_closed_code(SOCK_STABLE_MS, Some(CLOSE_TRY_AGAIN_LATER));
    let w = retry_at(&c) - SOCK_STABLE_MS;
    assert!((RECONNECT_BACKOFF_MS[1]..=RECONNECT_BACKOFF_MS[1] * (1.0 + RECONNECT_JITTER)).contains(&w), "{w}");
    c.tick(SOCK_STABLE_MS);
    assert_eq!(connects(&c.drain()), 0, "not at once");
    // Another 1013 right after its welcome: the backoff keeps growing.
    let t = retry_at(&c);
    c.tick(t);
    assert_eq!(connects(&c.drain()), 1);
    welcome_at(&mut c, t + 5.0);
    c.on_socket_closed_code(t + 100.0, Some(CLOSE_TRY_AGAIN_LATER));
    let w2 = retry_at(&c) - (t + 100.0);
    assert!(w2 >= RECONNECT_BACKOFF_MS[2], "{w2}");
    // Any other close code after a stable socket is the usual immediate retry.
    let mut d = core(true);
    online(&mut d, "ws");
    d.tick(SOCK_STABLE_MS);
    d.on_socket_closed_code(SOCK_STABLE_MS, Some(1006));
    assert_eq!(retry_at(&d), SOCK_STABLE_MS);
}

#[test]
fn reconnect_waits_are_jittered_so_engines_dropped_together_spread_out() {
    let mut waits = std::collections::BTreeSet::new();
    for _ in 0..20 {
        let mut c = core(true);
        c.tick(0.0);
        c.drain();
        c.on_socket_closed(0.0); // never opened: attempt 1
        let w = retry_at(&c);
        assert!((RECONNECT_BACKOFF_MS[1]..=RECONNECT_BACKOFF_MS[1] * (1.0 + RECONNECT_JITTER)).contains(&w));
        waits.insert(w.to_bits());
    }
    assert!(waits.len() > 10, "20 engines, {} distinct waits", waits.len());
}

#[test]
fn an_engine_stall_is_not_a_dead_socket() {
    // A tab whose main thread stalled for 5 s: the socket's frames are still
    // queued for it. Its first tick back must not drop the socket unread
    // (each such drop was another socket on the conn); a socket that then
    // stays silent is dropped as usual.
    let mut c = core(true);
    online(&mut c, "ws");
    let mut t = 0.0;
    while t < 2_000.0 {
        t += 16.0;
        c.tick(t);
        c.on_text(r#"{"t":"pong"}"#, t);
    }
    c.drain();
    t += 5_000.0;
    c.tick(t);
    assert!(c.online(), "still up after the engine's own stall");
    assert_eq!(connects(&c.drain()), 0);
    // A frame read now keeps it up; silence from here is a dead socket.
    c.on_text(r#"{"t":"pong"}"#, t + 1.0);
    let quiet = t + 1.0;
    while t < quiet + SOCK_DEAD_MS + 100.0 {
        t += 16.0;
        c.tick(t);
    }
    assert!(!c.online(), "a socket silent while the engine ticks is dead");
}

// ── A WebRTC path that can never open is not rebuilt forever ──

/// Starts of `path` to member 2 between `from` and `to` (every attempt times out), with TURN
/// opened at `turn_open_at` if given.
fn path_starts(path: PathId, turn_open_at: Option<f64>, to: f64) -> Vec<f64> {
    let mut c = core(false);
    online(&mut c, "turn");
    let id = c.join("ABCDE", "game", "", Value::Null);
    c.drain();
    c.on_text(&json!({"t": "ok", "id": id, "room": room(1, &[1, 2])}).to_string(), 0.0);
    c.tick(1.0);
    c.drain();
    // The first attempt went at 1 ms (drained above).
    let mut starts = vec![1.0];
    let mut turn_gen = 1;
    let mut t = 1.0;
    while t < to {
        t += 250.0;
        c.on_text("pong", t);
        c.tick(t);
        if let Some(at) = turn_open_at {
            if t >= at && c.peers[&2].pcs.get(&PathId::Turn).map(|p| p.phase) != Some(PcPhase::Open) {
                c.on_pc_open(2, PathId::Turn, turn_gen, t);
            }
        }
        for a in c.drain() {
            if let Action::CreatePc { path: p, gen, .. } = a {
                if p == path {
                    starts.push(t);
                }
                if p == PathId::Turn {
                    turn_gen = gen;
                }
            }
        }
    }
    starts
}

#[test]
fn a_direct_path_that_never_opens_backs_off_to_minutes_while_turn_carries_play() {
    // Staging 2026-12-05 (strict NAT): TURN open, the direct path failed and
    // was rebuilt every ~15 s per link for as long as the room lasted.
    let starts = path_starts(PathId::Direct, Some(2_000.0), 30.0 * 60_000.0);
    let gaps: Vec<f64> = starts.windows(2).map(|w| w[1] - w[0]).collect();
    // Each gap is the open timeout plus the wait: 30 s, 60 s, then 5 min.
    let waits: Vec<f64> = gaps.iter().map(|g| g - PC_OPEN_TIMEOUT_MS).collect();
    assert!(waits.len() >= 4, "{waits:?}");
    for (w, want) in waits.iter().zip(PC_RETRY_SLOW_MS.iter().chain(std::iter::repeat(&300_000.0))) {
        assert!((w - want).abs() <= 500.0, "waits {waits:?}");
    }
    // 30 minutes: a handful of attempts, not ~120.
    assert!(starts.len() <= 10, "{} attempts in 30 min", starts.len());
}

#[test]
fn a_path_that_never_opens_with_nothing_else_open_slows_down_after_the_fast_schedule() {
    let starts = path_starts(PathId::Direct, None, 20.0 * 60_000.0);
    let waits: Vec<f64> = starts.windows(2).map(|w| w[1] - w[0] - PC_OPEN_TIMEOUT_MS).collect();
    let want: Vec<f64> = PC_RETRY_MS.iter().chain(PC_RETRY_SLOW_MS.iter()).copied().collect();
    for (i, w) in waits.iter().enumerate() {
        let target = want[i.min(want.len() - 1)];
        assert!((w - target).abs() <= 500.0, "wait {i}: {waits:?}");
    }
    assert!(starts.len() <= 15, "{} attempts in 20 min", starts.len());
}

// ── A conn the edge mints (PROTOCOL.md "Connecting") ──

/// An engine with no conn of its own: the edge mints one.
fn core_minted() -> Core {
    let mut c = core(true);
    c.cfg.conn = String::new();
    c
}

const MINTED: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

fn connect_urls(actions: &[Action]) -> Vec<String> {
    actions
        .iter()
        .filter_map(|a| match a {
            Action::Connect { url } => Some(url.clone()),
            _ => None,
        })
        .collect()
}

fn minted_welcome(c: &mut Core, t: f64, resumed: bool, conn: &str) {
    c.on_socket_open(t);
    c.on_text(
        &json!({"t": "welcome", "resumed": resumed, "relay": "ws", "ice_servers": [], "conn": conn, "leave_ack": true}).to_string(),
        t,
    );
}

#[test]
fn with_no_conn_the_first_connect_goes_without_one() {
    let mut c = core_minted();
    assert_eq!(c.url(), "wss://edge.example/v1/connect");
    assert_eq!(c.conn(), "");
    c.tick(0.0);
    assert_eq!(connect_urls(&c.drain()), vec!["wss://edge.example/v1/connect".to_string()]);
    c.cfg.edge = "http://127.0.0.1:8787/".into();
    assert_eq!(c.url(), "ws://127.0.0.1:8787/v1/connect");
}

#[test]
fn the_welcomes_conn_is_kept_and_every_reconnect_resumes_with_it() {
    let mut c = core_minted();
    c.tick(0.0);
    c.drain();
    minted_welcome(&mut c, 10.0, false, MINTED);
    assert!(c.online());
    assert_eq!(c.conn(), MINTED);
    assert_eq!(c.url(), format!("wss://edge.example/v1/connect?conn={MINTED}"));
    // A dropped socket (up a while): the immediate retry resumes on the minted conn.
    established(&mut c);
    c.drain();
    c.on_socket_closed(5_000.0);
    assert_eq!(retry_at(&c), 5_000.0, "an established socket still reconnects at once");
    c.tick(5_000.0);
    assert_eq!(connect_urls(&c.drain()), vec![format!("wss://edge.example/v1/connect?conn={MINTED}")]);
    // The resume's hello is not fresh, and its welcome (naming the same conn, or none) keeps it.
    c.on_socket_open(5_010.0);
    let hello = texts(&c.drain());
    assert_eq!(hello[0]["fresh"], false);
    c.on_text(r#"{"t":"welcome","resumed":true,"relay":"ws","ice_servers":[]}"#, 5_020.0);
    assert_eq!(c.conn(), MINTED);
}

#[test]
fn a_welcome_never_replaces_a_conn_the_engine_has() {
    // Minted, then a welcome naming another: kept.
    let mut c = core_minted();
    c.tick(0.0);
    minted_welcome(&mut c, 0.0, false, MINTED);
    c.on_socket_closed(10.0);
    let t = retry_at(&c);
    c.tick(t);
    minted_welcome(&mut c, t, true, &"f".repeat(64));
    assert_eq!(c.conn(), MINTED);
    // The engine's own conn: a welcome's conn changes nothing.
    let mut d = core(true);
    d.tick(0.0);
    minted_welcome(&mut d, 0.0, false, MINTED);
    assert_eq!(d.conn(), "c".repeat(20));
    assert_eq!(d.url(), format!("wss://edge.example/v1/connect?conn={}", "c".repeat(20)));
}

#[test]
fn a_welcome_conn_that_isnt_one_is_ignored() {
    for bad in ["short", "has space and is long enough", "a/b?c=d&e=ffffffffffff", &"a".repeat(65)] {
        let mut c = core_minted();
        c.tick(0.0);
        minted_welcome(&mut c, 0.0, false, bad);
        assert_eq!(c.conn(), "", "{bad}");
        assert_eq!(c.url(), "wss://edge.example/v1/connect");
    }
}

#[test]
fn a_socket_dropped_before_its_welcome_connects_again_with_no_conn() {
    let mut c = core_minted();
    c.tick(0.0);
    c.drain();
    // Opened, said hello, dropped before the welcome: a failed connect (backoff step 1).
    c.on_socket_open(10.0);
    c.drain();
    c.on_socket_closed(20.0);
    let w = retry_at(&c) - 20.0;
    assert!((RECONNECT_BACKOFF_MS[1]..=RECONNECT_BACKOFF_MS[1] * (1.0 + RECONNECT_JITTER)).contains(&w), "{w}");
    let t = retry_at(&c);
    c.tick(t);
    assert_eq!(connect_urls(&c.drain()), vec!["wss://edge.example/v1/connect".to_string()]);
    // Never opened (refused, or a 1013 at the handshake): the next step, still no conn.
    c.on_socket_closed_code(t + 5.0, Some(CLOSE_TRY_AGAIN_LATER));
    let w2 = retry_at(&c) - (t + 5.0);
    assert!((RECONNECT_BACKOFF_MS[2]..=RECONNECT_BACKOFF_MS[2] * (1.0 + RECONNECT_JITTER)).contains(&w2), "{w2}");
    let t2 = retry_at(&c);
    c.tick(t2);
    assert_eq!(connect_urls(&c.drain()), vec!["wss://edge.example/v1/connect".to_string()]);
    // Stuck connecting past the timeout: given up, retried, still no conn.
    let gave_up = t2 + SOCK_CONNECT_TIMEOUT_MS + 10.0;
    c.tick(gave_up);
    c.drain();
    let t3 = retry_at(&c);
    c.tick(t3);
    assert_eq!(connect_urls(&c.drain()), vec!["wss://edge.example/v1/connect".to_string()]);
    assert_eq!(c.conn(), "");
    // At last a welcome: kept from then on.
    minted_welcome(&mut c, t3 + 10.0, false, MINTED);
    assert_eq!(c.conn(), MINTED);
    // Up but not SOCK_STABLE_MS: a failed connect, backing off as before, now resuming on the conn.
    c.on_socket_closed(t3 + 100.0);
    assert!(retry_at(&c) - (t3 + 100.0) >= RECONNECT_BACKOFF_MS[1]);
    c.tick(retry_at(&c));
    assert_eq!(connect_urls(&c.drain()), vec![format!("wss://edge.example/v1/connect?conn={MINTED}")]);
}

#[test]
fn the_leave_post_carries_the_minted_conn() {
    let mut c = core_minted();
    c.tick(0.0);
    minted_welcome(&mut c, 0.0, false, MINTED);
    established(&mut c);
    let id = c.create("g", Some(4), "game", "H", Value::Null);
    c.on_text(&json!({"t": "ok", "id": id, "room": room(1, &[1, 2])}).to_string(), 0.0);
    c.drain();
    c.tick(1_000.0);
    c.leave();
    c.drain();
    c.tick(1_000.0 + LEAVE_ACK_MS);
    let p = posts(&c.drain());
    assert_eq!(p.len(), 1);
    assert_eq!(p[0].1, json!({"conn": MINTED, "key": "pk", "code": "ABCDE", "mid": 1}));
}

// ── An edge from before minting (400 to a connect with no conn) ──

#[test]
fn an_edge_that_refuses_a_connect_with_no_conn_gets_one_of_ours_at_once() {
    let mut c = core_minted();
    c.tick(0.0);
    c.drain();
    c.on_socket_refused(30.0, 400);
    let own = c.conn().to_string();
    assert!(valid_conn(&own) && own.len() == 18, "{own}");
    assert_eq!(retry_at(&c), 30.0, "no backoff for the switch");
    c.tick(30.0);
    assert_eq!(connect_urls(&c.drain()), vec![format!("wss://edge.example/v1/connect?conn={own}")]);
    // That connect failing too backs off from the first step: the refused one was no attempt.
    c.on_socket_closed(40.0);
    let w = retry_at(&c) - 40.0;
    assert!((RECONNECT_BACKOFF_MS[1]..=RECONNECT_BACKOFF_MS[1] * (1.0 + RECONNECT_JITTER)).contains(&w), "{w}");
    // A later 400 (now to our own conn) is an ordinary failed connect, and the conn stays.
    let t = retry_at(&c);
    c.tick(t);
    c.drain();
    c.on_socket_refused(t + 5.0, 400);
    assert_eq!(c.conn(), own);
    let w2 = retry_at(&c) - (t + 5.0);
    assert!((RECONNECT_BACKOFF_MS[2]..=RECONNECT_BACKOFF_MS[2] * (1.0 + RECONNECT_JITTER)).contains(&w2), "{w2}");
    // The welcome on our own conn names no other (an old edge): nothing changes.
    let at = retry_at(&c);
    c.tick(at);
    minted_welcome(&mut c, at, false, MINTED);
    assert_eq!(c.conn(), own);
}

#[test]
fn other_refusals_keep_the_usual_backoff_and_no_conn() {
    let mut c = core_minted();
    c.tick(0.0);
    c.drain();
    c.on_socket_refused(10.0, 503);
    assert_eq!(c.conn(), "");
    let w = retry_at(&c) - 10.0;
    assert!((RECONNECT_BACKOFF_MS[1]..=RECONNECT_BACKOFF_MS[1] * (1.0 + RECONNECT_JITTER)).contains(&w), "{w}");
    c.tick(retry_at(&c));
    assert_eq!(connect_urls(&c.drain()), vec!["wss://edge.example/v1/connect".to_string()]);
    // A 400 to an engine's own conn: a failed connect, the conn kept.
    let mut d = core(true);
    d.tick(0.0);
    d.drain();
    d.on_socket_refused(10.0, 400);
    assert_eq!(d.conn(), "c".repeat(20));
    assert!(retry_at(&d) - 10.0 >= RECONNECT_BACKOFF_MS[1]);
}

#[test]
fn the_mint_probe_url_is_the_connect_path_over_http() {
    let mut c = core_minted();
    assert_eq!(c.mint_probe_url(), "https://edge.example/v1/connect");
    c.cfg.edge = "ws://127.0.0.1:8787/".into();
    assert_eq!(c.mint_probe_url(), "http://127.0.0.1:8787/v1/connect");
}

/// The `{"pc": "none"}` signals in `acts`, by recipient.
fn no_webrtc_to(acts: &[Action]) -> Vec<u64> {
    texts(acts)
        .iter()
        .filter(|t| t["t"] == "signal" && t["data"]["pc"] == "none")
        .filter_map(|t| t["to"].as_u64())
        .collect()
}
fn creates_pc(acts: &[Action]) -> bool {
    acts.iter().any(|a| matches!(a, Action::CreatePc { .. }))
}
fn joined(c: &mut Core, you: u16, mids: &[u16]) {
    let id = c.join("ABCDE", "game", "", Value::Null);
    c.drain();
    c.on_text(
        &json!({"t": "ok", "id": id, "room": room(you, mids)}).to_string(),
        0.0,
    );
}

#[test]
fn an_engine_without_webrtc_tells_its_peers_and_plays_on_the_relay() {
    // A page with no RTCPeerConnection (web.rs sets no_webrtc): never a pc,
    // and each peer hears it has none.
    let mut c = core(true);
    online(&mut c, "turn");
    joined(&mut c, 2, &[1, 2, 3]);
    let acts = c.drain();
    assert!(!creates_pc(&acts));
    let mut told = no_webrtc_to(&acts);
    told.sort();
    assert_eq!(told, vec![1, 3]);
    assert!(events(&acts).contains(&Event::PeerConnected {
        mid: 1,
        path: PathId::Ws
    }));
    // Offers from a peer that didn't hear it (an older engine) go unanswered.
    c.on_text(&json!({"t": "signal", "from": 1, "data": {"pc": "turn", "gen": 1, "type": "offer", "sdp": "x"}}).to_string(), 1.0);
    assert!(!creates_pc(&c.drain()));
    for t in [100.0, 20_000.0, 400_000.0] {
        c.tick(t);
        assert!(!creates_pc(&c.drain()), "no retry at {t}");
    }
}

#[test]
fn a_throwing_constructor_turns_webrtc_off_at_once() {
    // The lower member offers on both paths; the driver's constructor throws.
    let mut c = core(false);
    online(&mut c, "turn");
    joined(&mut c, 1, &[1, 2, 3]);
    c.tick(1.0);
    let acts = c.drain();
    assert!(creates_pc(&acts));
    assert!(!c.webrtc_off());
    c.webrtc_unavailable(1.0);
    assert!(c.webrtc_off());
    let acts = c.drain();
    let mut told = no_webrtc_to(&acts);
    told.sort();
    assert_eq!(told, vec![2, 3], "every peer hears it once");
    let closed: Vec<(u16, PathId)> = acts
        .iter()
        .filter_map(|a| match a {
            Action::ClosePc { mid, path } => Some((*mid, *path)),
            _ => None,
        })
        .collect();
    for mid in [2, 3] {
        for path in [PathId::Turn, PathId::Direct] {
            assert!(closed.contains(&(mid, path)), "{mid} {path:?} closed");
        }
    }
    // No retries, no ICE timeout: play is already on the relay.
    for t in [2.0, 1_500.0, 13_000.0, 40_000.0, 400_000.0] {
        c.tick(t);
        assert!(!creates_pc(&c.drain()), "no pc at {t}");
    }
    c.send(2, true, b"in", 2.0);
    assert!(c.drain().iter().any(
        |a| matches!(a, Action::SendBinary(f) if (f[0] == RELAY_FRAME || f[0] == RELAY_BUNDLE) && f.ends_with(b"in"))
    ));
    // Idempotent: a second report says nothing again.
    c.webrtc_unavailable(3.0);
    assert!(no_webrtc_to(&c.drain()).is_empty());
    // A member who joins later hears it as its link starts.
    c.on_text(&json!({"t": "member_joined", "member": {"mid": 4, "kind": "game", "name": "", "meta": null, "status": "active"}}).to_string(), 5.0);
    let acts = c.drain();
    assert_eq!(no_webrtc_to(&acts), vec![4]);
    assert!(!creates_pc(&acts));
}

#[test]
fn a_peer_without_webrtc_gets_no_offers() {
    // The offerer (mid 1) with WebRTC; mid 2 says it has none.
    let mut c = core(false);
    online(&mut c, "turn");
    joined(&mut c, 1, &[1, 2, 3]);
    c.tick(1.0);
    assert!(creates_pc(&c.drain()));
    c.on_text(
        &json!({"t": "signal", "from": 2, "data": {"pc": "none"}}).to_string(),
        2.0,
    );
    let acts = c.drain();
    assert!(acts.iter().any(|a| matches!(
        a,
        Action::ClosePc {
            mid: 2,
            path: PathId::Turn
        }
    )));
    // Its paths are gone for good: the timeout and the backoff never rebuild them.
    for t in [2_500.0, 14_000.0, 40_000.0, 400_000.0] {
        c.tick(t);
        let acts = c.drain();
        assert!(
            !acts.iter().any(|a| matches!(a, Action::CreatePc { mid: 2, .. })),
            "no pc to 2 at {t}"
        );
    }
    // A late answer or restart from it is ignored; mid 3 keeps its WebRTC paths.
    c.on_text(&json!({"t": "signal", "from": 2, "data": {"pc": "turn", "gen": 1, "type": "restart"}}).to_string(), 500_000.0);
    assert!(!creates_pc(&c.drain()));
    assert!(c.peers[&3].pcs.contains_key(&PathId::Turn));
    assert!(c.peers[&2].pcs.is_empty());
    // A message to it rides the relay.
    c.send(2, false, b"x", 500_001.0);
    assert!(c
        .drain()
        .iter()
        .any(|a| matches!(a, Action::SendBinary(f) if f[0] == RELAY_FRAME || f[0] == RELAY_BUNDLE)));
    // It leaves: a new member with its mid starts fresh.
    c.on_text(&json!({"t": "member_left", "mid": 2, "reason": "left"}).to_string(), 600_000.0);
    c.on_text(&json!({"t": "member_joined", "member": {"mid": 2, "kind": "game", "name": "", "meta": null, "status": "active"}}).to_string(), 600_001.0);
    c.tick(600_002.0);
    assert!(c.drain().iter().any(|a| matches!(a, Action::CreatePc { mid: 2, .. })));
}

#[test]
fn a_no_webrtc_note_before_member_joined_is_kept() {
    let mut c = core(false);
    online(&mut c, "turn");
    joined(&mut c, 1, &[1]);
    c.drain();
    c.on_text(
        &json!({"t": "signal", "from": 5, "data": {"pc": "none"}}).to_string(),
        1.0,
    );
    c.on_text(&json!({"t": "member_joined", "member": {"mid": 5, "kind": "game", "name": "", "meta": null, "status": "active"}}).to_string(), 2.0);
    c.tick(3.0);
    assert!(!c.drain().iter().any(|a| matches!(a, Action::CreatePc { mid: 5, .. })));
}

#[test]
fn signals_carry_lan_host_candidates_and_no_other_private_address() {
    let mut c = core(false);
    online(&mut c, "turn");
    joined(&mut c, 1, &[1, 2]);
    c.tick(1.0);
    c.drain();
    let host = |ip: &str| json!({"type": "cand", "cand": {"candidate": format!("candidate:1 1 udp 2122260223 {ip} 50000 typ host"), "sdpMid": "0", "sdpMLineIndex": 0}});
    // The edge passes it on only to a player on the same network.
    c.on_pc_signal(2, PathId::Direct, 1, host("192.168.1.20"));
    assert_eq!(texts(&c.drain())[0]["data"]["cand"], host("192.168.1.20")["cand"]);
    c.on_pc_signal(2, PathId::Direct, 1, host("100.64.0.1"));
    assert!(texts(&c.drain()).is_empty(), "no other private address is sent");
    let srflx = json!({"type": "cand", "cand": {"candidate": "candidate:2 1 udp 1686052607 203.0.113.7 61000 typ srflx raddr 10.0.0.5 rport 50000", "sdpMid": "0"}});
    c.on_pc_signal(2, PathId::Direct, 1, srflx);
    let sent = texts(&c.drain());
    assert_eq!(sent[0]["data"]["cand"]["candidate"], "candidate:2 1 udp 1686052607 203.0.113.7 61000 typ srflx raddr 0.0.0.0 rport 0");
    assert_eq!(sent[0]["data"]["pc"], "direct");
    c.on_pc_signal(2, PathId::Direct, 1, json!({"type": "offer", "sdp": "v=0\r\nc=IN IP4 10.0.0.5\r\na=candidate:1 1 udp 1 10.0.0.5 9 typ host\r\n"}));
    assert_eq!(texts(&c.drain())[0]["data"]["sdp"], "v=0\r\nc=IN IP4 0.0.0.0\r\na=candidate:1 1 udp 1 10.0.0.5 9 typ host\r\n");
    // Arriving from an older engine: the same rules before the driver sees it.
    let gen = c.peers[&2].pcs[&PathId::Direct].gen;
    c.on_text(&json!({"t": "signal", "from": 2, "data": {"pc": "direct", "gen": gen, "type": "cand", "cand": {"candidate": "candidate:1 1 udp 1 169.254.0.5 9 typ host"}}}).to_string(), 2.0);
    assert!(!c.drain().iter().any(|a| matches!(a, Action::PcSignal { .. })));
    c.on_text(&json!({"t": "signal", "from": 2, "data": {"pc": "direct", "gen": gen, "type": "cand", "cand": {"candidate": "candidate:1 1 udp 1 fd00::5 9 typ host"}}}).to_string(), 2.5);
    assert!(c.drain().iter().any(|a| matches!(a, Action::PcSignal { .. })));
    c.on_text(&json!({"t": "signal", "from": 2, "data": {"pc": "direct", "gen": gen, "type": "cand", "cand": {"candidate": "candidate:1 1 udp 1 4b4f2a4e-1c1d-4a4b-9f5e-1234567890ab.local 9 typ host"}}}).to_string(), 3.0);
    assert!(c.drain().iter().any(|a| matches!(a, Action::PcSignal { .. })));
}

// ── Host handover (PROTOCOL.md "Host handover") ──

/// A handover room as `you` sees it: `host` at `epoch`.
fn ho_room(you: u16, mids: &[u16], host: u16, epoch: u32) -> Value {
    let mut r = room(you, mids);
    r["host"] = json!(host);
    r["host_epoch"] = json!(epoch);
    r["handover"] = json!({"kinds": ["game"]});
    r["topology"] = json!("star");
    r
}
fn host_changed(you: u16, mids: &[u16], from: u16, to: u16, epoch: u32, reclaim: Option<&str>) -> String {
    let mut m = json!({"t": "host_changed", "code": "ABCDE", "from": from, "to": to, "reason": "left", "epoch": epoch, "room": ho_room(you, mids, to, epoch)});
    if let Some(r) = reclaim {
        m["reclaim"] = json!(r);
    }
    m.to_string()
}
/// Member `you` of a handover room {1, 2, 3} hosted by 1, in a game that can host.
fn ho_member(you: u16) -> Core {
    let mut c = core(true);
    c.cfg.can_host = true;
    online(&mut c, "ws");
    c.leave_ack = true;
    let id = if you == 1 { c.create("g", None, "game", "", Value::Null) } else { c.join("ABCDE", "game", "", Value::Null) };
    let mut r = ho_room(you, &[1, 2, 3], 1, 1);
    if you == 1 {
        r["reclaim"] = json!("maker");
    }
    c.on_text(&json!({"t": "ok", "id": id, "room": r}).to_string(), 0.0);
    c.drain();
    c
}
fn resume(c: &mut Core, now: f64, room: Value) -> Vec<Event> {
    c.on_socket_closed(now);
    c.tick(now);
    c.on_socket_open(now);
    c.drain();
    c.on_text(&json!({"t": "welcome", "resumed": true, "relay": "ws", "ice_servers": [], "leave_ack": true, "room": room}).to_string(), now);
    events(&c.drain())
}
const LEFT_1: &str = r#"{"t":"member_left","mid":1,"reason":"left"}"#;

#[test]
fn hello_says_the_game_can_host_only_when_asked() {
    let caps = |on: bool| {
        let mut c = core(true);
        c.cfg.can_host = on;
        c.tick(0.0);
        c.on_socket_open(0.0);
        texts(&c.drain())[0]["caps"].clone()
    };
    assert_eq!(caps(false), json!(["reset", "net_stats", "relay_multi", "leave_ack"]), "nothing new for a game that didn't ask");
    assert_eq!(caps(true), json!(["reset", "net_stats", "relay_multi", "leave_ack", "host_change"]));
    let cfg: Config = serde_json::from_str(r#"{"edge":"https://e","key":"pk"}"#).unwrap();
    assert!(!cfg.can_host);
}

#[test]
fn a_create_with_handover_says_its_topology_and_one_without_is_as_before() {
    let sent = |settings: Value| {
        let mut c = core(true);
        online(&mut c, "ws");
        c.create_with("g", "game", "H", Value::Null, settings);
        texts(&c.drain())[0].clone()
    };
    let h = json!({"kinds": ["game"]});
    let v = sent(json!({"handover": h}));
    assert_eq!((&v["handover"], &v["topology"]), (&h, &json!("star")));
    assert_eq!(sent(json!({"handover": h, "topology": "mesh"}))["topology"], "mesh");
    let plain = sent(json!({"max_members": 4}));
    assert!(plain.get("topology").is_none() && plain.get("handover").is_none());
}

#[test]
fn a_member_hears_the_new_host_and_links_to_it() {
    let mut c = ho_member(3);
    assert!(c.linked(1) && !c.linked(2));
    c.on_text(LEFT_1, 1.0);
    c.on_text(&host_changed(3, &[2, 3], 1, 2, 2, None), 1.0);
    let ev = events(&c.drain());
    assert!(matches!(&ev[0], Event::MemberLeft { mid: 1, .. }), "{ev:?}");
    let Event::HostChanged { from: 1, to: 2, reason, room } = &ev[1] else { panic!("{ev:?}") };
    assert_eq!((reason.as_str(), room.host, room.host_epoch, &room.reclaim), ("left", 2, Some(2), &None));
    // The link to the new host comes after the news, and works on the relay at once.
    assert!(matches!(&ev[2..], [Event::PeerConnected { mid: 2, .. }]) || ev.len() == 2, "{ev:?}");
    assert!(c.linked(2) && !c.linked(1));
    c.send(2, true, b"hi", 2.0);
    assert!(!binaries(c.drain()).is_empty());
    // Told again (the edge wasn't sure we heard): nothing.
    c.on_text(LEFT_1, 3.0);
    c.on_text(&host_changed(3, &[2, 3], 1, 2, 2, None), 3.0);
    assert!(events(&c.drain()).iter().all(|e| !matches!(e, Event::HostChanged { .. } | Event::RoomUpdated { .. })));
}

#[test]
fn the_new_host_gets_its_own_token_links_to_all_and_can_update() {
    let mut c = ho_member(2);
    c.on_text(LEFT_1, 1.0);
    c.on_text(&host_changed(2, &[2, 3], 1, 2, 2, Some("mine")), 1.0);
    let acts = c.drain();
    let ev = events(&acts);
    assert!(ev.iter().any(|e| matches!(e, Event::HostChanged { to: 2, room, .. } if room.reclaim.as_deref() == Some("mine") && room.you == 2)), "{ev:?}");
    assert!(c.linked(3), "a star is linked to by its new host");
    // It says the topology from now on.
    assert!(texts(&acts).iter().any(|t| t["t"] == "signal" && t["to"] == 3 && t["data"] == json!({"pc": "net", "topology": "star"})));
    // The token stays through room updates and its own update's reply.
    c.on_text(&json!({"t": "room_updated", "room": ho_room(2, &[2, 3], 2, 2)}).to_string(), 2.0);
    let id = c.update(json!({"meta": {"listing": {"name": "x"}}}));
    c.on_text(&json!({"t": "ok", "id": id, "room": ho_room(2, &[2, 3], 2, 2)}).to_string(), 3.0);
    assert_eq!(c.room().unwrap().reclaim.as_deref(), Some("mine"));
}

#[test]
fn a_dead_token_is_not_kept() {
    // Only the edge's word makes someone else host: whoever had a token loses it.
    let mut c = ho_member(1);
    assert_eq!(c.room().unwrap().reclaim.as_deref(), Some("maker"));
    c.on_text(&json!({"t": "room_updated", "room": ho_room(1, &[1, 2, 3], 2, 2)}).to_string(), 1.0);
    assert_eq!(c.room().unwrap().reclaim, None);
}

#[test]
fn a_change_slept_through_is_told_at_the_resume_and_older_news_is_dropped() {
    let mut c = ho_member(3);
    let ev = resume(&mut c, 10_000.0, ho_room(3, &[2, 3], 2, 2));
    let at = |f: &dyn Fn(&Event) -> bool| ev.iter().position(f);
    let changed = at(&|e| matches!(e, Event::HostChanged { from: 1, to: 2, reason, .. } if reason == "missed")).expect("told");
    assert!(changed < at(&|e| matches!(e, Event::Online { .. })).unwrap(), "{ev:?}");
    assert!(c.linked(2) && !c.linked(1));
    // What the edge kept for us meanwhile, in its order.
    c.on_text(&json!({"t": "room_updated", "room": ho_room(3, &[1, 2, 3], 1, 1)}).to_string(), 10_001.0);
    assert_eq!(c.room().unwrap().host, 2, "the old host isn't back");
    c.on_text(LEFT_1, 10_001.0);
    c.on_text(&host_changed(3, &[2, 3], 1, 2, 2, None), 10_001.0);
    let ev = events(&c.drain());
    assert!(ev.iter().all(|e| !matches!(e, Event::HostChanged { .. } | Event::RoomUpdated { .. })), "{ev:?}");
}

#[test]
fn a_new_host_that_slept_through_it_gets_its_token_after() {
    let mut c = ho_member(2);
    let ev = resume(&mut c, 10_000.0, ho_room(2, &[2, 3], 2, 2));
    assert!(ev.iter().any(|e| matches!(e, Event::HostChanged { to: 2, room, .. } if room.reclaim.is_none())), "{ev:?}");
    assert!(c.linked(3));
    c.on_text(LEFT_1, 10_001.0);
    c.on_text(&host_changed(2, &[2, 3], 1, 2, 2, Some("mine")), 10_001.0);
    let ev = events(&c.drain());
    assert!(ev.iter().any(|e| matches!(e, Event::RoomUpdated { room } if room.reclaim.as_deref() == Some("mine"))), "{ev:?}");
    assert!(ev.iter().all(|e| !matches!(e, Event::HostChanged { .. })));
}

#[test]
fn two_changes_in_one_go_and_a_late_first_one() {
    let mut c = ho_member(3);
    c.on_text(LEFT_1, 1.0);
    c.on_text(r#"{"t":"member_left","mid":2,"reason":"left"}"#, 1.0);
    c.on_text(&host_changed(3, &[3], 2, 3, 3, Some("mine")), 1.0);
    c.on_text(&host_changed(3, &[2, 3], 1, 2, 2, None), 2.0);
    let ev = events(&c.drain());
    assert_eq!(ev.iter().filter(|e| matches!(e, Event::HostChanged { .. })).count(), 1);
    assert!(matches!(c.room(), Some(r) if r.host == 3 && r.reclaim.as_deref() == Some("mine")));
}

#[test]
fn news_of_a_room_or_seat_we_left_is_nothing() {
    let mut c = ho_member(3);
    c.leave();
    c.drain();
    c.on_text(&host_changed(3, &[2, 3], 1, 2, 2, None), 1.0);
    assert!(events(&c.drain()).is_empty() && c.room().is_none());
    // Joined again: the news of the old seat doesn't touch the new one.
    let id = c.join("ABCDE", "game", "", Value::Null);
    c.on_text(&json!({"t": "ok", "id": id, "room": ho_room(4, &[2, 4], 2, 2)}).to_string(), 2.0);
    c.drain();
    c.on_text(&host_changed(3, &[2, 3], 1, 2, 3, None), 3.0);
    assert!(events(&c.drain()).is_empty());
    assert_eq!(c.me(), Some(4));
}

#[test]
fn a_game_that_cant_host_hears_a_room_update_only() {
    let mut c = core(true);
    online(&mut c, "ws");
    let id = c.join("ABCDE", "game", "", Value::Null);
    c.on_text(&json!({"t": "ok", "id": id, "room": ho_room(3, &[1, 2, 3], 1, 1)}).to_string(), 0.0);
    c.drain();
    c.on_text(LEFT_1, 1.0);
    c.on_text(&json!({"t": "room_updated", "room": ho_room(3, &[2, 3], 2, 2)}).to_string(), 1.0);
    let ev = events(&c.drain());
    assert!(ev.iter().any(|e| matches!(e, Event::RoomUpdated { room } if room.host == 2)));
    assert!(c.linked(2));
    // Nor at a resume.
    let ev = resume(&mut c, 10_000.0, ho_room(3, &[3, 4], 4, 3));
    assert!(ev.iter().all(|e| !matches!(e, Event::HostChanged { .. })), "{ev:?}");
    assert_eq!(c.room().unwrap().host, 4);
}

#[test]
fn close_room_ends_a_handover_room_on_every_way_a_leave_goes() {
    let mut c = ho_member(1);
    c.tick(1_000.0);
    let id = c.close_room();
    let sent = texts(&c.drain());
    assert!(sent.contains(&json!({"t": "leave", "code": "ABCDE", "mid": 1, "id": id, "close": true})), "{sent:?}");
    // No ack: the POST says it too.
    c.tick(1_000.0 + LEAVE_ACK_MS);
    assert_eq!(posts(&c.drain())[0].1["close"], true);
    // So does the leave at a resume that finds the room still held.
    c.on_leave_posted(false);
    c.request(Req::Other, json!({"t": "ping"}));
    c.parked = false;
    c.on_socket_closed(9_000.0);
    c.tick(9_500.0);
    c.on_socket_open(9_500.0);
    c.drain();
    c.on_text(&json!({"t": "welcome", "resumed": true, "relay": "ws", "ice_servers": [], "leave_ack": true, "room": ho_room(1, &[1, 2, 3], 1, 1)}).to_string(), 9_500.0);
    let again = texts(&c.drain());
    assert!(again.iter().any(|t| t["t"] == "leave" && t["close"] == true), "{again:?}");

    // A leave never says it, nor close_room from who isn't host or in an ordinary room.
    let frame = |c: &mut Core, close: bool| {
        if close { c.close_room() } else { c.leave() };
        texts(&c.drain()).into_iter().find(|t| t["t"] == "leave").unwrap()
    };
    assert!(frame(&mut ho_member(1), false).get("close").is_none());
    assert!(frame(&mut ho_member(2), true).get("close").is_none());
    assert!(frame(&mut leave_host(true), true).get("close").is_none());
}

/// The whole party: the host leaves, news arrives in this order of members.
fn party_hands_over(t: Topology, order: &[u16]) -> Party {
    let mut p = party(Some(t), None);
    p.cores.remove(&1);
    p.host = 2;
    p.pcs.retain(|(a, b, _)| *a != 1 && *b != 1);
    let now = p.now;
    let mids = p.mids();
    for mid in order {
        let mut r = ho_room(*mid, &mids, 2, 2);
        r["topology"] = json!(t.as_str());
        let c = p.cores.get_mut(mid).unwrap();
        c.on_text(LEFT_1, now);
        c.on_text(&json!({"t": "host_changed", "code": "ABCDE", "from": 1, "to": 2, "reason": "left", "epoch": 2, "room": r}).to_string(), now);
        // The links they build meanwhile reach members that don't know yet.
        p.pump();
    }
    p.run_to(now + 1_000.0);
    p
}

#[test]
fn a_star_party_links_to_its_new_host_whoever_hears_first() {
    for order in [[3, 4, 5, 6, 7, 8, 2], [2, 3, 4, 5, 6, 7, 8], [5, 2, 8, 3, 7, 4, 6]] {
        let p = party_hands_over(Topology::Star, &order);
        assert_star(&p);
        assert!(p.cores.values().all(|c| c.room().unwrap().host == 2));
    }
}

#[test]
fn a_mesh_party_keeps_its_links() {
    let before = party(Some(Topology::Mesh), None);
    let kept: BTreeSet<(u16, u16)> = before.pc_pairs().into_iter().filter(|(a, _)| *a != 1).collect();
    let mut p = party(Some(Topology::Mesh), None);
    p.cores.remove(&1);
    p.pcs.retain(|(a, b, _)| *a != 1 && *b != 1);
    let mids = p.mids();
    let now = p.now;
    for mid in &mids {
        let c = p.cores.get_mut(mid).unwrap();
        c.drain();
        let mut r = ho_room(*mid, &mids, 2, 2);
        r["topology"] = json!("mesh");
        c.on_text(LEFT_1, now);
        c.on_text(&json!({"t": "host_changed", "code": "ABCDE", "from": 1, "to": 2, "reason": "left", "epoch": 2, "room": r}).to_string(), now);
        let acts = c.drain();
        assert!(acts.iter().all(|a| !matches!(a, Action::CreatePc { .. }) && !matches!(a, Action::ClosePc { mid, .. } if *mid != 1)), "only links to the old host close");
    }
    assert_eq!(p.pc_pairs(), kept);
}
