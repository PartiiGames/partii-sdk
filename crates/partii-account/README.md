# partii-account

The player's partii account inside a game: guest sign-in per device, entitlements cached for offline play, cloud saves with conflict merging, checkout and the purchase push, achievements, launcher tickets and analytics.

License: MIT OR Apache-2.0.

Saves are JSON slots: `read_save` once the account is ready (and again when `take_save_changed` names the slot), `write_save` when something changes, and a `merge` for two devices that played at once.

Signing in: `login` (Steam, an email code, …) or `steam_browser_login`, then ask each frame how it went. Sometimes the player who was here stays a player of its own; then `take_kept` has a sentence to show.

```rust
match acct.take_login() {
    Some(Ok(())) => match acct.take_kept() {
        Some(kept) => show(&kept.message),
        None => show("You're signed in."),
    },
    Some(Err(why)) => show(&why),
    None => {} // not answered yet
}
```

What's kept on the device: in the game's save folder (`data_dir`), the last copy of each save Partii had, the saves and achievements Partii doesn't have yet, what the player owns, and an id for the device's guest; readable JSON, not encrypted. A player's saves stay for as long as they play there and go about 90 days after they last did, or at once with `forget_player`; deleting the game's folder removes everything.
