//! A game started from the Partii launcher signs its guest in, and the next start is offline.
//! (On its own: the ticket is in the environment of the whole process.)

use std::io::{BufRead, BufReader, Read, Write};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use partii_account::{Account, AccountConfig};
use serde_json::{json, Value};

/// Partii: whose this device is, and what everyone saved.
#[derive(Default)]
struct World {
    device: String,
    saves: Vec<(String, i64, Value)>,
}

fn answer(w: &mut World, line: &str, token: &str, body: &Value) -> (u16, Value) {
    let signed_in = |id: &str| {
        let how = if id == "p_guest" { "device" } else { "email" };
        json!({ "ok": true, "player": { "id": id, "providers": [how] }, "player_token": format!("pt_{id}") })
    };
    let me = token.trim_start_matches("pt_").to_string();
    if line.contains("/v1/players/guest") {
        return (200, signed_in(&w.device));
    }
    if line.contains("/v1/players/login") {
        assert_eq!(
            (&body["provider"], &body["ticket"]),
            (&json!("launch"), &json!("lt_x"))
        );
        w.device = "p_ada".into();
        let mut v = signed_in("p_ada");
        (v["merged"], v["merged_from"]) = (json!(true), json!(me));
        return (200, v);
    }
    let there = w.saves.iter().rposition(|(who, ..)| *who == me);
    let rev = there.map_or(0, |i| w.saves[i].1);
    if line.starts_with("PUT /v1/saves/") {
        assert_eq!(body["base_rev"], rev);
        w.saves.push((me, rev + 1, body["data"].clone()));
        return (200, json!({ "ok": true, "save": { "rev": rev + 1 } }));
    }
    if line.starts_with("GET /v1/saves/") {
        return match there {
            Some(i) => (
                200,
                json!({ "ok": true, "save": { "rev": rev, "data": w.saves[i].2 } }),
            ),
            None => (
                404,
                json!({ "ok": false, "error": { "code": "not_found", "message": "" } }),
            ),
        };
    }
    (
        200,
        json!({ "ok": true, "entitlements": [], "achievements": [], "items": [] }),
    )
}

fn partii(w: Arc<Mutex<World>>) -> String {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let edge = format!("http://{}", l.local_addr().unwrap());
    std::thread::spawn(move || {
        for mut s in l.incoming().flatten() {
            let mut r = BufReader::new(s.try_clone().unwrap());
            let (mut line, mut len, mut token) = (String::new(), 0, String::new());
            let _ = r.read_line(&mut line);
            loop {
                let mut h = String::new();
                if r.read_line(&mut h).unwrap_or(0) == 0 || h == "\r\n" {
                    break;
                }
                let (name, value) = h.split_once(':').unwrap_or((&h, ""));
                match name.to_ascii_lowercase().as_str() {
                    "content-length" => len = value.trim().parse().unwrap_or(0),
                    "authorization" => token = value.trim().trim_start_matches("Bearer ").into(),
                    _ => {}
                }
            }
            let mut body = vec![0; len];
            let _ = r.read_exact(&mut body);
            let body = serde_json::from_slice(&body).unwrap_or(Value::Null);
            let (status, reply) = answer(&mut w.lock().unwrap(), &line, &token, &body);
            let b = reply.to_string();
            let _ = write!(
                s,
                "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{b}",
                b.len()
            );
        }
    });
    edge
}

fn start(dir: &Path, edge: &str) -> Account {
    Account::start(AccountConfig {
        edge: edge.into(),
        key: Some("pk_x".into()),
        game: "g".into(),
        data_dir: dir.into(),
        slots: vec!["progress".into()],
        analytics: false,
        ..AccountConfig::default()
    })
}

fn until(what: &str, mut f: impl FnMut() -> bool) {
    let end = Instant::now() + Duration::from_secs(10);
    while !f() {
        assert!(Instant::now() < end, "timed out: {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn an_offline_start_after_the_launchers_sign_in_plays_as_the_account() {
    for next in ["p_ada", "p_bob"] {
        let w = Arc::new(Mutex::new(World::default()));
        w.lock().unwrap().device = "p_guest".into();
        let edge = partii(w.clone());
        let dir = std::env::temp_dir().join(format!("partii-launch-{next}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("PARTII_LAUNCH_TICKET", "lt_x");
        let a = start(&dir, &edge);
        until("ready", || a.ready());
        assert_eq!(a.player_id().as_deref(), Some("p_ada"));
        a.write_save("progress", r#"{"level":1}"#);
        until("saved", || a.pending_writes() == 0);
        drop(a);
        std::env::remove_var("PARTII_LAUNCH_TICKET");
        let a = start(&dir, "http://127.0.0.1:9");
        assert_eq!(a.read_save("progress").as_deref(), Some(r#"{"level":1}"#));
        a.write_save("progress", r#"{"level":2}"#);
        std::thread::sleep(Duration::from_millis(300));
        drop(a);
        w.lock().unwrap().device = next.into();
        let a = start(&dir, &edge);
        until("ready", || a.ready());
        drop(a);
        // The account's, or it waits for the account: never somebody else's.
        let saves = &w.lock().unwrap().saves;
        let levels = Vec::from_iter(saves.iter().map(|(who, _, v)| (who.as_str(), &v["level"])));
        let (one, two) = (json!(1), json!(2));
        let mut want = vec![("p_ada", &one)];
        if next == "p_ada" {
            want.push(("p_ada", &two));
        }
        assert_eq!(levels, want);
        let _ = std::fs::remove_dir_all(dir);
    }
}
