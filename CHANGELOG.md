# Changelog

## partii-account 0.2.2 (not published yet)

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
