# Changelog

## 0.4.7 (not out yet)

`partii-net` 0.3.1, `bevy_partii` 0.4.7 and `partii` 0.4.1. No game has to change anything to update.

- `partii-net`: **more about a closed room.** The new `Event::ClosedWhy { code, message }` comes right before `RoomClosed` when there's more to say. `removed`: the host removed this player. `not_open`: the room isn't open to them; Partii's own page tells the player more. `code` is for the game, `message` is a sentence to show the player. `RoomClosed` is as it was, and a game that doesn't know the new event compiles and runs as before. The web engine has `code` and `message` on `room_closed` itself.

    ```rust
    Event::ClosedWhy { message, .. } => why = Some(message),
    Event::RoomClosed { reason } => show_menu(why.take().unwrap_or(reason)),
    ```
- `partii-net`: a room that closed while the connection was down says its real reason once. Until now a game heard `expired` first, and then sometimes the real one as a second `RoomClosed`.

## 0.4.6 (2026-12-27)

**If your game uses `partii-account`, update to this version.** It has everything 0.4.4 and 0.4.5 have.

`partii-account` and `bevy_partii`. No game has to change anything to update.

- `partii-account`: **saves with the wrong player's name.** With 0.4.3 and older, a start without a connection could play as the last account after somebody else had signed in. A save that waits from then, on a device where several accounts played, is sent only when Partii says that this device is its player's. Else nobody can tell whose it is: it's never sent by itself, and `take_save_conflict` offers it to the player it's named after. What that player had saved before still goes up, unless the older version had already written over it.
- `partii-account`: how to word that offer: openly, for example "There's a save from this device. Is it yours?", because it may be somebody else's. A game that never calls `take_save_conflict` shows such a save to nobody; it stays on the device.
- `partii-account`: **a buy that waits for a yes on Partii isn't called off after 15 minutes.** `take_buy` still says `TimedOut` then, but the player or their parent can go on and say yes, and the item is there at the next start. A buy whose page was just left open is called off as before.
- `partii-account`: an achievement isn't lost when the game runs twice at once on a slow disk, and a game that lets go of its `Account` and starts the next one at once keeps the next one's saves as they are. A save that Partii has already isn't sent once more at the next start. And when two copies of a game with a `merge` save without a connection, the merged save has what both of them wrote.

## 0.4.5 (2026-12-27)

**If your game uses `partii-account`, update to this version.** The last save is on the disk before the game closes, also on a slow disk.

`partii-account` and `bevy_partii`. No game has to change anything to update.

- `partii-account`: letting go of the `Account`, when the game closes or the player signs out in it, waits until the last save is on this device: milliseconds, and on a slow disk 2 seconds at most, shared with `end_session`, which waits for it too. (`std::process::exit` lets go of nothing: drop the `Account` first.)
- `partii-account`: the new `wait_until_kept` waits for the same, for a game on a phone that's put away: save, and then call it.

## 0.4.4 (2026-12-27)

**If players of your game sign in, update to this version.** After somebody signs in in your game, a start without a connection now plays as them.

`partii-account` and `bevy_partii`. No game has to change its code to update; one that stores `player_token` itself, see below.

- `partii-account`: a start without a connection plays as the player who signed in last in your game, with their saves and achievements. A game that stores `player_token` itself plays as the token it starts with.
- `partii-account`: a guest's progress reaches the account they joined also when the connection dropped during the sign-in.
- `partii-account`: a game started from the Partii launcher plays as the player who started it there, also when the game has another player's `player_token`.
- `partii-account`: **if your game stores `player_token` itself:** store each one you get, and delete it only when the player signs out in your game. Until now the docs said to forget it after `SignInEnded` or `PlayerGone`; keep it then, and the next start is still the same player's.
- `partii-account`: the new `browser_login` signs in on Partii's own page in the browser, so your game never handles an email code or a password. Open the URL from `take_browser_url`, show `browser_code` while it's there, and wait for `take_login`; `cancel_browser_login` stops waiting. A guest's progress goes along.
- `partii-account`: the new `became` says which account a guest joined on this device, also at an earlier start. For games that keep something of their own under a player's id: `acct.became(&guest_id)` names the player it belongs to now, `None` when that's nobody else.

## 0.4.3 (2026-12-25)

**If players of your game sign in, update to this version.** What a game saves offline right after a sign-in now goes to the account that signed in.

`partii-account` and `bevy_partii`. No game has to change anything to update.

- `partii-account`: after a guest signs in to an account, an offline start plays as that account at once: its saves are there, and what the game saves and unlocks is the account's. Also when the game still has the guest's token from before.

## 0.4.2 (2026-12-25)

**If more than one player uses your game on the same device, update to this version.**

`partii-account` and `bevy_partii`. No game has to change anything to update; what differs is only what happens once a sign-in has ended.

- `partii-account`: **signed out in the middle of a game.** The player signs out everywhere from another device while your game runs on this one. The kit now notices with the first call that's refused for it, and then sends nothing more as that player, instead of being refused with every save. If the sign-in may only have run out, it asks once whether this device is still theirs; if so, nobody notices anything.
  - `take_player_change` says `SignInEnded` (or `PlayerGone`) at that moment, once. Until now it only did at a start. The new `signed_out` stays true until somebody signs in. The kit shows nothing itself:

    ```rust
    if acct.take_player_change() == Some(PlayerChange::SignInEnded) {
        show("You've been signed out. Sign in again to keep your progress.");
    }
    ```
  - `is_guest` says true, `player_token` and `client` are None, and `error` says why. `player_id` and `read_save` stay the player's: the game goes on.
  - What the game saves and unlocks waits on this device, as before, and goes up when the same player signs in again. If their account has a newer save by then, it's the usual conflict: your `merge`, or `take_save_conflict`.
  - `watch_purchase` and `buy` stop asking, instead of going on to their end.
- `partii-account`: **a start after a sign-out.** A game that starts without a token, on a device that was signed out of its account meanwhile, plays as a new guest. `take_player_change` says `SignInEnded` at that start, and what the account saved and unlocked waits for the account.
  - A guest's still go along when they join an account, and when Partii says that the new guest takes the old one's place (it was away too long). After a guest was deleted they don't.
  - The same in the middle of a game: a guest who joined an account on another device goes along when they sign in to that account here.
- `partii-account`: signing in after a sign-out makes this device the account's again, so the next start needs no sign-in.
- `partii-account`: `SaveConflict::written_at`: when the game wrote the save that lost, by this device's clock.
- `partii-account`: the docs of `write_save` say what `true` means: the kit has it. `save_waits` says whether Partii does.
- `bevy_partii`: `PlayerChanged` comes in the middle of a game too.

**What a game notices that only updates the version:** a game that shows `take_player_change` (or the Bevy message `PlayerChanged`) shows its "You've been signed out" also in the middle of a game. One that reads a saved token from `player_token` finds None there while signed out. `is_guest` turns to true then, so a "Sign in" button that goes by it appears.

## 0.4.1 (2026-12-25)

`partii-account` and `bevy_partii`.

**If your game uses `take_save_conflict`, look at one thing before you update:** when the player keeps the other save, call `save_conflict_done`, or they're asked again at every start. In 0.4.0 the next save of that slot ended the question by itself; now only your game does. Every other game needs no change.

- `partii-account`: **a sign-in can come with a note for the player.** Somebody signs in, and the player they had here stays a player of its own: the new `take_kept` says so once, after `take_login` gave `Ok`. `message` is ready to show; `why` is a short word such as "signin" or "family", and there may be new ones, so don't match on every one. `take_login` is as it was.

  ```rust
  if let Some(Ok(())) = acct.take_login() {
      match acct.take_kept() {
          Some(kept) => show(&kept.message),
          None => show("You're signed in."),
      }
  }
  ```

  Any way of signing in fills it: `login`, `steam_browser_login`, and a start from the Partii launcher (look once `ready()` is true).
- `partii-account`: **the game can go on saving while the player chooses.** Ask which of two saves to keep whenever it suits: what `take_save_conflict` gave you stays on the device, whatever the game saves in that slot meanwhile, until you write it back or call `save_conflict_done`. **So call `save_conflict_done` when the player picks the other one**, or after you combined both yourself; without it the game is given the save again at its next start.
- `bevy_partii`: **the plugin sets up saves.** `PartiiPlugin::new(…).account(…).saves(Saves::slots([…]).merge(…).last_write_wins([…]))`, as the last step, sets `slots`, `merge` and `last_write_wins` of the account. New example: `cargo run -p bevy_partii --example saves`.

## 0.4.0 (2026-12-25)

**Before you update, look at three things in your game:**

1. **Waiting for `pending_writes() == 0`.** Without a connection it now stays above 0, so a loop that waits for it without a limit hangs when the player quits. Give it one:

   ```rust
   let limit = Instant::now() + Duration::from_secs(2);
   while acct.pending_writes() > 0 && Instant::now() < limit {
       std::thread::sleep(Duration::from_millis(20));
   }
   ```

   What isn't sent by then is on the device and goes out the next time the game runs. Don't show "Saved" only because the loop ended: `pending_writes() == 0` means saved, else say what `error` says.
2. **Writing a slot without having read it.** Read each slot once `ready()` is true, not only at the very start, and again whenever the new `take_save_changed` names it:

   ```rust
   if !read && (acct.ready() || acct.error().is_some()) {
       read = true;
       progress = Progress::load(acct.read_save("progress"));
   }
   while let Some(slot) = acct.take_save_changed() {
       // Partii has something in this slot that the game hasn't read: read it again.
       if slot == "progress" { progress = Progress::load(acct.read_save("progress")); }
   }
   ```

   A save written without having read what's there doesn't go over it: your `merge` combines both, and without a merge the one that was there stays, `take_save_error` and one line in the log say why, and `take_save_conflict` has yours. A slot the game only ever writes, like its settings, goes into the new `AccountConfig::last_write_wins`, where the newest write always counts. Not for progress.
3. **`merge_objects` for numbers that only go up.** For a save that had to wait, Partii's keys win now, and this device's otherwise. A higher level reached offline doesn't win by itself: write your own merge that keeps the higher one.

It compiles as it is, unless you write out every field of `AccountConfig` (add `last_write_wins: Vec::new()`, or end it with `..AccountConfig::default()`). `partii-account`, `bevy_partii` and `partii` are 0.4.0, `partii-client` is 0.3.1; the other crates stay as they are.

- `partii-account`: **a save that couldn't be stored waits on this device**, the newest per slot, also after a restart. A save made without a connection since launch does too.
  - No connection, Partii down (5xx) or busy (429): it's sent again by itself, one request at a time, with growing and randomly spread pauses (2 s up to 2 minutes, and never sooner than `Retry-After`). `error` says "Not saved yet, trying again", and nothing once it's through.
  - Refused because of who's signed in (401 or 403): `error` says why ("Not saved yet: you're signed out. Sign in again and it will be saved."). It's sent when the same player is signed in again, never as another player or the device's guest. A guest who joins an account takes theirs along.
  - `take_save_error` reports each once, as before. A game that writes the slot again then is fine: the newer write takes the place of the one that waits.
  - A save is dropped only when Partii itself says that it can never be stored (over 2 MB, a bad slot name, a slot only the game's server writes); `take_save_error` says why. Any other answer may come from something on the way, and the save waits.
  - One that ran out of time six times in a row is too much for the connection: `take_save_error` says "too_slow", and it's sent again at the next start, sign-in or `refresh`, not by itself all the time.
- `partii-account`: **the last copy of each save Partii had is on the device**, so `read_save` works without a connection. It gives the save that still waits, if there is one; the new `save_waits` says that it isn't on Partii yet.
- `partii-account`: **two devices.** A save keeps the revision whose content the game was given. If that's still the newest, it's stored. If not, your `merge` combines both; without a merge the other device's stays and `take_save_conflict` gives you this device's. It's kept until the game writes the slot again or calls the new `save_conflict_done`. Don't autosave the slot while you ask the player which one to keep: that write counts as the answer. Written again as it is, it goes over the other one: that's the player's choice. (A save that never had to wait, made from what the game read, still goes over a newer one of another device when there's no merge, as before: set one.)
- `partii-account`: **the files on the device.** One file per player and slot, whole or not at all, that only the user of the device can read. Two running copies of a game don't take each other's away. If the disk is full, `take_save_error` says "not_kept" while the save is only in memory. A damaged one is put aside and costs that one save: "damaged".
- `partii-account`: saves of someone who hasn't played on the device for 90 days are removed from it (after a second look a week later, in case the clock was wrong). New: `forget_player` removes what the device keeps of the player at once, for a sign-out on a device that others use.
- `partii-account`: a slot that isn't in `AccountConfig::slots` is fetched after its first `read_save`; `take_save_changed` names it when something is there.
- `partii-account`: a sign-in answered without a token counts as refused.
- `partii-account`: the docs of `pending_writes` have an example of waiting with a limit. What isn't sent by then goes out the next time the game runs.
- `partii-account`: an achievement Partii didn't answer is sent again by itself, with the same pauses, and one refused because of who's signed in waits for that player. New: `take_achievement_error`, for an achievement the game doesn't have.
- `partii-account`: a call that gets no answer ends after 60 seconds.
- `partii-client`: `Client::call_within`: a JSON call with a time limit that also says how long the platform asks to wait (`Answer::retry_after`). The operation table is Partii's current one: a game's shared link, downloading everything, GitHub, spoken lines for a game, test players.

## 0.3.0

Every SDK crate moves to 0.3.0, `partii-account` included (it also has everything in its 0.2.2, below), as is the TLS fix of `partii-net` 0.2.2. A minor bump because of `partii-net`:

- `Event` has a new variant (`Updated`) and is `#[non_exhaustive]` from now on: a `match` on it needs a `_` arm, and later events won't break one that has it.
- `Event::Failed` has a new field: a pattern that names its fields needs `..`.
- `Engine::update` returns the request id (it returned nothing).
- `Action` has a new variant, `PostLeave`: a driver that matches on it needs one more arm.

Games that use `WebEngine` need no change.

- `partii-net`: **the engine says when the room accepted your update.** `update` and `member_update` return a request id; `Event::Updated { req, room }` (`updated` on the web) answers that one with the room as it is now, `Event::Failed` with the same `req` refuses it. No more waiting to see whether a refusal comes. `bevy_partii` has `Rooms::update` for it.
- `partii-net`: **a refusal names the field.** `Event::Failed` has `field`, such as `listing.name` with `listing_rejected` (`None`, or `null` on the web, when the edge names none).

- `partii-account`: **a sign-in that ended is no longer a silent switch to the guest.** `take_player_change` says once why the player changed (`PlayerChange`), by the time `ready` is true. Nothing at a plain start.
  - `SignInEnded`: the stored `player_token` has ended (401), so this device's guest plays now. Forget the token, and show for example "You've been signed out. Sign in again."
  - `PlayerGone`: the stored token's player no longer exists: deleted, or a guest that joined an account or was away too long. Partii doesn't say which.
  - `SignedIn`: `login`, a browser sign-in, the buy sheet or the partii launcher.
  - A banned player (403) stays the player, and `error` says so: no change is told. A game's own sign-out isn't told either.
  - An old guest token that this device's guest replaces with a new one is the same player: nothing is told, and what the game saved meanwhile is kept (it used to fail with `player_changed`).
- `bevy_partii`: the same as a message, `PlayerChanged(PlayerChange)`. The plugin takes it from the account, so read the message, not `take_player_change`.

- `partii-net` (web): **a page without WebRTC goes straight to the WebSocket relay.** No `RTCPeerConnection` (a browser or runtime with WebRTC switched off, such as Partii Runtime while its host candidates carry the LAN address), or a constructor that throws: the engine is relay only from that moment, with no retry loop and no wait on an ICE timeout (play was already on the relay, which opens the moment both peers are in the room). It logs once to the console why.
  - **Peers stop offering.** An engine without WebRTC tells each peer (`signal` data `{"pc": "none"}`, which older engines ignore), so theirs drop their WebRTC paths to it instead of offering every few seconds; their links to everyone else are unchanged.
  - For drivers: `Core::webrtc_unavailable(now)` (the web driver calls it when the constructor throws), `Core::webrtc_off()`. `Config::no_webrtc` engines tell their peers too.
- `partii-net`: **a player's LAN address goes only to players on the same network.** Every ICE candidate and session description goes through `partii_net::cand` on its way out of the engine and on its way in.
  - Two players on one network still connect directly. The engine sends host candidates on a home LAN's address (10/8, 172.16/12, 192.168/16, fc00::/7) to Partii, and Partii delivers them only to a player who connects from the same public address. Everyone else in the room never gets them.
  - Any other private address (CGNAT, link-local, loopback) isn't sent at all. mDNS names, srflx, prflx and relay candidates are kept; a private `raddr` becomes `0.0.0.0` with `rport 0`; private addresses in SDP `c=`, `o=` and `a=rtcp:` lines become `0.0.0.0`; a candidate that does not parse is dropped.
  - The rules are a table (`crates/partii-net/tests/ice-candidates.json`) that Partii's signalling passes too.

- `partii-net`: **the first connect is about 400 ms faster: the edge mints the session id.** A conn the engine picked itself was a brand-new Durable Object name, which Cloudflare checks worldwide before the session can start (about 650 ms before the socket opened, measured 2026-12-05). With `Config::conn` empty (now the default everywhere, `bevy_partii` included) the first connect goes without one, the edge mints the id, and the engine keeps the one its welcome names for every resume, reconnect and `POST /v1/leave`. A socket that drops before its welcome connects again with no conn. Backoff, jitter and the 1013 handling are unchanged. A conn of your own still works exactly as before.
  - `Core::conn()`, web `Engine::conn()` and `WebEngine.conn()` give the session id (the config's or the minted one; empty until the first welcome), so a fresh engine can resume the seat. `new_conn_id()` stays, no longer needed.
  - **Older edges still work.** An edge from before minting refuses a connect with no conn (HTTP 400 on the upgrade). The engine then switches to a conn of its own (`new_conn_id()`) for the rest of its session and connects with it at once (no backoff step), logging it once. Native reads the 400 from the upgrade; a browser's WebSocket never says why an upgrade failed, so the web driver asks `GET /v1/connect` without an upgrade after a no-conn socket fails before opening (400: an old edge; 426: an edge that mints, usual backoff). For drivers: `Core::on_socket_refused(now, status)`, `Core::on_mint_refused(now)`, `Core::mint_probe_url()`.

- `partii-net` (web): **no more leaked peer connections.** Every handler on a peer connection, its data channel and the session socket was `forget()`-ed, and the connection-state handler captured its own pc, so no closed RTCPeerConnection was ever collected (staging 2026-12-05, strict NAT: the host made 48 in 6 min, closed 45, collected 0). Handlers now live with their pc (or socket); closing one detaches them, closes the channel and the pc, then frees them. The state handler reads the pc from the event. A pc rebuilt without a close first lets the old one go too.
- `partii-net`: **a WebRTC path that can't open is no longer rebuilt every ~15 s forever.** While another WebRTC path of the same link is open (TURN carrying play while the direct path fails), a failed path waits 30 s, then 60 s, then every 5 min (`PC_RETRY_SLOW_MS`). With nothing else open it keeps the fast schedule (1, 2, 4, 8, 10 s) five times, then goes to the same slow one. A path that was open and dropped still gets the 60 s short leash, and a resume still retries at once.

- `partii-net`: **reconnects back off from an overloaded edge.** Staging 2026-12-05: a session object closed its socket with 1013 ("Service overloaded; retry later") and refused reconnects ("Too many requests queued"); engines that reconnected at once each time only fed its queue.
  - A socket now counts as up (the backoff starts over) only once it has stayed up `SOCK_STABLE_MS` (3 s) after its welcome. One that drops sooner, or any close with code 1013 (`CLOSE_TRY_AGAIN_LATER`), is a failed connect and waits its step of `[0, 250, 500, 1000, 2000, 4000]` ms.
  - Each wait is stretched by up to 50% at random, so engines dropped together don't return in lockstep.
  - **An engine stall is not a dead socket.** A tick that comes more than 2.5 s after the last one (a frozen tab, a blocked main thread) gives the socket a fresh silence window instead of dropping it unread; each such drop used to be one more socket on the conn.
  - Web: **one live socket per conn.** On every reconnect the old socket's handlers are detached and it is closed at once; nothing it does later (a close that never finishes) reaches the engine. A handshake that fails with only an `error` event (Node's WebSocket) counts as the close, so the engine retries instead of waiting out the 5 s connect timeout.
  - For drivers: `Core::on_socket_closed_code(now, Some(code))` passes the close code (`on_socket_closed(now)` is the same with none); the native and web drivers do.

- `partii-net`: **leaving always lands, fast.** A host's `leave()` used to be lost when its socket was busy or reconnecting (a host flooding the relay gets its socket closed every few seconds): guests then waited out the away grace and saw `host_lost`. Now, on an edge that acks leaves, the leave goes on the socket with the room's code, and if no ack comes within 300 ms (or the socket is down) it goes once more as `POST /v1/leave`. Either way the edge takes it once and guests get `room_closed host_left` at once. Older edges get the plain `leave` as before.
  - **Bounded, awaitable:** the leave is over within about 500 ms. Native: `Engine::leave_wait() -> bool` blocks until then (`true` when partii is known to have it); dropping the `Engine` waits for it too (it also leaves now when the drop lands mid-flood behind queued sends). Web: `WebEngine.leave()` returns a Promise of that boolean (the POST is a `fetch` with `keepalive`, so it outlives a closing page); Rust on wasm: `Engine::leave_wait().await`. `leave()` still returns at once.
  - A socket that resumes while the edge still holds the room this engine left leaves it again instead of taking it back.
  - Native: **pings and requests no longer queue behind relay bytes.** The session socket keeps text frames (pings, requests, the leave) in their own queue, written before the next relay frame. A host flooding the relay faster than its link used to hold its pings seconds behind the flood, miss the edge's pong, and drop the socket as silent every few seconds.
  - For drivers: `Action::PostLeave { url, body }` (report with `Core::on_leave_posted(ok)`), `Core::leaving()`, `Core::leave_landed()`; the hello says `caps` `"leave_ack"`. Wire: partii's PROTOCOL.md "Leaving".

- `partii-net`: **less relay traffic.** A flush's datagrams on the WebSocket relay go out per link in as few frames as fit (reliable and unreliable apart, each frame within the edge's 64 KB). When several members get the same unreliable frame, it goes up once (`RELAY_MULTI`) and the edge hands each their copy, as they got it before; only on an edge that says it takes them. Reliable messages, acks and pings never do.
- `partii-net`: **a socket stuck connecting is given up after 5 s** and tried again; it used to wait forever. A create or join held for the socket has exactly one outcome.
- `partii-net` (web): `WebEngine.close()` stops an engine without leaving the room, so a fresh engine can resume the seat. `free()` does the same; it used to leave the socket open.
- `partii-client`: operations regenerated from Partii's API.

## partii-net 0.2.2 (2026-12-23)

Only `partii-net` moves. Games on 0.2.1 get it with `cargo update -p partii-net`.

- Native: **rooms no longer fail in a game that also uses `partii-client` or `partii-account`.** `ureq` 3.6 (2026-12-05) brings rustls a second crypto provider, and the session socket then panicked at its first connect: the engine stayed offline. A game with a `Cargo.lock` from before that isn't affected. The socket now names its provider.

## partii-account 0.2.2 (2026-12-23)

Only `partii-account` moves; every other crate stays at 0.2.1. Games on 0.2.1 get it with `cargo update -p partii-account`: nothing public changes or goes away, one method and one type are new.

- `partii-account`: **sign-ins that end, and saves that fail.**
  - A stored `player_token` that has ended (401) becomes this device's guest, once. Banned or refused (403), offline and 5xx keep the player.
  - A missing or revoked key is asked once, not forever: `error` says so, `ready` stays false, and every write, sign-in and buy is answered with the refusal at once.
  - After a sign-in as someone else, `read_save` never shows the last player's save: a slot the new player hasn't saved is empty. Only a guest that merged into the account takes its saves along. A write made before the change isn't sent.
  - A write made before the player's saves were fetched (offline at launch, during a sign-in) merges with them; it used to replace them.
  - An achievement earned offline stays with the player who earned it: signed in as someone else, it waits in the queue until they are back. A guest who merges into an account takes theirs along. A queue left by an older version goes to whoever signs in next, as before.
  - New `take_save_error` (`SaveError {slot, code, message}`): a write that wasn't stored, and why. `pending_writes` at 0 only says every write was answered.

## 0.2.1 (2026-11-25)

Every SDK crate moves to 0.2.1. Patch bump: one new `Config` field, on by default.

- `partii-net`: **room connection stats.** While your game is in a room, the engine tells partii how each of its links is connected, so partii can find the places where players end up on a slow path and fix them.
  - **What's sent:** for each link, which way it goes (partii's relay, a TURN relay, or straight to the other player), how long it spent on each, how fast each was (typical and worst-case round trip), how long each took to open, how often opening one failed, the kind of network route it settled on, and whether it was stuck on partii's relay.
  - **Nothing about players:** no addresses, no names, no player ids; only the link's member number in the room. Each link is reported by one end only.
  - **How often:** one small message about every 30 seconds while in a room, and one last one just before the game leaves. It never holds up leaving. It goes only to an edge that asks for it, so older partii servers never see it.
  - **Turning it off:** `Config { no_net_stats: true, .. }` (JSON `"no_net_stats": true` for `WebEngine`). Code that builds a `Config` literally needs `..Default::default()` or the new field.
  - The hello says `caps: ["reset", "net_stats"]` now (plus `"away"` when opted in). Wire details: partii's PROTOCOL.md "Network stats".
  - For drivers: `Core::on_pc_candidates(mid, path, gen, local, remote)` takes the selected candidate types (the web engine reads them itself); `Link::take_rtt_samples`.

## 0.2.0 (not published on its own; included in 0.2.1)

Every SDK crate moves to 0.2.0 (one workspace version). Minor bump: new public fields and enum variants.

- `partii-net`: **faster failover that does not flap** (tested from 9 Fly regions against staging, and in simulation with 300-600 ms stalls every 3-5 s plus 2% loss). Timings:
  - **Suspect window 400 ms to 1.1 s, learned per path.** A WebRTC path quiet that long hands play to a stand-in (the best other path still answering, else the ws relay) until it answers again. A steady path stays at 400 ms; one that stalls now and then waits its recent worst gap between pongs plus 250 ms. Clean-path failover: play resumed in 422-690 ms on Fly.
  - **Dead window 1 to 2.5 s (at least 2 missed pongs).** Past it, play switches off the path for good: 1 s on a steady path, else its learned worst gap plus two pings.
  - **Promote hold 1.5 s, doubling up to 2 min.** Play goes back to a path that died only after it has answered for 1.5 s. Each further death within 3 min doubles the probation (10 s, 20 s... up to 2 min), and any other healthy path is preferred meanwhile.
  - **3 s settle after a stall.** Play does not leave a path that just stalled because another scores better for a moment.
  - **pc open timeout 7 s** (was 12 s): a doomed attempt gives way to a fresh one sooner; TURN over TLS opens in 2.6-4.4 s.
  - **Rebuild a path that died every 1 s for 60 s, with a 4.5 s open timeout**, so play is back on WebRTC within ~7.5 s of the network returning (was up to ~29 s).
  - Reliable messages stay complete and in order through every switch (ARQ), on native and web (same `Link`).
  - Jitter (450 ms stalls, ~570 ms as measured, every 3-5 s): 0-0.86 switches/min on Fly where it was 5.6-19.
  - New in `stats()` per peer: `detours`, `detour_ms`, `suspect_after_ms`.
- `partii-net`: **TURN over TLS 443 for native clients.** A `turns:` server is reached through a local TLS bridge (webrtc-rs speaks only UDP to TURN), so native games open the TURN path on networks that block UDP (7 of 8 regions with UDP dropped, at TURN speed). Browsers already did this themselves.
- `partii-net`: **Nagle off** on the session socket (native): ws relay RTTs drop by up to ~200 ms (iad-fra p50 348 to 132 ms).
- `partii-net`: **join retry.** A join the edge answers with `internal` (a Durable Object call lost in transit) or `unavailable` is sent again with the same id, 250 ms then 500 ms later, before the game hears `Failed`. The edge's join is idempotent per connection, so a join that did land returns the same seat (no second seat, no second `member_joined`). Real refusals (`not_found`, `full`, `version_mismatch`...) go straight to the game; `leave()` or a dropped socket cancels pending retries.
- `partii-rtc`: candidate-pair stats name their candidates with the ids the candidate stats use, so the selected pair's local and remote candidates resolve.

- `partii-net`: the **away grace** (PROTOCOL.md "Away"), **opt-in**: `Config { away: true, .. }` (JSON `"away": true` for `WebEngine`). Off by default, so a game that only bumps the SDK sees exactly what it saw before (hello `caps: ["reset"]`, the 20 s grace, `MemberSuspended` / `MemberResumed`). Opted in (hello `caps: ["reset", "away"]`), a dropped socket (a phone frozen in the background) keeps its seat for the room's `away_grace_ms` (default 30 s, 5 s to 5 min) instead of the 20 s socket grace, and comes back into the same seat on the same `conn`.
  - New events `MemberAway { mid, reason: "hint" | "dropped", until, grace_ms }` and `MemberBack { mid }` (a `reset` back restarts the reliable link, as `member_resumed {reset}` did). Opted-in engines get these **instead of** `MemberSuspended` / `MemberResumed`; those still arrive from an edge or room that sends the old frames. The ws path to an away member closes (the edge drops packets to it; reliable sends wait and go out when it's back) and its WebRTC paths restart on `MemberBack`.
  - `away()` / `back()` on `Core`, the native and web `Engine` and `WebEngine`: hint `{"t":"away"}` when the app goes to the background and `{"t":"back"}` when it returns on a socket that survived (a reconnect is back on its own). `away()`'s reply is the new `Event::AwayHeld { req, reason, until, grace_ms }`; `Core::away_hold()` reads it back. An away engine whose socket stays up past `until` gets `RoomClosed { reason: "timeout" }` (the seat is gone; join again).
  - `away_grace_ms` in `create_with` settings and `update` patches (host only).
  - Without `Config::away`, `away()` / `back()` send nothing and answer `Failed { code: "not_enabled" }`.
  - `Config` deserializes with defaults for every missing field, so `WebEngine`'s `{edge, key}` config works as documented. Code that builds a `Config` literally needs `..Default::default()` (or the new `away` field).
- `partii-net`: **sign in on a live connection** (PROTOCOL.md "Signing in on a live connection"): `auth(token: Option<String>) -> u32` on `Core`, the native and web `Engine`, `WebEngine` (`auth(token | null)`) and `bevy_partii::Rooms` sends `{"t":"auth","id","player_token"}` (`None` signs out) without reconnecting: the room code, members and links stay. Replies are the new events `Authed { req, signed_in, player_id, changed }` and `AuthFailed { req, code: AuthErrorCode, message, retry_after_ms }` (`bad_token`, `player_mismatch`, `rate_limited`, `offline`, or `Other`); auth never answers with `Failed` / `RateLimited`. On `Authed` the engine keeps the new token (or none) for every later `hello`, so resumes after a drop stay signed in; a refusal keeps the old one. `Core::player_token()` reads it.
- `partii-protocol`: `AuthErrorCode` (`BadToken`, `PlayerMismatch`, `RateLimited`, `Offline`, `Other(String)`; serializes as the wire code) and `room::auth_frame`.
- `partii-net`: room **topology**, and **star is the default**: a room created with no `topology` setting makes members link only to the host, and the host to everyone: `n - 1` peer connections instead of `n (n - 1) / 2` (a host with six phones and a guest: 7, not 28; each phone keeps 1). **Behaviour change:** a game whose non-hosts send to each other directly (member to member, or a member's `BROADCAST` meant for everyone) creates its room with `{"topology": "mesh"}` (or `Topology::Mesh.settings()`) to keep the old full mesh. The host announces the room's topology to each member over signaling (`signal` data `{"pc": "net", "topology": ..}`; older engines ignore it) and members follow it, so phones that call plain `join` need no change; members hold member-to-member links for up to `TOPOLOGY_WAIT_MS` (2 s) for it. A host on an older SDK never announces and always meshes: after the wait, a member that asked for no topology meshes with it, and one that asked for one keeps it. Nothing else on the wire changes. In a star, a member's `BROADCAST` reaches the host only, and a send to another member is dropped with one `Event::Error` per member. The host may switch with `update({"topology": ..})`. New: `Topology`, `TOPOLOGY_WAIT_MS`, `Core::topology()`, `Core::linked(mid)`, `stats()["topology"]`. The edge closes a room whose host leaves, so there is no migration; a room that names a new host rebuilds the star around it.
- `partii-protocol`: `Member.away: Option<Away>` (`{reason, until}`), `Room.away_grace_ms`, the `Away` type and `AWAY_CAP`, `DEFAULT_AWAY_GRACE_MS`, `MIN_AWAY_GRACE_MS`, `MAX_AWAY_GRACE_MS`, `AWAY_HINT`, `AWAY_DROPPED`.
- `partii-account`: **raw crash frames**. `install_panic_hook` also records the panic's stack as module + offset (≤96 frames) and each module's build id (≤24 modules: `gnu:` build-id note, `macho:` LC_UUID, `pdb:` GUID + age), and the report carries them as `frames`, `modules`, `build_id`, `main` and `arch`, so a stripped release's crash can be symbolized offline (partii's docs/CRASHES.md "Raw frames"). No new dependencies (`_Unwind_Backtrace`, `dl_iterate_phdr`, `dladdr`, `RtlCaptureStackBackTrace`); Linux, Android (64-bit), macOS, iOS and Windows; elsewhere the report is as before. They never change how partii groups a report. Needs an edge that stores them (older edges ignore them).
- `partii-account`: **the track in panic reports**. `install_panic_hook` reads `PARTII_TRACK` once (partii's docs/TRACKS.md: a track build starts with it) and stamps it into each panic at crash time, so the report's context has `track` for the build that crashed, even if the next launch (which sends it) is another. Unset, or not a track name (1-32 of `a-z`, `0-9`, `-`): no `track` key (never a null, which the edge would drop the context for). Works with today's edge (context is stored as is).
- `partii-client`: **feature flags** (`partii_client::flags`): `Flags::new(FlagsConfig { base, key, game, defaults, ranges, cache_path, .. })`, `get` / `get_bool` / `get_int` / `get_str` / `all` at once, `refresh()` (blocking, 2 s timeout, `If-None-Match` / 304, never panics or errors: offline is the disk cache, else the compiled defaults), `match_values()` for the host handshake, and the admin calls `admin()`, `override_flag()`, `clear_override()`. Only values of the compiled default's type are taken, and ints only within the flag's range (the edge's `ranges` and the game's own). The generated table has int flags' `min` / `max` on `flagsDefine`. Additive.
- `partii-client`: the referral portal (`referralsVisit`, `referralsHistory`, `referralsDashboard`; CLI `partii referrals visit|history|dashboard`) a project's Stripe dashboard link (`payoutsDashboard`; CLI `partii payouts dashboard`), and the sales of the projects a player runs as a developer (`playerProjectsEarnings`; CLI `partii earnings projects`). Additive.

## 0.1.0 (2026-10-21)

First public release.

- `partii-protocol`, `partii-netcode`, `partii-client`, `partii-net`, `partii-account`, `partii-content`: moved out of partii's platform repository (formerly `partii-engine` and `partii-api`).
- `partii-net::host`: a seat in a partii-host match over plain UDP (tagged packets, JOIN retries, path-probe answers). `join_with` sets how long a quiet host may stay quiet before the seat closes, so a client notices a dead host fast and asks for the match's new endpoint (partii's directory moves matches off dead hosts, at a new generation).
- `partii-server`: the `Game` trait, `export_game!` for the partii-host ABI v0.1, and `testing::Sim`.
- `bevy_partii`: Bevy 0.20 plugin.
- `partii-client`: hosted servers (`serversStart`, `serversSeat`, `serversStop`, `serversList`) and server builds (`buildsUpload` with `kind=server` and its benchmark settings). Additive.
- `partii-webrtc`, `partii-rtc`, `partii-rtc-sctp`, `partii-rtc-datachannel`: webrtc-rs 0.21 forks with game-tuned SCTP timers.
