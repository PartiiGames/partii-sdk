//! The player is signed out from another device while the game runs: the game hears it as a message.

use std::io::{BufRead, BufReader, Read, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use bevy_app::{App, Update};
use bevy_ecs::prelude::*;
use bevy_partii::account::PlayerChange;
use bevy_partii::{PartiiAccount, PartiiPlugin, PlayerChanged, Saves};
use serde_json::json;

/// Partii with one player, whose session is over once `out` is set.
fn partii(out: Arc<AtomicBool>) -> String {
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
            let _ = r.read_exact(&mut vec![0; len]);
            let over = out.load(Ordering::SeqCst);
            let (status, reply) = if line.contains("/v1/players/guest") {
                let id = if over { "p_new" } else { "p_ada" };
                let player = json!({ "id": id, "providers": ["email", "device"] });
                (
                    200,
                    json!({ "ok": true, "created": over, "player": player, "player_token": format!("pt_{id}") }),
                )
            } else if over {
                let error = json!({ "code": "unauthorized", "message": "this sign-in was ended", "reason": "session_expired" });
                (401, json!({ "ok": false, "error": error }))
            } else {
                (200, json!({ "ok": true, "save": { "rev": 1 } }))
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

#[derive(Resource, Default)]
struct Heard(Vec<PlayerChange>);

fn hear(mut heard: ResMut<Heard>, mut messages: MessageReader<PlayerChanged>) {
    heard.0.extend(messages.read().map(|m| m.0));
}

#[test]
fn a_sign_out_in_the_middle_of_a_game_is_a_message() {
    let out = Arc::new(AtomicBool::new(false));
    let dir = std::env::temp_dir().join(format!("bevy-partii-signed-out-{}", std::process::id()));
    let mut app = App::new();
    app.init_resource::<Heard>()
        .add_systems(Update, hear)
        .add_plugins(
            PartiiPlugin::new(&partii(out.clone()), "pk_x", "g")
                .account(&dir, "Ada")
                .saves(Saves::slots(["progress"])),
        );
    let mut run = |what: &str, done: &dyn Fn(&PartiiAccount) -> bool| {
        let end = Instant::now() + Duration::from_secs(20);
        while !done(app.world().resource::<PartiiAccount>()) {
            assert!(Instant::now() < end, "timed out: {what}");
            app.update();
            std::thread::sleep(Duration::from_millis(10));
        }
        app.update();
        app.update();
        app.world().resource::<Heard>().0.clone()
    };
    assert_eq!(run("ready", &|a| a.ready()), []);
    out.store(true, Ordering::SeqCst);
    let heard = run("signed out", &|a| {
        a.write_save("progress", "{}");
        a.signed_out()
    });
    assert_eq!(heard, [PlayerChange::SignInEnded]);
    assert!(run("waits", &|a| a.save_waits("progress")).len() == 1);
    let _ = std::fs::remove_dir_all(dir);
}
