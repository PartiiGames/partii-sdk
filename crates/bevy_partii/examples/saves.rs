//! Cloud saves in a Bevy game: a level the player keeps on every device, and settings.
//!
//! `PARTII_KEY=pk_... PARTII_GAME=mygame cargo run -p bevy_partii --example saves`

use bevy_app::{App, Startup, Update};
use bevy_ecs::prelude::*;
use bevy_partii::{PartiiAccount, PartiiPlugin, Saves};
use serde_json::{json, Value};
use std::time::{Duration, Instant};

#[derive(Resource, Default)]
struct Progress {
    level: i64,
    read: bool,
}

fn level(save: &str) -> i64 {
    let save: Value = serde_json::from_str(save).unwrap_or_default();
    save["level"].as_i64().unwrap_or(0)
}

/// Two devices played: the higher level is the player's.
fn merge(_slot: &str, mine: &str, theirs: &str) -> Option<String> {
    let best = if level(mine) >= level(theirs) {
        mine
    } else {
        theirs
    };
    Some(best.to_string())
}

fn main() {
    let var = |name: &str, or: &str| std::env::var(name).unwrap_or(or.into());
    let plugin = PartiiPlugin::new(
        &var("PARTII_API", "https://api.partii.games"),
        &var("PARTII_KEY", ""),
        &var("PARTII_GAME", "mygame"),
    );
    let mut app = App::new();
    app.add_plugins(
        plugin
            .account(std::env::temp_dir().join("bevy-partii-saves"), "Player")
            .saves(
                Saves::slots(["progress"])
                    .merge(merge)
                    // Only written, and only the newest counts.
                    .last_write_wins(["settings"]),
            ),
    )
    .init_resource::<Progress>()
    .add_systems(Startup, settings)
    .add_systems(Update, (load, play).chain());
    // A real game runs with Bevy's own runner.
    let end = Instant::now() + Duration::from_secs(10);
    while Instant::now() < end {
        app.update();
        std::thread::sleep(Duration::from_millis(16));
        // Before quitting, the last save gets a moment, never without a limit.
        let done = app.world().resource::<Progress>().read;
        if done && app.world().resource::<PartiiAccount>().pending_writes() == 0 {
            break;
        }
    }
    let error = app.world().resource::<PartiiAccount>().error();
    println!("{}", error.unwrap_or("Saved".into()));
}

fn settings(account: Res<PartiiAccount>) {
    account.write_save("settings", &json!({ "volume": 7 }).to_string());
}

/// Once the account is ready (or offline, from the last copy here), and again when it says so.
fn load(account: Res<PartiiAccount>, mut progress: ResMut<Progress>) {
    let first = !progress.read && (account.ready() || account.error().is_some());
    let changed = std::iter::from_fn(|| account.take_save_changed()).any(|slot| slot == "progress");
    if first || changed {
        progress.read = true;
        let save = account.read_save("progress");
        progress.level = save.map_or(0, |save| level(&save)).max(progress.level);
        println!("level {}", progress.level);
    }
}

/// The player finished a level, once.
fn play(account: Res<PartiiAccount>, mut progress: ResMut<Progress>, mut played: Local<bool>) {
    if progress.read && !*played {
        *played = true;
        progress.level += 1;
        account.write_save("progress", &json!({ "level": progress.level }).to_string());
        println!("finished level {}", progress.level);
    }
}
