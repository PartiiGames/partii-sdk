# bevy_partii

[Bevy](https://bevy.org) plugin for [partii](https://partii.games): rooms and join codes, peer-to-peer messages, partii-host match seats, player sign-in, ownership and achievements, as Bevy resources and messages.

```rust
App::new()
    .add_plugins(PartiiPlugin::new("https://api.partii.games", "pk_...", "mygame").net_version("1"))
    .add_systems(Update, |mut ev: MessageReader<RoomEvent>| for e in ev.read() { println!("{e:?}") })
    .run();
```

Cloud saves: name the slots, and how two devices' saves become one. [`examples/saves.rs`](examples/saves.rs) reads and writes them.

```rust
PartiiPlugin::new("https://api.partii.games", "pk_...", "mygame")
    .account(save_folder, "Player")
    .saves(Saves::slots(["progress"]).merge(merge_progress).last_write_wins(["settings"]))
```

| bevy_partii | Bevy |
|---|---|
| 0.1 to 0.4 | 0.20 |

License: MIT OR Apache-2.0.
