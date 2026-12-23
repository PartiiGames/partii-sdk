//! The live room protocol (wire format v1): what the edge says about rooms and
//! their members, and how relayed game packets are framed.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The protocol version a client sends in `hello`.
pub const PROTOCOL_VERSION: u32 = 1;

/// A relayed packet: `[0x01][to u16 BE][payload]`.
pub const RELAY_FRAME: u8 = 0x01;
/// Several datagrams to one member in one relay frame: `[0x02][to][n]{[len u16 LE][bytes]}`.
/// Every relayed frame is an edge request, so a flush goes out as one.
pub const RELAY_BUNDLE: u8 = 0x02;
/// One upload of the same bytes to several members:
/// `[0x03][kind u8][count u8][to u16 BE × count][payload]`, `kind` being
/// `RELAY_FRAME` or `RELAY_BUNDLE`. Client to edge only: each listed member
/// gets `[kind][from][payload]`, what a plain frame to it delivers. For
/// unreliable traffic only, and only to an edge whose `welcome` said
/// `relay_multi: true` (an older edge drops it silently).
pub const RELAY_MULTI: u8 = 0x03;
/// The `hello` cap that asks the edge whether it takes `RELAY_MULTI`.
pub const RELAY_MULTI_CAP: &str = "relay_multi";
/// Most members one `RELAY_MULTI` lists (the edge reads no more: its
/// `MAX_MEMBERS`, the largest room).
pub const RELAY_MULTI_MAX: usize = 32;
/// Send to every other member.
pub const BROADCAST: u16 = 0xffff;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct IceServer {
    pub urls: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub username: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credential: Option<String>,
}

/// Derives `Default` so code that builds one can end with `..Default::default()`
/// and keep compiling when fields are added.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Member {
    pub mid: u16,
    pub kind: String,
    pub name: String,
    #[serde(default)]
    pub meta: Value,
    pub status: String,
    /// The member's game build fingerprint, when it sent one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub net_version: Option<String>,
    /// The partii player this member's session proved with a `player_token`
    /// (set only by the edge; only the host's views carry it).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub player_id: Option<String>,
    /// While the member is away (`status` is `suspended`): why, and until when
    /// its seat is held. Only engines that opted in (hello `caps: ["away"]`) see it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub away: Option<Away>,
}

/// The hello capability that opts an engine in to the away grace
/// (PROTOCOL.md "Away").
pub const AWAY_CAP: &str = "away";
/// A room's away grace when the host sets none (ms).
pub const DEFAULT_AWAY_GRACE_MS: u64 = 30_000;
/// The edge clamps `away_grace_ms` to `MIN_AWAY_GRACE_MS..=MAX_AWAY_GRACE_MS`.
pub const MIN_AWAY_GRACE_MS: u64 = 5_000;
pub const MAX_AWAY_GRACE_MS: u64 = 300_000;

/// Why a member is away: it said so (`"hint"`, an `away` request), or its
/// socket dropped (`"dropped"`).
pub const AWAY_HINT: &str = "hint";
pub const AWAY_DROPPED: &str = "dropped";

/// A member's away hold: `member.away`, and the body of `member_away`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Away {
    /// [`AWAY_HINT`] or [`AWAY_DROPPED`].
    pub reason: String,
    /// Server time (ms since the epoch) when the seat goes: the member leaves
    /// with reason `timeout` unless it is back first.
    pub until: u64,
}

/// The hello capability of an engine that hears `host_changed` and whose game
/// can take over as host (PROTOCOL.md "Host handover").
pub const HOST_CHANGE_CAP: &str = "host_change";

/// A room's `handover` setting: it passes its host on when the host goes.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Handover {
    /// The member kinds that may become host, e.g. `["game"]`.
    #[serde(default)]
    pub kinds: Vec<String>,
}

/// Derives `Default` for the same reason as [`Member`].
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Room {
    pub code: String,
    pub game: String,
    pub host: u16,
    pub you: u16,
    pub joinable: bool,
    pub max_members: u32,
    /// Per-kind rules the host set, e.g. `{"game": {"joinable": false}, "phone": {"max": 16}}`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kinds: Option<Value>,
    /// The host's reclaim token (only the host has it). If the host's session
    /// times out, creating with `{"reclaim": {"code": code, "token": reclaim}}`
    /// within 10 minutes gets the same code back, so printed QR codes keep working.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reclaim: Option<String>,
    /// The host's game build fingerprint, when it sent one (`net_version` on create).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub net_version: Option<String>,
    /// How long an away member keeps its seat (ms; the host sets it with
    /// `away_grace_ms` on create or update, default [`DEFAULT_AWAY_GRACE_MS`]).
    /// Only engines that opted in (hello `caps: ["away"]`) see it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub away_grace_ms: Option<u64>,
    /// Set when the room passes its host on (create's `handover`; an edge from
    /// before it leaves this out, and the room then closes with its host).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handover: Option<Handover>,
    /// Handover rooms: 1 for the room's maker, one more at every change of
    /// host. Put it in what you send as host, so a member can tell a new
    /// host's message that overtook the news from an old host's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_epoch: Option<u32>,
    /// Handover rooms: `"star"` or `"mesh"`, as the host set it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub topology: Option<String>,
    #[serde(default)]
    pub meta: Value,
    pub members: Vec<Member>,
}

/// Is `v` a valid `net_version`: 1–64 characters of `[A-Za-z0-9._:-]`?
/// (A non-negative integer is also accepted on the wire; it's kept as its decimal string.)
pub fn valid_net_version(v: &str) -> bool {
    !v.is_empty()
        && v.len() <= 64
        && v.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'-'))
}

/// The error code a join gets when its `net_version` differs from the room's.
pub const VERSION_MISMATCH: &str = "version_mismatch";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rooms_round_trip_and_default() {
        let r = Room {
            code: "BKTRM".into(),
            net_version: Some("a1b2".into()),
            members: vec![Member {
                mid: 1,
                ..Default::default()
            }],
            ..Default::default()
        };
        let back: Room = serde_json::from_str(&serde_json::to_string(&r).unwrap()).unwrap();
        assert_eq!(back, r);
        let old: Room = serde_json::from_str(r#"{"code":"A","game":"g","host":1,"you":1,"joinable":true,"max_members":8,"members":[{"mid":1,"kind":"game","name":"","status":"active"}]}"#).unwrap();
        assert_eq!(old.away_grace_ms, None, "a room from an old edge (or not opted in) parses");
        assert_eq!(old.members[0].away, None);
        assert!(
            valid_net_version("a1b2c3d4e5f6")
                && !valid_net_version("")
                && !valid_net_version("a b")
        );
    }

    #[test]
    fn away_members_and_the_rooms_grace_parse() {
        let r: Room = serde_json::from_str(r#"{"code":"A","game":"g","host":1,"you":2,"joinable":true,"max_members":8,"away_grace_ms":45000,"meta":null,
            "members":[{"mid":1,"kind":"game","name":"H","meta":null,"status":"active"},
                       {"mid":2,"kind":"phone","name":"P","meta":null,"status":"suspended","away":{"reason":"hint","until":1761500000000}}]}"#).unwrap();
        assert_eq!(r.away_grace_ms, Some(45_000));
        assert_eq!(r.members[0].away, None);
        assert_eq!(
            r.members[1].away,
            Some(Away { reason: AWAY_HINT.into(), until: 1_761_500_000_000 })
        );
        let back: Room = serde_json::from_str(&serde_json::to_string(&r).unwrap()).unwrap();
        assert_eq!(back, r);
    }
}

/// Why the edge refused an `auth` (PROTOCOL.md "Signing in on a live
/// connection"). Whatever the code, nothing changed: the connection is
/// signed in (or not) as it was. Serializes as its wire string.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(from = "String", into = "String")]
pub enum AuthErrorCode {
    /// `bad_token`: the token proves no player (bad, expired, or a deleted player).
    BadToken,
    /// `player_mismatch`: the connection is signed in as another account. Sign
    /// out first (`auth` with no token) or reconnect.
    PlayerMismatch,
    /// `rate_limited`: 5 a minute per connection, 30 per network; wait `retry_after_ms`.
    RateLimited,
    /// `offline`: not sent (the socket wasn't up) or the socket dropped before the answer.
    Offline,
    /// Any other code (`unauthorized`, `internal`, a code newer than this SDK).
    Other(String),
}

impl AuthErrorCode {
    pub const BAD_TOKEN: &'static str = "bad_token";
    pub const PLAYER_MISMATCH: &'static str = "player_mismatch";
    pub const RATE_LIMITED: &'static str = "rate_limited";
    pub const OFFLINE: &'static str = "offline";

    pub fn parse(code: &str) -> Self {
        match code {
            Self::BAD_TOKEN => Self::BadToken,
            Self::PLAYER_MISMATCH => Self::PlayerMismatch,
            Self::RATE_LIMITED => Self::RateLimited,
            Self::OFFLINE => Self::Offline,
            other => Self::Other(other.to_string()),
        }
    }
    pub fn as_str(&self) -> &str {
        match self {
            Self::BadToken => Self::BAD_TOKEN,
            Self::PlayerMismatch => Self::PLAYER_MISMATCH,
            Self::RateLimited => Self::RATE_LIMITED,
            Self::Offline => Self::OFFLINE,
            Self::Other(s) => s,
        }
    }
}

impl From<String> for AuthErrorCode {
    fn from(s: String) -> Self {
        Self::parse(&s)
    }
}
impl From<AuthErrorCode> for String {
    fn from(c: AuthErrorCode) -> Self {
        c.as_str().to_string()
    }
}
impl std::fmt::Display for AuthErrorCode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The `auth` frame: attach (`Some`), renew, or drop (`None`, signs out) the
/// connection's player token without reconnecting.
pub fn auth_frame(id: u32, player_token: Option<&str>) -> Value {
    serde_json::json!({"t": "auth", "id": id, "player_token": player_token})
}

#[cfg(test)]
mod auth_tests {
    use super::*;

    #[test]
    fn auth_codes_round_trip_and_keep_unknown_ones() {
        for (s, c) in [
            ("bad_token", AuthErrorCode::BadToken),
            ("player_mismatch", AuthErrorCode::PlayerMismatch),
            ("rate_limited", AuthErrorCode::RateLimited),
            ("offline", AuthErrorCode::Offline),
            ("unauthorized", AuthErrorCode::Other("unauthorized".into())),
        ] {
            assert_eq!(AuthErrorCode::parse(s), c);
            assert_eq!(c.as_str(), s);
            assert_eq!(serde_json::to_value(&c).unwrap(), serde_json::json!(s));
            assert_eq!(serde_json::from_value::<AuthErrorCode>(serde_json::json!(s)).unwrap(), c);
        }
    }

    #[test]
    fn auth_frames() {
        assert_eq!(auth_frame(7, Some("pt_x")), serde_json::json!({"t": "auth", "id": 7, "player_token": "pt_x"}));
        let out = auth_frame(8, None);
        assert!(out.get("player_token").is_some_and(Value::is_null), "sign-out sends an explicit null");
        assert_eq!(out, serde_json::json!({"t": "auth", "id": 8, "player_token": null}));
    }
}
