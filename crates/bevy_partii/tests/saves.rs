//! What `PartiiPlugin::saves` sets reaches the account, against a small stand-in for Partii.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bevy_app::App;
use bevy_partii::{account::merge_objects, PartiiAccount, PartiiPlugin, Saves};
use serde_json::{json, Value};

/// slot -> revision, data
type Cloud = Arc<Mutex<HashMap<String, (i64, Value)>>>;

fn partii(cloud: Cloud) -> String {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let edge = format!("http://{}", l.local_addr().unwrap());
    std::thread::spawn(move || {
        for mut s in l.incoming().flatten() {
            let mut r = BufReader::new(s.try_clone().unwrap());
            let (mut line, mut len) = (String::new(), 0);
            let _ = r.read_line(&mut line);
            loop {
                let mut h = String::new();
                if r.read_line(&mut h).unwrap_or(0) == 0 || h == "\r\n" {
                    break;
                }
                if let Some(v) = h.to_ascii_lowercase().strip_prefix("content-length:") {
                    len = v.trim().parse().unwrap_or(0);
                }
            }
            let mut body = vec![0; len];
            let _ = r.read_exact(&mut body);
            let body: Value = serde_json::from_slice(&body).unwrap_or_default();
            let path = line.split([' ', '?']).nth(1).unwrap_or("");
            let (status, reply) = if path == "/v1/players/guest" {
                let player = json!({ "id": "p_guest", "providers": ["device"] });
                (
                    200,
                    json!({ "ok": true, "player": player, "player_token": "pt_guest" }),
                )
            } else if path.starts_with("/v1/saves/") {
                let slot = path.rsplit('/').next().unwrap().to_string();
                let mut cloud = cloud.lock().unwrap();
                let (rev, data) = cloud.get(&slot).cloned().unwrap_or_default();
                if line.starts_with("GET") {
                    (
                        200,
                        json!({ "ok": true, "save": { "rev": rev, "data": data } }),
                    )
                } else if body["base_rev"] != json!(rev) {
                    let error = json!({ "code": "conflict", "message": "conflict" });
                    let theirs = json!({ "rev": rev, "data": data });
                    (
                        409,
                        json!({ "ok": false, "error": error, "theirs": theirs }),
                    )
                } else {
                    cloud.insert(slot, (rev + 1, body["data"].clone()));
                    (200, json!({ "ok": true, "save": { "rev": rev + 1 } }))
                }
            } else {
                (200, json!({ "ok": true }))
            };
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

fn until(what: &str, mut f: impl FnMut() -> bool) {
    let end = Instant::now() + Duration::from_secs(20);
    while !f() {
        assert!(Instant::now() < end, "timed out: {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn slots_merge_and_last_write_wins_reach_the_account() {
    let there = json!({"level": 5, "hat": "red"});
    let cloud = Cloud::default();
    for slot in ["progress", "settings"] {
        cloud
            .lock()
            .unwrap()
            .insert(slot.into(), (7, there.clone()));
    }
    let dir = std::env::temp_dir().join(format!("bevy-partii-saves-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let mut app = App::new();
    app.add_plugins(
        PartiiPlugin::new(&partii(cloud.clone()), "pk_x", "g")
            .account(&dir, "Player")
            .saves(
                Saves::slots(["progress"])
                    .merge(merge_objects)
                    .last_write_wins(["settings"]),
            ),
    );
    assert!(app.is_plugin_added::<PartiiPlugin>());
    let account = app.world().resource::<PartiiAccount>();
    until("ready", || account.ready());
    // `slots`: it's here with the sign-in, at the first read.
    let read: Value = serde_json::from_str(&account.read_save("progress").unwrap()).unwrap();
    assert_eq!(read, there);
    // `merge`: another device saved meanwhile, and both are in it.
    let theirs = json!({"level": 5, "key": 1});
    cloud.lock().unwrap().insert("progress".into(), (8, theirs));
    account.write_save("progress", r#"{"level":6}"#);
    // `last_write_wins`: never read, and still what counts.
    account.write_save("settings", r#"{"volume":7}"#);
    until("saved", || account.pending_writes() == 0);
    let cloud = cloud.lock().unwrap();
    assert_eq!(cloud["progress"].1, json!({"level": 6, "key": 1}));
    assert_eq!(cloud["settings"].1, json!({"volume": 7}));
    assert_eq!(account.take_save_error(), None);
    let _ = std::fs::remove_dir_all(dir);
}
