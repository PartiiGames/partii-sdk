# partii-account

The player's partii account inside a game: guest sign-in per device, entitlements cached for offline play, cloud saves with conflict merging, checkout and the purchase push, achievements, launcher tickets and analytics.

License: MIT OR Apache-2.0.

Saves are JSON slots: `read_save` once the account is ready (and again when `take_save_changed` names the slot), `write_save` when something changes, and a `merge` for two devices that played at once.

Signing in: `browser_login` (Partii's own page), `login` (Steam, an email code, …) or `steam_browser_login`, then ask each frame how it went. Sometimes the player who was here stays a player of its own; then `take_kept` has a sentence to show.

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

A game that wasn't started from the Partii app best signs in with `browser_login`: the player says yes on Partii's page, and the game never handles an email code or a password. Open the page once, and show the code while it's there, so the player can compare it:

```rust
acct.browser_login("desktop"); // or "ios", "android", "console"
// Each frame, beside take_login:
if let Some(url) = acct.take_browser_url() {
    open_in_browser(&url);
}
if let Some(b) = acct.browser_code() {
    show(&format!("Is this the code on the page? {}", b.code));
}
```

`cancel_browser_login` is for the button that closes it. A code works for 10 minutes; then `take_login` says so, without a connection up to a minute later.

A start without a connection plays as the player who signed in last in your game, with their saves and achievements. A game that stores `player_token` itself plays as the token it starts with.

A sign-in can end in the middle of a game, when the player signs out everywhere from another device. The kit notices once, sends nothing more as them, and shows nothing itself; the game says it:

```rust
if acct.take_player_change() == Some(PlayerChange::SignInEnded) {
    // Keep a token you stored until the next one comes. `acct.signed_out()` stays true until somebody signs in.
    show("You've been signed out. Sign in again to keep your progress.");
}
```

The game goes on. What it saves and unlocks until then stays on the device (`save_waits` is true) and goes up when the same player signs in again, never as anyone else.

What's kept on the device: in the game's save folder (`data_dir`), the last copy of each save Partii had, the saves and achievements Partii doesn't have yet, what the player owns, an id for the device's guest, and the ids of the accounts that played there; readable JSON, not encrypted. A player's saves stay for as long as they play there and go about 90 days after they last did, or at once with `forget_player`; deleting the game's folder removes everything.
