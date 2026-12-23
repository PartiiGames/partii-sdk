# partii-net

Networking for games on [partii](https://partii.games):

- **Rooms:** create a room, share its join code, and get members, events and recovery (reconnects resume the same seat).
- **Peer-to-peer:** WebRTC data channels between players (unreliable and reliable), with partii's TURN and WebSocket relays as fallbacks.
- **partii-host:** the plain-UDP client transport for server-authoritative matches on partii-host ([`host`] module).
- **Netcode kit:** [`netcode`] re-exports [`partii-netcode`](https://docs.rs/partii-netcode): sequence numbers, acks and redundant inputs over unreliable datagrams.

## Away (phones in the background)

Opt in to partii's away grace with `Config { away: true, .. }` (`"away": true` in `WebEngine`'s JSON config); it's off by default, so an engine behaves exactly as before. Opted in, when a phone is backgrounded and its socket drops, its seat is held for the room's `away_grace_ms` (default 30 s; set it with `away_grace_ms` in `create_with` settings or an `update`) and the reconnect lands in the same seat. Call `engine.away()` when the app goes to the background and `engine.back()` when it returns. Others see `Event::MemberAway { mid, reason, until, .. }` and `Event::MemberBack { mid }`; a member not back in time leaves with `MemberLeft { reason: "timeout" }`. Off, a dropped seat gets the 20 s socket grace, others' presence arrives as `MemberSuspended` / `MemberResumed`, and `away()` / `back()` answer `Failed { code: "not_enabled" }` without sending anything. Protocol: <https://partii.games/docs/PROTOCOL.md> ("Away").

## Signing in on a live connection

A player who signs in after the room opened (a home room made before sign-in) can attach the token to the same connection: no reconnect, so the room code, the members and their links stay.

```rust
let req = engine.auth(Some(player_token)); // None signs out
// later, from poll():
match ev {
    Event::Authed { req: r, signed_in, player_id, changed } if r == req => { /* now player_id; changed: false = same player (renewed token) */ }
    Event::AuthFailed { req: r, code, message, retry_after_ms } if r == req => match code {
        AuthErrorCode::BadToken => {}       // bad, expired or deleted player's token
        AuthErrorCode::PlayerMismatch => {} // another account is signed in: auth(None) first, or reconnect
        AuthErrorCode::RateLimited => {}    // 5 a minute per connection; wait retry_after_ms
        AuthErrorCode::Offline => {}        // socket not up (nothing sent) or dropped before the answer
        AuthErrorCode::Other(_) => {}
    },
    _ => {}
}
```

- **Reconnects stay signed in.** On `Authed` the engine keeps the token it sent (or `None`) and every later `hello` sends it, including the resume after a dropped socket. On `AuthFailed` it keeps the token it had, and so does the connection.
- Auth replies come only as `Authed` / `AuthFailed` (never `Failed` or `RateLimited`). `Core::player_token()` reads the token hellos send now.
- `WebEngine.auth(token)` (a string, or `null` to sign out) returns the request id; the reply is an `authed` or `auth_failed` event in `poll()`. `bevy_partii`'s `Rooms::auth` wraps it too.
- After signing in, a host may list its room friends-only (`update` with `meta.listing.visibility: "friends"`). Protocol: <https://partii.games/docs/PROTOCOL.md> ("Signing in on a live connection").

## Topology: star (host-only links) or mesh

By default a room is a **star**: each member links only to the room's host (`room.host`, the member that created it) and the host links to everyone. A room of `n` keeps `n - 1` links instead of `n (n - 1) / 2`: a host, six phones and a guest go from 28 peer connections to 7, and each phone keeps one. A game where non-hosts talk to each other directly picks a **mesh** instead: every member links to every other (a WebRTC connection per pair, TURN and direct).

```rust
use partii_net::Topology;
// The host picks it when it creates the room (merge it into any other settings):
engine.create_with("mygame", "game", "Host", meta, json!({"max_members": 8, "topology": "mesh"}));
// or Topology::Mesh.settings() for just {"topology": "mesh"}. No topology: a star.
```

- **The creator decides.** Its engine tells every member the room's topology over signaling as it links to them, and members follow it whatever they asked for: a phone page that calls plain `join` becomes a star member of a star room, and a member that asked for a star in a mesh room meshes. Members hold their member-to-member links (not the host link) until they hear it, at most `TOPOLOGY_WAIT_MS` (2 s); a host on an older SDK says nothing (and always meshes), and then a member that asked for no topology meshes with it, while one that asked for one keeps it. A `topology` field on the room itself (when partii's edge carries one) wins at once.
- **Sends in a star.** A member's `BROADCAST` reaches the host only. A send from a member to another member has no link to go on: it is dropped and `Event::Error` says so (once per member per room). Send to the host and have the game forward it. The host sends to anyone.
- **Switching.** The host can switch a running room with `update(json!({"topology": "star"}))` (or `"mesh"`); members follow. A host page that reloads as a fresh engine is back on a mesh until it sends that update.
- **A new host** ([below](#host-handover)): the star rebuilds around it: the new host links to everyone, the others to it only. A mesh keeps its links.
- `engine.stats()["topology"]` says which one an engine follows; `Core::topology()` / `Core::linked(mid)` too.

## Host handover

A room closes when its host leaves (`RoomClosed { reason: "host_left" }`, or `"host_lost"` while the host may reclaim the code). A room can pass the host on instead, when both of these are set:

```rust
// 1. The game can carry on as host from what every member already has:
let engine = Engine::start(Config { can_host: true, ..config });
// 2. The room asks for it, naming the member kinds that may become host:
engine.create_with("mygame", "game", "Host", meta, json!({"handover": {"kinds": ["game"]}}));

match ev {
    Event::HostChanged { from, to, reason, room } if to == room.you => { /* take over; room.reclaim is your token now */ }
    Event::HostChanged { room, .. } => { /* follow room.host from here on */ }
    _ => {}
}
```

- **Who and when.** The member that has been in the room longest among those that can; at once when the host leaves, after its hold (the away grace) when its connection drops. If nobody can, the room closes as before.
- **State is yours.** Partii moves the role, not your game's state: every member must already have what the next host needs.
- **Two hosts for a moment.** Follow only messages from `room.host`, put `room.host_epoch` in what you send as host, and keep a message with a higher number than yours until `HostChanged` arrives (over a WebRTC link it can come first).
- **Slept through.** A change while this engine was reconnecting arrives as `HostChanged { reason: "missed" }` before `Online`; the new host's token then follows in a `RoomUpdated`.
- **Open lobbies.** The room leaves the list at every change; the new host lists it again with an `update` that has a `listing`.
- **Ending the room.** `close_room()` (`closeRoom()` on the web) ends it for everyone; `leave()` passes the host on. The old host may join again by code, as an ordinary member.

On the web: `"can_host": true` in the config, `"handover"` in `createWith`'s settings, and a `host_changed` event. Protocol: <https://partii.games/docs/PROTOCOL.md> ("Host handover").

Native builds use tokio; `wasm32` builds use the browser's WebSocket and WebRTC.

License: MIT OR Apache-2.0.
