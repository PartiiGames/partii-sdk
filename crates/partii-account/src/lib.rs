//! The player's partii account inside a game.
//!
//! * **Sign-in**: a guest account per device (a random id kept in the game's
//!   data folder), created on first launch with no form. `login` links
//!   email, Apple, Google, Discord or Steam later: the guest becomes (or
//!   merges into) that account, and this device signs in to it from then on.
//!   When the player changes, `take_player_change` says why: a sign-in that ended
//!   is never a silent switch to the guest.
//! * **Signed out in the middle of a game** (from another device, for example):
//!   `take_player_change` says so once and `signed_out` stays true. Offer a
//!   sign-in; until then what the player saves and unlocks waits on this device,
//!   for them only.
//! * **Other calls** (player content, …): `client()` is an API client
//!   signed in as this player, for any operation in API.md.
//! * **Entitlements**: which SKUs the player owns. The last answer is cached
//!   for a week, so a paid game stays unlocked offline.
//! * **Cloud saves**: named JSON slots. Reads come from the last copy on this
//!   device, also without a connection; writes queue. Read a slot before you
//!   write it: a save that never saw what was there doesn't go over it. When another device wrote first, the game's merge
//!   function combines both copies and the write is retried. A write that
//!   wasn't stored says so: `take_save_error`. One that couldn't be sent (no
//!   connection, Partii down or busy) waits on this device and is sent again by
//!   itself; one Partii refused because of who's signed in (signed out, banned)
//!   waits until that player is signed in again. If another device saved while
//!   it waited and there's no merge function, that one stays, and yours is in
//!   `take_save_conflict`.
//! * **Checkout**: a store URL to open in the browser; `refresh` afterwards.
//! * **The partii launcher**: started from it (PARTII_LAUNCH_TICKET set), the
//!   game signs in as the launcher's player by itself; see
//!   `started_from_launcher`.
//! * **Analytics**: `track` events and `report_error`s, batched to the
//!   developer's dashboard (`analytics.rs`); `end_session` on quit.
//! * **Achievements**: `unlock_achievement` / `achievement_progress`. They
//!   queue on disk, so unlocks made offline reach partii later with the time
//!   they happened; `take_unlocked` lists the new ones for an in-game toast.
//!   Ones Partii didn't answer or refused because of who's signed in wait as
//!   saves do.
//!
//! All network work runs on one background thread; the frame never waits.
//!
//! ```no_run
//! use partii_account::{Account, AccountConfig, PlayerChange};
//! let acct = Account::start(AccountConfig {
//!     game: "mygame".into(),
//!     key: Some("pk_mystudio_game_...".into()),
//!     data_dir: "/path/to/save/folder".into(),
//!     slots: vec!["progress".into()],
//!     ..AccountConfig::default()
//! });
//! // each frame / when needed:
//! if acct.owns("full") == Some(true) { /* unlock */ }
//! acct.write_save("progress", r#"{"level":3}"#);
//! if acct.take_player_change() == Some(PlayerChange::SignInEnded) {
//!     // keep the stored token until the next one comes; show "You've been signed out. Sign in again."
//! }
//! acct.track("level_complete", serde_json::json!({ "mission": 3, "secs": 81.5 }));
//! // on quit:
//! acct.end_session(std::time::Duration::from_secs(2));
//! ```

mod analytics;
pub mod buy;
mod crash_addrs;
mod runs;
mod saves;
mod session;
pub use analytics::{install_panic_hook, this_platform, MAX_QUEUED};
pub use buy::{BuyOutcome, BuyStatus};

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use partii_client::Client;
use serde_json::{json, Value};

use saves::{send_kept, send_new, KeptSave, Round, Store};
use session::{ask, json as json_as, live};

/// Combine this device's copy of a slot with the platform's newer copy:
/// `(slot, mine, theirs) -> merged`. `None` keeps this device's copy. (With no merge function at
/// all, a save that had to wait, or was written without reading what was there, doesn't replace
/// the other one: `take_save_conflict`.)
pub type Merge = fn(&str, &str, &str) -> Option<String>;

#[derive(Clone)]
pub struct AccountConfig {
    /// partii edge base URL.
    pub edge: String,
    /// The game's publishable key.
    pub key: Option<String>,
    /// A player token to use instead of guest sign-in (tests, linked accounts).
    /// One that has ended (401) falls back to this device's guest, once; `take_player_change`
    /// says so.
    pub player_token: Option<String>,
    /// The game's id on partii.
    pub game: String,
    /// Where the device id and entitlement cache live (the game's save folder).
    pub data_dir: PathBuf,
    pub display_name: String,
    /// The save slots the game reads: fetched at sign-in, so `read_save` has them once `ready` is
    /// true. (Another one is fetched after its first `read_save`; `take_save_changed` names it then.)
    pub slots: Vec<String>,
    /// Combines this device's copy of a save with another device's newer one. Set one, even
    /// `merge_objects`: without it, a save made while another device saved writes over that
    /// device's progress.
    ///
    /// ```
    /// # use partii_account::{merge_objects, AccountConfig};
    /// let cfg = AccountConfig {
    ///     merge: Some(merge_objects), // or your own: |slot, mine, theirs| Some(both)
    ///     ..AccountConfig::default()
    /// };
    /// ```
    pub merge: Option<Merge>,
    /// Slots the game only writes, or where only the newest matters: settings, statistics it counts
    /// itself, the last level looked at. A write there always goes over what Partii has: it isn't
    /// merged, needs no `read_save` first, and never ends in a conflict. That also goes for one that
    /// waited for a connection, whatever another device wrote since.
    ///
    /// **Never for progress**: a new game on a second device would replace it.
    pub last_write_wins: Vec<String>,
    /// The game's version, platform ("macos", "ios", …; `this_platform()`)
    /// and build ("steam", "demo", "appstore", …): every event carries them.
    pub version: String,
    pub platform: String,
    pub build: String,
    /// Send events and error reports (the player's "share anonymous stats").
    pub analytics: bool,
}

impl Default for AccountConfig {
    fn default() -> Self {
        AccountConfig {
            edge: "https://api.partii.games".into(),
            key: None,
            player_token: None,
            game: String::new(),
            data_dir: PathBuf::from("."),
            display_name: "Player".into(),
            slots: Vec::new(),
            merge: None,
            last_write_wins: Vec::new(),
            version: String::new(),
            platform: this_platform().into(),
            build: String::new(),
            analytics: true,
        }
    }
}

#[derive(Default)]
struct State {
    /// Signed in and the first fetch is done.
    ready: bool,
    player_id: Option<String>,
    player_token: Option<String>,
    /// Sign-in providers linked to the player ("device" alone: a guest).
    providers: Option<Vec<String>>,
    /// The sign-in ended in the middle of the game, and nobody signed in since. `player_id` and
    /// `earner` are still theirs: so is what the game saves.
    signed_out: bool,
    /// Tokens that are over (`session.rs`).
    retired: HashMap<String, session::Retired>,
    retiring: Arc<Mutex<()>>,
    renewed_at: Option<Instant>,
    /// What playersGuest is asked with, for a renewal.
    device_guest: Option<Value>,
    /// Who became whom, to be noted (`settled`).
    became: Option<(String, String)>,
    /// A guest made for this device after a sign-out, never played.
    spare_guest: Option<String>,
    login: Option<Result<(), String>>,
    /// What the last sign-in said of the player who was here, for `take_kept`.
    stays_apart: Option<KeptApart>,
    /// Why the player changed, for `take_player_change`.
    player_change: Option<PlayerChange>,
    /// A "Sign in through Steam" page to open in the browser.
    browser_url: Option<String>,
    /// The code of the `browser_login` that's waiting for the player.
    browser_code: Option<BrowserCode>,
    /// Which sign-in through the browser counts: a later one, or `cancel_browser_login`, ends it.
    browser_try: u64,
    /// SKUs owned ("full", …); None until known (fresh install offline).
    owns: Option<Vec<String>>,
    /// slot → (rev, JSON text) as the platform has it.
    saves: HashMap<String, (i64, String)>,
    checkout: Option<Result<String, String>>,
    /// The outcome of `submit_receipt`: Err((code, message)).
    receipt: Option<Result<(), (String, String)>>,
    error: Option<String>,
    /// Writes that weren't stored, for `take_save_error` (the newest per slot).
    save_errors: Vec<SaveError>,
    /// Writes Partii doesn't have yet, every player's (`saves.rs`).
    kept: Vec<KeptSave>,
    /// slot → the revision whose content the game was given, or wrote itself. Only that can be what
    /// the game's next write was made from.
    given: HashMap<String, i64>,
    /// slot → the revision that what the game has comes from (0: none there), once it read or wrote
    /// the slot.
    asked: HashMap<String, i64>,
    /// Slots with something the game hasn't read, for `take_save_changed`.
    changed: Vec<String>,
    /// Slots being fetched because the game read them, and when the others were.
    fetching: HashMap<String, Option<Instant>>,
    /// `AccountConfig::last_write_wins`.
    last_wins: HashSet<String>,
    /// The first sign-in didn't work yet: what's written waits.
    offline: bool,
    /// Partii hasn't said yet who plays.
    undecided: bool,
    /// And the files may name the wrong one (`Store::doubt`).
    doubt: bool,
    /// Someone else signed in, and the game can't know yet: what it writes is still this player's.
    moving: Option<String>,
    /// Files to bring up to date, and the thread that does it.
    dirty: HashSet<saves::Key>,
    disk: Option<Sender<()>>,
    /// Which save is in each file, as this account wrote or found it.
    ours: HashMap<saves::Key, u64>,
    files: Option<Store>,
    /// Which account of this process it is.
    run: runs::Run,
    /// `forget_player`: whose. Nothing more goes on the disk until someone signs in.
    forgotten: Option<String>,
    /// Files that couldn't be read: whose (a hash), and the slot.
    damaged: Vec<(u64, String)>,
    /// Files that couldn't be written: why, and whether the game was told.
    not_kept: HashMap<saves::Key, (String, bool)>,
    /// Achievements partii doesn't have yet, everyone's. The file follows (`Store::put_queue`).
    unlocks: Vec<QueuedAchievement>,
    /// Every one this process ever had in `unlocks`: others in the file are another process's.
    unlocks_known: HashSet<(String, u64)>,
    unlocks_dirty: bool,
    /// The disk's thread is writing.
    writing: bool,
    /// How long the game's end has waited for the disk (`Account::files_done`), until it's done.
    quit_waited: Duration,
    /// Why this player's queued achievements were refused, while they wait.
    unlocks_refused: Option<String>,
    /// No answer to this player's achievements this many times in a row: not before `unlocks_next`.
    unlocks_tries: u32,
    unlocks_next: Option<Instant>,
    /// Achievements that can never be stored, for `take_achievement_error`.
    achievement_errors: Vec<AchievementError>,
    /// Whose an achievement earned now is (`QueuedAchievement::player`), signed in or not yet.
    earner: Option<String>,
    /// Who else that player was since the start: a guest before they got an id or signed in.
    was: Vec<String>,
    /// Achievement ids unlocked (as partii has them, plus this session's).
    achieved: std::collections::HashSet<String>,
    /// Achievements partii just confirmed as newly unlocked, for `take_unlocked`.
    newly: Vec<String>,
    /// Listening for a purchase (`watch_purchase`) until this instant.
    watching: Option<std::time::Instant>,
    /// A purchase landed while watching, for `take_purchased`.
    purchased: bool,
    /// The buy sheet to show when the browser couldn't be opened (`take_buy_url`).
    buy_url: Option<String>,
    /// Buys that ended, for `take_buy`.
    buys: Vec<BuyOutcome>,
    /// item id → count the player holds (playersItems); None until fetched.
    items: Option<HashMap<String, i64>>,
}

impl State {
    fn is_guest(&self) -> Option<bool> {
        let providers = self.providers.as_ref()?;
        Some(providers.iter().all(|p| p == "device"))
    }

    /// Whose something is that the game does now.
    fn whose(&self) -> Option<String> {
        self.moving.clone().or(self.earner.clone())
    }

    /// The same for events and reports: nobody's once the player is forgotten here.
    fn whose_event(&self) -> Option<String> {
        self.whose().filter(|_| self.forgotten.is_none())
    }

    /// Whose the token is: everybody that player was. Nobody's while the game can't know yet that
    /// somebody else signed in.
    fn token_whose(&self) -> Vec<String> {
        if self.moving.is_some() {
            return Vec::new();
        }
        self.was.iter().chain(&self.earner).cloned().collect()
    }

    fn queue_changed(&mut self) {
        self.unlocks_dirty = true;
        if let Some(disk) = &self.disk {
            let _ = disk.send(());
        }
    }
}

/// A write to a save slot that the platform didn't store (`take_save_error`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SaveError {
    pub slot: String,
    /// The platform's error code ("unauthorized", "banned", "account_needed", …), or "network",
    /// "conflict" (another device's save stayed: see `take_save_conflict`), "too_slow", "not_kept",
    /// "damaged",
    /// "bad_json", or "player_changed" (someone else signed in before it was sent, and one
    /// player's progress never goes to another).
    pub code: String,
    pub message: String,
}

/// A save of this device that another device's newer save won over (`take_save_conflict`).
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct SaveConflict {
    pub slot: String,
    /// The JSON text the game wrote here.
    pub contents: String,
    /// When the game wrote it: this device's clock, ms since 1970. None: kept by an older version,
    /// which didn't note it.
    pub written_at: Option<u64>,
}

/// An achievement that can never be stored, so it was dropped (`take_achievement_error`).
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct AchievementError {
    pub id: String,
    /// The platform's error code ("not_found": the game has no achievement with this id).
    pub code: String,
    pub message: String,
}

/// Somebody signed in, and the player they had here stays a player of its own, with what's theirs
/// (`take_kept`).
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct KeptApart {
    /// Partii's word for the reason: "signin", "family", "both_plus", … There may be new ones: show
    /// `message`, whatever this is. Empty if Partii gave none.
    pub why: String,
    /// For the player, in a sentence or two. Never empty.
    pub message: String,
}

/// Why the player is someone else now, or signed out (`take_player_change`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum PlayerChange {
    /// The player signed in: `login`, in the browser, on the buy sheet, or from the partii launcher.
    SignedIn,
    /// The sign-in has ended (signed out elsewhere, or too old). Say so: "You've been signed out.
    /// Sign in again." Told at a start (the stored `player_token`, or the account this device played
    /// as): this device's guest plays now. Told in the middle of a game: `signed_out` is true, and
    /// what the game saves waits on this device for the same player.
    SignInEnded,
    /// The player is gone: deleted, or a guest that joined an account or was away too long. partii
    /// doesn't say which. At a start this device's guest plays now; in the middle of a game it's as
    /// with `SignInEnded`.
    PlayerGone,
}

/// What a game shows while a `browser_login` waits.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BrowserCode {
    /// Like "BCDF-2345". The page shows the same one.
    pub code: String,
    /// Where to type it by hand, on a phone or another computer.
    pub verify_url: String,
}

impl State {
    /// Whatever sign-in through the browser was waiting doesn't count any more.
    fn next_browser_try(&mut self) -> u64 {
        (self.browser_url, self.browser_code) = (None, None);
        self.browser_try += 1;
        self.browser_try
    }
}

enum Job {
    /// The game wrote this slot; the content is in `State::kept`.
    Write(String),
    /// The game read a slot that wasn't fetched.
    Fetch(String),
    Refresh,
    Checkout,
    Login(Value),
    Receipt(Value),
    /// Carries a sender for the poller, held only while it polls.
    SteamBrowser(Sender<Job>),
    /// `browser_login`: the platform, and its `State::browser_try`.
    Browser(String, u64, Sender<Job>),
    /// Signed in elsewhere (the browser poller, the buy sheet): the sign-in's answer, and who played
    /// when it began.
    SignedIn(Value, session::Before),
    /// An unlock or progress, already on disk: send what's queued.
    Achievements,
    /// Listen for a purchase of this game until then (the buy screen is open).
    WatchPurchase(std::time::Instant),
    /// Open Partii's buy sheet (through a buy link when the edge has them) and wait for the buy to end.
    Buy {
        item: String,
        purchase_id: String,
        quantity: u32,
        jobs: Sender<Job>,
    },
    /// Fetch the items the player holds.
    Items,
    /// The game let go of the account: what it asked before that is still done.
    LetGo,
}

/// An achievement unlock or progress waiting to reach partii.
#[derive(serde::Serialize, serde::Deserialize, Clone, Debug)]
struct QueuedAchievement {
    id: String,
    progress: Option<u64>,
    at: u64,
    /// Who earned it: a player id, or `DEVICE` for this device's guest before its first answer.
    /// None (queued by an older version): whoever signs in next.
    #[serde(default)]
    player: Option<String>,
}

impl QueuedAchievement {
    fn key(&self) -> (String, u64) {
        (self.id.clone(), self.at)
    }
}

const DEVICE: &str = "device";

/// What a token says about itself (`pt_<claims in base64url>.<signature>`). Only read, never
/// trusted: the platform checks the token itself.
fn token_claims(token: &str) -> Option<Value> {
    let claims = token.strip_prefix("pt_")?.split('.').next()?;
    let (mut bytes, mut bits, mut n) = (Vec::new(), 0u32, 0);
    for b in claims.bytes() {
        let v = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'-' | b'+' => 62,
            b'_' | b'/' => 63,
            _ => return None,
        };
        bits = (bits << 6) | v as u32;
        n += 6;
        if n >= 8 {
            n -= 8;
            bytes.push((bits >> n) as u8);
        }
    }
    serde_json::from_slice(&bytes).ok()
}

/// The player a token is for, so what's earned offline has an owner.
fn token_player(token: &str) -> Option<String> {
    token_claims(token)?["pid"].as_str().map(str::to_string)
}

/// Why a stored token was refused (401). A guest has no sign-in to end: theirs means they're gone.
fn why_ended(token: &str, answer: &Value) -> PlayerChange {
    let guest = token_claims(token).is_some_and(|c| c["g"] == 1);
    if guest || answer["error"]["reason"] == "player_gone" {
        PlayerChange::PlayerGone
    } else {
        PlayerChange::SignInEnded
    }
}

pub struct Account {
    st: Arc<Mutex<State>>,
    jobs: Sender<Job>,
    files: Store,
    /// The entitlements (`Cached`).
    cache_file: PathBuf,
    edge: String,
    key: Option<String>,
    game: String,
    /// The game has a merge function.
    merge: bool,
    analytics: analytics::Analytics,
    session: String,
}

/// A save slot name for a file path ("mygame/campaign-saves.json" → "campaign-saves").
pub fn slot_for(file: &str) -> String {
    let base = file.rsplit('/').next().unwrap_or(file);
    base.trim_end_matches(".json")
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || "._-".contains(c) {
                c
            } else {
                '-'
            }
        })
        .collect()
}

/// This install's id, made once and kept in `dir`. Creation is exclusive
/// (`O_EXCL`), so two first launches racing agree on one id. (Not a hard
/// link: Android's SELinux policy forbids links in app storage.)
pub fn device_id(dir: &Path) -> String {
    use std::io::Write;
    let path = dir.join("partii-device");
    let read = || {
        std::fs::read_to_string(&path)
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| s.len() >= 16)
    };
    if let Some(id) = read() {
        // (Files of older versions too.)
        saves::only_mine(&path);
        return id;
    }
    let mut b = [0u8; 18];
    let _ = getrandom::fill(&mut b);
    let id: String = b
        .iter()
        .map(|x| {
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_"[(*x & 63) as usize]
                as char
        })
        .collect();
    let _ = std::fs::create_dir_all(dir);
    let mut o = std::fs::OpenOptions::new();
    match saves::private(o.write(true).create_new(true)).open(&path) {
        Ok(mut f) => {
            if f.write_all(id.as_bytes())
                .and_then(|_| f.sync_all())
                .is_ok()
            {
                return id;
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            // Another launch won; its id may still be landing.
            for _ in 0..50 {
                if let Some(theirs) = read() {
                    return theirs;
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        }
        Err(_) => {}
    }
    read().unwrap_or(id)
}

#[derive(serde::Serialize, serde::Deserialize)]
struct Cached {
    game: String,
    owns: Vec<String>,
    /// Whose. None: written by 0.4.5 or older.
    #[serde(default)]
    player: Option<String>,
    /// The platform's signed copy (kept for support and future checks).
    signed: String,
    /// Unix ms after which the cache no longer unlocks anything.
    until: u64,
}

const WEEK_MS: u64 = 7 * 86_400_000;

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// An error answer's code and message.
fn refusal(v: &Value) -> (String, String) {
    let text = |k: &str, or: &str| v["error"][k].as_str().unwrap_or(or).to_string();
    (text("code", "refused"), text("message", "refused"))
}

/// What a call got: the HTTP status, the JSON, and how long the platform asks to wait.
struct Reply {
    status: u16,
    body: Value,
    wait: Option<Duration>,
}

impl Reply {
    fn error(status: u16, code: &str, message: String) -> Reply {
        Reply {
            status,
            body: json!({ "ok": false, "error": { "code": code, "message": message } }),
            wait: None,
        }
    }

    /// No verdict: no answer, or Partii was down or busy. The same thing may work later.
    fn unsure(&self) -> bool {
        matches!(self.status, NO_ANSWER | 408 | 425 | 429) || self.status >= 500
    }
}

/// `Reply::status` when nothing answered, or something that isn't Partii (a hotel's sign-in page).
const NO_ANSWER: u16 = 0;

/// Longest wait for one answer. Enough for the largest save (2 MB) on a slow connection.
const CALL_LIMIT: Duration = Duration::from_secs(60);

/// Tests don't wait a minute.
fn call_limit() -> Duration {
    if cfg!(test) {
        Duration::from_secs(3)
    } else {
        CALL_LIMIT
    }
}

/// A warning once per run, not each time.
fn log_once(message: &str) {
    static SAID: Mutex<Vec<String>> = Mutex::new(Vec::new());
    let mut said = SAID.lock().unwrap_or_else(|p| p.into_inner());
    if said.len() < 100 && !said.iter().any(|m| m == message) {
        log::warn!("{message}");
        said.push(message.to_string());
    }
}

/// A JSON call with its HTTP status. A credential this client doesn't have is a 401 too.
fn call(c: &Client, id: &str, args: &[(&str, &str)], body: Option<Value>) -> Reply {
    match c.call_within(id, args, body.as_ref(), call_limit()) {
        // Not Partii's answer. (413: something on the way won't ever let this much through.)
        Ok(a) if !a.body.is_object() => Reply {
            wait: a.retry_after,
            ..Reply::error(
                if a.status == 413 { 413 } else { NO_ANSWER },
                if a.status == 413 {
                    "too_large"
                } else {
                    "unexpected"
                },
                format!("{id}: status {}", a.status),
            )
        },
        Ok(a) => Reply {
            status: a.status,
            body: a.body,
            wait: a.retry_after,
        },
        Err(e) => {
            let status = match e.code {
                "unauthorized" => 401,
                "usage" => 400,
                _ => NO_ANSWER,
            };
            Reply::error(status, e.code, e.message)
        }
    }
}

/// How long to wait before trying again: 2 s, doubling up to `most` seconds, and somewhere in the
/// upper half of that, so devices that lost Partii together don't come back together. Never sooner
/// than the platform `asked` for (an hour at most).
fn pause(tries: u32, most: u64, asked: Option<Duration>) -> Duration {
    let mut b = [0u8; 4];
    let _ = getrandom::fill(&mut b);
    let random = u32::from_le_bytes(b) as f64 / u32::MAX as f64;
    let secs = (2u64 << tries.clamp(1, 16).saturating_sub(1)).min(most);
    let own = Duration::from_secs(secs).mul_f64(0.5 + random / 2.0);
    match asked.map(|a| a.min(Duration::from_secs(3600))) {
        Some(asked) => own.max(asked + (asked / 5).mul_f64(random)),
        None => own,
    }
}

/// Refused because of who's signed in, so the same thing may be stored later. Not `server_writes`:
/// only the game's own server writes those saves, whoever plays.
fn waits(status: u16, code: &str) -> bool {
    matches!(status, 401 | 403) && code != "server_writes"
}

/// Why something waits, for a game to show.
fn waiting_words(status: u16, message: &str) -> String {
    if status == 401 {
        "Not saved yet: you're signed out. Sign in again and it will be saved.".into()
    } else {
        format!("Not saved yet: {message}")
    }
}

const TRYING_AGAIN: &str = "Not saved yet, trying again";

/// Keep what a sign-in answer says about the player. Someone else than before: nothing of the
/// last player's stays, unless they merged into this one (then the saves are this player's too).
/// `ended`: the stored sign-in is over, so whoever this is isn't its player going on.
/// Only the worker calls it, together with changing its token. True: someone else, not merged;
/// then `State::moving` is set until their saves are here.
fn signed_in(
    st: &Mutex<State>,
    v: &Value,
    merged: bool,
    ended: bool,
    store: &Store,
    merge: Option<Merge>,
) -> bool {
    let new = v["player"]["id"].as_str();
    let seen = match new {
        Some(id) if lock(st).me() != id => store.seen(id),
        _ => HashMap::new(),
    };
    let mut s = lock(st);
    let before = s.me().to_string();
    let changed = new.is_some_and(|id| id != before) && (s.player_id.is_some() || ended);
    let along = !changed || merged;
    if changed {
        // Whatever this player has, the game hasn't read it.
        s.asked.values_mut().for_each(|rev| *rev = -1);
        for (rev, text) in s.saves.values_mut() {
            // The revs were the last player's.
            *rev = 0;
            if !merged {
                *text = "null".into();
            }
        }
        if !merged {
            s.items = None;
            s.owns = None;
            s.achieved.clear();
            s.newly.clear();
        }
    }
    if let Some(t) = v["player_token"].as_str() {
        s.player_token = Some(t.to_string());
        (s.signed_out, s.spare_guest) = (false, None);
        // Partii gave it out again: it's good.
        s.retired.remove(t);
    }
    if let Some(id) = new {
        // What the player until now earned goes along with them: a guest who got an id or merged.
        // Someone else's stays queued for when they are back.
        let earner = s.earner.replace(id.to_string());
        let mut moved = false;
        for a in &mut s.unlocks {
            let theirs = a.player.is_none() || (along && a.player == earner);
            if theirs && a.player.as_deref() != Some(id) {
                a.player = Some(id.to_string());
                moved = true;
            }
        }
        if moved {
            s.queue_changed();
        }
        if before != id {
            if !along {
                s.was.clear();
            } else if !before.is_empty() {
                s.was.push(before.clone());
            }
            s.saves.extend(seen);
            s.unlocks_refused = None;
            s.unlocks_next = None;
            s.unlocks_tries = 0;
            s.hand_over(&before, along, merge.is_some());
            if along && !before.is_empty() && before != DEVICE {
                s.became = Some((before.clone(), id.to_string()));
            }
            s.moving = (!along).then_some(before);
        }
        s.player_id = Some(id.to_string());
        s.say_damaged();
    }
    if let Some(p) = v["player"]["providers"].as_array() {
        s.providers = Some(
            p.iter()
                .filter_map(|x| x.as_str().map(str::to_string))
                .collect(),
        );
    }
    !along
}

/// A sign-in's token. An "ok" without one is no sign-in.
fn token_of(v: &Value) -> Option<String> {
    let token = v["player_token"].as_str().filter(|_| v["ok"] == true);
    token.filter(|t| !t.is_empty()).map(str::to_string)
}

/// Does this answer's player have an account (more than a device to sign in with)?
fn has_account(v: &Value) -> bool {
    let providers = v["player"]["providers"].as_array();
    providers.is_some_and(|p| p.iter().any(|p| p != "device"))
}

/// This device played as `before`, and `v` says who it plays as now, without a token. Are they the
/// same person, so that what waits goes along? Never from one of `Store::apart`: an account, or
/// somebody who was signed out. A guest goes on as the account they joined, if the files say that it
/// was a guest (an older version's don't), and as the new guest that takes their place (Partii says
/// whose; an older one says nothing).
fn goes_on(before: &str, store: &Store, v: &Value) -> bool {
    if before.is_empty() || before == DEVICE || v["player"]["id"] == before {
        return true;
    }
    if store.is_apart(before) || store.account().as_deref() == Some(before) {
        return false;
    }
    if has_account(v) {
        return store.lists_apart();
    }
    let says = v.get("replaces_guest");
    says.is_none_or(|whose| whose.as_str() == Some(before))
}

/// The same for a start with `before`'s stored token, which was refused (`gone`: because there's no
/// such player any more). It may be of anyone who played here, so Partii has to say that it's them:
/// `merged_from` names a guest who joined this account, also when the sign-in's answer got lost.
fn stored_goes_on(before: Option<&str>, gone: bool, store: &Store, v: &Value) -> bool {
    let Some(before) = before else { return false };
    let is = |who: &Value| who == before;
    let named = is(&v["replaces_guest"]) || is(&v["merged_from"]) || is(&v["player"]["id"]);
    let joined = gone && has_account(v) && store.guest().as_deref() == Some(before);
    (named || joined) && goes_on(before, store, v)
}

/// Somebody signed in, not a new session of a live one: does what the player until now left go along
/// with them? Noted for the next starts before anything changes.
fn who_signed_in(before: &session::Before, v: &Value, store: &Store, st: &Mutex<State>) -> bool {
    let along = before.along(v, st);
    let out = {
        let s = lock(st);
        s.player_id.clone().filter(|_| s.signed_out)
    };
    if let Some(id) = out {
        match along {
            true => store.set_apart(&[], &[&id]),
            false => store.set_apart(&[&id], &[]),
        }
    }
    along
}

/// What's kept is on the disk. False: not within `wait`, or it can't be kept.
fn on_disk(st: &Mutex<State>, wait: Duration) -> bool {
    let until = Instant::now() + wait;
    loop {
        {
            let s = lock(st);
            if !(s.writing || s.unlocks_dirty || !s.dirty.is_empty()) {
                return s.not_kept.is_empty();
            }
        }
        if Instant::now() >= until {
            return false;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// Once what goes along is on the disk as the new player's, and not before, the files may say who the
/// last one became. False: it isn't yet.
fn settled(store: &Store, st: &Mutex<State>) -> bool {
    let done = on_disk(st, saves::DISK_WAIT * 3);
    let Some((before, now)) = lock(st).became.take() else {
        // Nothing goes along.
        return true;
    };
    if done {
        store.set_became(&before, &now);
    }
    done
}

/// Note for the next starts that an account plays here: `Store::apart`, and with `devices` that an
/// offline start plays as it (`Store::account`, `Store::guest`). That's whoever signed in last in the
/// game, whatever became of the player before. For a start with a token or a ticket it's only the
/// account this device alone signs in as.
fn note_account(store: &Store, devices: bool, st: &Mutex<State>) {
    let (id, guest) = {
        let s = lock(st);
        (s.player_id.clone(), s.is_guest())
    };
    if let (Some(id), Some(false)) = (id, guest) {
        store.set_apart(&[&id], &[]);
        let done = settled(store, st);
        if devices {
            store.set_account(Some(&id));
            if done && store.guest().as_deref() != Some(&id) {
                store.set_guest(&id);
            }
            store.trust(&id);
        }
    }
}

/// The `kept` of a sign-in's answer. Whatever it looks like, the sign-in went through.
fn stays_apart(v: &Value) -> Option<KeptApart> {
    let text = |name: &str| v["kept"][name].as_str().unwrap_or_default().trim();
    let (why, message) = (text("why"), text("message"));
    if why.is_empty() && message.is_empty() {
        return None;
    }
    let message = match message {
        "" => "The player you had here stays a player of its own.",
        said => said,
    };
    Some(KeptApart {
        why: why.into(),
        message: message.into(),
    })
}

/// The one-time ticket the partii launcher passes a game it starts (PARTII_LAUNCH_TICKET).
fn launch_ticket() -> Option<String> {
    std::env::var("PARTII_LAUNCH_TICKET")
        .ok()
        .map(|t| t.trim().to_string())
        .filter(|t| t.starts_with("lt_"))
}

/// Was this game started from the partii launcher? (It signs in by itself;
/// a game may hide its own sign-in screen.)
pub fn started_from_launcher() -> bool {
    launch_ticket().is_some()
}

fn lock(st: &Mutex<State>) -> std::sync::MutexGuard<'_, State> {
    st.lock().unwrap_or_else(|p| p.into_inner())
}

/// The end of the worker: nothing goes to the disk after it.
struct Over(Arc<Mutex<State>>);

impl Drop for Over {
    fn drop(&mut self) {
        lock(&self.0).disk = None;
        runs::of(&self.0).thread_over();
    }
}

/// A game that quits right after a save: the files are done first. A matter of milliseconds, and on a
/// slow disk `saves::QUIT_WAIT` at most.
impl Drop for Account {
    fn drop(&mut self) {
        self.files_done();
        let run = runs::of(&self.st);
        run.let_go();
        if on_disk(&self.st, Duration::ZERO) {
            run.written();
        }
        self.analytics.let_go();
        // (A sign-in in the browser that still waits doesn't keep the worker.)
        let _ = self.jobs.send(Job::LetGo);
    }
}

impl Account {
    /// Wait until what's kept is on the disk, for the end of the game. `end_session` and letting go of
    /// the account share the time: phones end an app that hangs for longer.
    fn files_done(&self) {
        let left = saves::QUIT_WAIT.saturating_sub(lock(&self.st).quit_waited);
        let since = Instant::now();
        if !on_disk(&self.st, left) {
            lock(&self.st).quit_waited += since.elapsed();
        }
    }
    /// Wait until every save and achievement is on this device, `limit` and a minute at most. False: not yet, or it
    /// can't be kept (`take_save_error`). Each is written at once, on a thread of its own, and the
    /// game's end waits for it by itself. This is for a phone, where a game that's put away may be
    /// ended later without a word: save, and then call this when it goes to the background.
    pub fn wait_until_kept(&self, limit: Duration) -> bool {
        on_disk(&self.st, limit.min(Duration::from_secs(60)))
    }

    pub fn start(cfg: AccountConfig) -> Account {
        let st = Arc::new(Mutex::new(State::default()));
        let cache_path = cfg
            .data_dir
            .join(format!("partii-entitlements-{}.json", slot_for(&cfg.game)));
        let achievements_path = cfg
            .data_dir
            .join(format!("partii-achievements-{}.json", slot_for(&cfg.game)));
        let store = Store::new(
            cfg.data_dir
                .join(format!("partii-saves-{}", slot_for(&cfg.game))),
            achievements_path,
        );
        let run = runs::Run::new(store.dir.clone());
        // (Not for long: this is the game's own thread.)
        let one = store.locked(saves::GAME_WAIT);
        let (kept, damaged) = store.load();
        let me = match &cfg.player_token {
            // (A token from before the last sign-in, or a file from the middle of it, may name a guest
            // who is that account now.)
            Some(token) => token_player(token).map(|id| store.became(id)),
            None => Some(
                store
                    .guest()
                    .map_or_else(|| DEVICE.into(), |id| store.became(id)),
            ),
        };
        let who = me.as_deref().filter(|_| cfg.player_token.is_none());
        let doubt = who.filter(|me| store.doubt(me));
        if let Some(me) = doubt {
            store.hold(me, &kept);
        }
        let ours = saves::found(&kept);
        let (wake, woken) = channel::<()>();
        {
            let mut s = lock(&st);
            (s.undecided, s.doubt) = (true, doubt.is_some());
            s.kept = kept;
            s.damaged = damaged;
            s.last_wins = cfg.last_write_wins.iter().cloned().collect();
            s.unlocks = store.queue();
            s.unlocks_known = s.unlocks.iter().map(QueuedAchievement::key).collect();
            if let Some(me) = &me {
                s.saves = store.seen(me);
            }
            s.earner = me;
            s.disk = Some(wake);
            s.ours.clone_from(&ours);
            (s.files, s.run) = (Some(store.clone()), run.clone());
            s.device_guest = Some(session::device_guest(
                &device_id(&cfg.data_dir),
                &cfg.display_name,
            ));
            s.say_damaged();
        }
        drop(one);
        {
            let (store, st, merge) = (store.clone(), st.clone(), cfg.merge);
            let run = run.clone();
            std::thread::Builder::new()
                .name("partii-saves".into())
                .spawn(move || {
                    // (A disk that takes longer than this takes nothing of this one's either.)
                    run.wait_written(Duration::from_secs(10));
                    let me = lock(&st).me().to_string();
                    store.tidy(&me, std::time::SystemTime::now());
                    saves::disk(store, merge, &st, woken, ours);
                    run.thread_over();
                })
                .expect("partii-saves thread");
        }
        // Offline: last week's entitlements still unlock.
        if let Some(c) = std::fs::read_to_string(&cache_path)
            .ok()
            .and_then(|s| serde_json::from_str::<Cached>(&s).ok())
        {
            let me = lock(&st).earner.clone();
            let theirs = match (&c.player, &me) {
                (Some(whose), Some(me)) => store.became(whose.clone()) == *me,
                // One of the two isn't known: only when nobody else played here.
                (whose, me) => {
                    let who = whose.as_ref().or(me.as_ref()).map_or("", String::as_str);
                    !store.may_be_anothers(who)
                }
            };
            if c.until > now_ms() && c.game == cfg.game && theirs {
                lock(&st).owns = Some(c.owns);
            }
        }
        let (edge, key, game) = (cfg.edge.clone(), cfg.key.clone(), cfg.game.clone());
        let (analytics, session) = analytics::Analytics::start(
            analytics::Setup {
                client: Client {
                    base: cfg.edge.clone(),
                    key: cfg.key.clone(),
                    ..Default::default()
                },
                game: cfg.game.clone(),
                data_dir: cfg.data_dir.clone(),
                device: device_id(&cfg.data_dir),
                platform: cfg.platform.clone(),
                version: cfg.version.clone(),
                build: cfg.build.clone(),
                enabled: cfg.analytics,
            },
            st.clone(),
            {
                let store = store.clone();
                move |id| store.became(id)
            },
        );
        let (tx, rx) = channel::<Job>();
        let merge = cfg.merge.is_some();
        let shared = st.clone();
        let (files, cache_file) = (store.clone(), cache_path.clone());
        std::thread::Builder::new()
            .name("partii-account".into())
            .spawn(move || {
                // Once this thread is done, nothing changes any more: the disk's thread ends too.
                let _over = Over(shared.clone());
                // (Not for as long as a dead connection takes: the player waits too.)
                run.wait_over(Duration::from_secs(10));
                let mut c = Client {
                    base: cfg.edge.clone(),
                    key: cfg.key.clone(),
                    player_token: cfg.player_token.clone(),
                    ..Default::default()
                };
                // Sign in (retrying while offline), then the first fetch.
                // What the game asked for meanwhile, for when somebody is signed in.
                let mut later = VecDeque::new();
                let mut tries = 0;
                let mut refused = None;
                let mut ended = None;
                // Who played before this start, when that's over.
                let mut last = None;
                let mut gone = false;
                // This device is the player's: the next start plays as them without a token.
                let mut devices = false;
                loop {
                    if run.has_next() {
                        return;
                    }
                    let stored = c.player_token.is_some();
                    let reply = if stored {
                        call(&c, "playersMe", &[], None)
                    } else {
                        let device = device_id(&cfg.data_dir);
                        let mut ask = session::device_guest(&device, &cfg.display_name);
                        if let (true, Some(old)) = (gone, &cfg.player_token) {
                            // Partii says if this device's account is who that player became.
                            ask["player_token"] = json!(old);
                        }
                        call(&c, "playersGuest", &[], Some(ask))
                    };
                    let (status, v, asked) = (reply.status, reply.body, reply.wait);
                    if run.has_next() {
                        // As if the power had gone: the next one asks who plays here.
                        return;
                    }
                    let problem = match status {
                        _ if v["ok"] == true => {
                            if !stored {
                                c.player_token = token_of(&v);
                            }
                            if c.player_token.is_some() {
                                let id = v["player"]["id"].as_str().filter(|_| !stored);
                                let before = lock(&shared).me().to_string();
                                let along = match ended {
                                    None => stored || goes_on(&before, &store, &v),
                                    Some(_) => stored_goes_on(last.as_deref(), gone, &store, &v),
                                };
                                // Before the files name anybody else.
                                let mut theirs = Vec::from_iter(id);
                                if id.is_some() && along {
                                    theirs.push(&before);
                                }
                                store.mend(&shared, &theirs);
                                if let Some(id) = id {
                                    devices = true;
                                    let account = store.account();
                                    if ended.is_none()
                                        && account.is_some()
                                        && account.as_deref() != Some(id)
                                        && !has_account(&v)
                                    {
                                        // This device played as an account, and was signed out.
                                        ended = Some(PlayerChange::SignInEnded);
                                        last = account;
                                    }
                                    // The device's files, in an order that's right wherever it
                                    // stops: who is apart, what goes along, whose this device is.
                                    let (mut theirs, mut fine) = (vec![], vec![]);
                                    match has_account(&v) {
                                        true => theirs.push(id),
                                        false => fine.push(id),
                                    }
                                    if !before.is_empty() && before != id {
                                        match along {
                                            true => fine.push(&before),
                                            false => theirs.push(&before),
                                        }
                                    }
                                    store.set_apart(&theirs, &fine);
                                }
                                signed_in(&shared, &v, false, !along, &store, cfg.merge);
                                {
                                    let mut s = lock(&shared);
                                    (s.doubt, s.undecided) = (false, false);
                                }
                                if let Some(id) = id {
                                    let done = settled(&store, &shared);
                                    store.set_account(has_account(&v).then_some(id));
                                    // (Else the next start hands on what's still there.)
                                    if done && store.guest().as_deref() != Some(id) {
                                        store.set_guest(id);
                                    }
                                    store.trust(id);
                                }
                                break;
                            }
                            "sign-in refused".to_string()
                        }
                        // The stored sign-in ended: this device's guest, once. What the game
                        // wrote meanwhile was the other player's.
                        401 if stored => {
                            ended = c.player_token.take().map(|t| why_ended(&t, &v));
                            last = cfg.player_token.as_deref().and_then(token_player);
                            last = last.map(|id| store.became(id));
                            gone = session::is_gone(&v);
                            continue;
                        }
                        // Refused, and asking again won't help. 401: the key is missing or revoked.
                        // 403 (banned, …): a stored player stays this player, never a guest.
                        401 | 403 => {
                            refused = Some(refusal(&v));
                            break;
                        }
                        _ => refusal(&v).1,
                    };
                    {
                        let mut s = lock(&shared);
                        s.error = Some(problem);
                        s.offline = true;
                        s.park(TRYING_AGAIN, true);
                    }
                    tries += 1;
                    let until = Instant::now() + pause(tries, 30, asked);
                    while let Some(left) = until.checked_duration_since(Instant::now()) {
                        match rx.recv_timeout(left) {
                            // It's kept, and goes with the others.
                            Ok(Job::Write(_)) => {}
                            // Said at once: no page opens by itself once Partii is back.
                            Ok(job @ Job::Browser(..)) => {
                                let why = lock(&shared).error.clone().unwrap_or_default();
                                refuse(job, &shared, "offline", &why);
                            }
                            Ok(job) => later.push_back(job),
                            Err(RecvTimeoutError::Timeout) => break,
                            // The game let go of the account: what it queued is still sent.
                            Err(RecvTimeoutError::Disconnected) => {
                                run.sleep(left);
                                if run.has_next() {
                                    break;
                                }
                            }
                        }
                    }
                }
                if c.player_token.is_none() {
                    // No sign-in, no Partii: the game plays on, and whatever it asks fails at once.
                    let (code, message) = refused.unwrap_or_default();
                    let why = waiting_words(403, &message);
                    {
                        let mut s = lock(&shared);
                        s.error = Some(message.clone());
                        s.offline = false;
                        // What's saved waits for the player, as with a sign-in.
                        s.park(&why, false);
                    }
                    for job in later.into_iter().chain(rx) {
                        if let Job::Write(slot) = &job {
                            let mut s = lock(&shared);
                            let me = s.me().to_string();
                            s.park(&why, false);
                            // A token that doesn't say whose it is: nobody to keep it for.
                            s.kept.retain(|k| !me.is_empty() || !k.player.is_empty());
                            say(&mut s, slot, Some((code.clone(), message.clone())));
                            s.say_not_kept();
                        } else {
                            refuse(job, &shared, &code, &message);
                        }
                    }
                    return;
                }
                // Who played before this start: the stored token's player, else who signed in just now.
                let before = match ended {
                    Some(_) => last,
                    None => lock(&shared).player_id.clone(),
                };
                // Started from the partii launcher: sign in as its player (this
                // device's guest merges into them). If the ticket is stale or
                // used, the game just stays the guest. `can_switch`: also when the
                // game had somebody else's account, which stays as it is; what's
                // on the device is kept for each player.
                if let Some(ticket) = launch_ticket() {
                    if let Ok(v) = c.json(
                        "playersLogin",
                        &[],
                        Some(json!({ "provider": "launch", "ticket": ticket, "game": cfg.game, "can_switch": true })),
                    ) {
                        if let Some(token) = token_of(&v) {
                            c.player_token = Some(token);
                            let guest =
                                session::Before::live(lock(&shared).player_id.clone(), &store);
                            let merged = guest.along(&v, &shared);
                            devices = guest.devices(&v, merged, devices);
                            signed_in(&shared, &v, merged, false, &store, cfg.merge);
                            lock(&shared).stays_apart = stays_apart(&v);
                            refused = None;
                        }
                    }
                }
                lock(&shared).player_token = c.player_token.clone();
                if lock(&shared).providers.is_none() {
                    if let Ok(v) = json_as(&c, &shared, "playersMe", &[], None) {
                        signed_in(&shared, &v, false, false, &store, cfg.merge);
                    }
                }
                note_account(&store, devices, &shared);
                refresh(&c, &cfg.game, &shared, &cache_path);
                for slot in &cfg.slots {
                    fetch(&c, &cfg.game, &shared, slot);
                }
                {
                    let mut s = lock(&shared);
                    if s.player_id == before {
                        // The same player after all (a guest's old token, renewed).
                    } else if s.is_guest() == Some(false) {
                        s.player_change = Some(PlayerChange::SignedIn);
                    } else {
                        s.player_change = ended;
                    }
                    s.moving = None;
                    s.offline = false;
                    if let Some((_, message)) = &refused {
                        s.error = Some(message.clone());
                    }
                }
                send_kept(&c, &cfg, &shared, Round::SignedIn);
                sync_achievements(&c, &cfg.game, &shared);
                {
                    let mut s = lock(&shared);
                    s.ready = true;
                    s.error = refused.map(|(_, message)| message);
                }
                loop {
                    let job = match next_job(&rx, &mut later, &shared) {
                        Next::Job(job) => job,
                        Next::SendAgain => {
                            send_kept(&c, &cfg, &shared, Round::Timer);
                            if lock(&shared).unlocks_next.is_some() {
                                send_achievements(&c, &cfg.game, &shared);
                            }
                            continue;
                        }
                        Next::Over => break,
                    };
                    if matches!(job, Job::Buy { .. }) && live(&c, &shared).is_err() {
                        refuse(job, &shared, "unauthorized", session::SIGNED_OUT);
                        continue;
                    }
                    match job {
                        Job::Refresh => {
                            session::ask_again(&c, &shared);
                            refresh(&c, &cfg.game, &shared, &cache_path);
                            send_kept(&c, &cfg, &shared, Round::SignedIn);
                            send_achievements(&c, &cfg.game, &shared);
                        }
                        Job::Achievements => send_achievements(&c, &cfg.game, &shared),
                        Job::Items => fetch_items(&c, &cfg.game, &shared),
                        Job::Buy {
                            item,
                            purchase_id,
                            quantity,
                            jobs,
                        } => {
                            // Its own thread: the player may take minutes on the sheet.
                            let c = live(&c, &shared).unwrap_or_else(|_| c.clone());
                            let (game, st) = (cfg.game.clone(), shared.clone());
                            let buyer =
                                session::Before::sure(lock(&shared).player_id.clone(), &store);
                            let device = device_id(&cfg.data_dir);
                            std::thread::spawn(move || {
                                // A buy link buys as this player, whoever the browser is signed in as; an
                                // older edge has none, and the plain address buys as the browser's account.
                                let url =
                                    buy::request_link(&c, &game, &item, &purchase_id, quantity)
                                        .unwrap_or_else(|| {
                                            buy::buy_url(
                                                &buy::store_for(&c.base),
                                                &game,
                                                &item,
                                                &purchase_id,
                                                quantity,
                                            )
                                        });
                                if !buy::open_in_browser(&url) {
                                    lock(&st).buy_url = Some(url);
                                }
                                let until = std::time::Instant::now() + buy::BUY_WAIT;
                                // With the buyer's own token, also when their session is over: a guest who
                                // joined an account on the sheet is told where they went.
                                let status = [("purchase_id", purchase_id.as_str())];
                                let mut asks = c.clone();
                                let mut ask_status = || {
                                    let v = asks.json("playersBuyStatus", &status, None).ok();
                                    let Some(over) = v.clone().filter(session::is_over) else {
                                        return buy::Asked::Got(v);
                                    };
                                    session::note(&asks, &st, over);
                                    match live(&asks, &st) {
                                        Ok(now) => {
                                            asks = now;
                                            buy::Asked::Got(None)
                                        }
                                        Err(_) => buy::Asked::Over,
                                    }
                                };
                                let (status, moved, call_off) =
                                    buy::poll_with(&mut ask_status, until, &std::thread::sleep);
                                let c = asks;
                                if call_off && live(&c, &st).is_ok() {
                                    buy::cancel_buy(&c, &purchase_id, &game, &item);
                                }
                                let mut c = c;
                                // The guest signed in on the sheet to an account it joined: this device's guest
                                // call lands on that account now; carry on as it (saves, entitlements, items).
                                if let Some(to) = moved {
                                    let key_only = Client {
                                        player_token: None,
                                        ..c.clone()
                                    };
                                    if let Ok(v) = key_only.json(
                                        "playersGuest",
                                        &[],
                                        Some(json!({ "device_id": device })),
                                    ) {
                                        if v["player"]["id"].as_str() == Some(to.as_str()) {
                                            if let Some(t) = v["player_token"].as_str() {
                                                c.player_token = Some(t.to_string());
                                                let _ = jobs.send(Job::SignedIn(v.clone(), buyer));
                                            }
                                        }
                                    }
                                }
                                fetch_items(&c, &game, &st);
                                // The game itself: its library copy, owns("full").
                                if item == buy::GAME {
                                    let _ = jobs.send(Job::Refresh);
                                }
                                lock(&st).buys.push(BuyOutcome {
                                    purchase_id,
                                    item,
                                    status,
                                });
                            });
                        }
                        Job::WatchPurchase(until) => {
                            // Its own thread: the wait holds a request open for up to 25 s.
                            let first = {
                                let mut s = lock(&shared);
                                let first = s.watching.is_none();
                                s.watching = Some(s.watching.map_or(until, |w| w.max(until)));
                                first
                            };
                            if first {
                                let (c, game, st, cache) = (
                                    c.clone(),
                                    cfg.game.clone(),
                                    shared.clone(),
                                    cache_path.clone(),
                                );
                                std::thread::spawn(move || watch_purchase(&c, &game, &st, &cache));
                            }
                        }
                        Job::Fetch(slot) => {
                            // (Unless it came with the sign-in.)
                            if !lock(&shared).saves.contains_key(&slot) {
                                fetch(&c, &cfg.game, &shared, &slot);
                            }
                            let done = Some(Instant::now());
                            lock(&shared).fetching.insert(slot, done);
                        }
                        Job::Write(slot) => send_new(&c, &cfg, &shared, &slot),
                        Job::Checkout => {
                            let out = match json_as(
                                &c,
                                &shared,
                                "storeCheckout",
                                &[("game", cfg.game.as_str())],
                                Some(json!({})),
                            ) {
                                Ok(v) if v["ok"] == true => match v["url"].as_str() {
                                    Some(u) => Ok(u.to_string()),
                                    // The fake store (dev) completes at once.
                                    None => {
                                        refresh(&c, &cfg.game, &shared, &cache_path);
                                        Err("completed".into())
                                    }
                                },
                                Ok(v) => Err(v["error"]["message"]
                                    .as_str()
                                    .unwrap_or("checkout failed")
                                    .to_string()),
                                Err(e) => Err(e.message),
                            };
                            lock(&shared).checkout = Some(out);
                        }
                        Job::Login(body) => {
                            // With the guest's token along, the platform links the
                            // identity to it, or merges it into the account.
                            let (with, before) = session::to_sign_in(&c, &shared, &store, false);
                            let out = with.json("playersLogin", &[], Some(body));
                            if run.has_next() {
                                break;
                            }
                            let out = match out {
                                Ok(v) if token_of(&v).is_some() => {
                                    let along = who_signed_in(&before, &v, &store, &shared);
                                    c.player_token = token_of(&v);
                                    lock(&shared).forgotten = None;
                                    let kept = stays_apart(&v).filter(|_| before.is_live());
                                    signed_in(&shared, &v, along, false, &store, cfg.merge);
                                    note_account(&store, true, &shared);
                                    after_login(&c, &cfg, &shared, &cache_path);
                                    sync_achievements(&c, &cfg.game, &shared);
                                    let mut s = lock(&shared);
                                    s.moving = None;
                                    s.player_change = Some(PlayerChange::SignedIn);
                                    s.stays_apart = kept;
                                    Ok(())
                                }
                                Ok(v) => Err(v["error"]["message"]
                                    .as_str()
                                    .unwrap_or("sign-in refused")
                                    .to_string()),
                                Err(e) => Err(e.message),
                            };
                            lock(&shared).login = Some(out);
                        }
                        Job::Receipt(body) => {
                            let out = match json_as(&c, &shared, "playersReceipt", &[], Some(body))
                            {
                                Ok(v) if v["ok"] == true => {
                                    refresh(&c, &cfg.game, &shared, &cache_path);
                                    Ok(())
                                }
                                Ok(v) => Err((
                                    v["error"]["code"].as_str().unwrap_or("refused").to_string(),
                                    v["error"]["message"]
                                        .as_str()
                                        .unwrap_or("the purchase wasn't accepted")
                                        .to_string(),
                                )),
                                Err(e) => Err(("network".to_string(), e.message)),
                            };
                            lock(&shared).receipt = Some(out);
                        }
                        Job::SteamBrowser(jobs) => {
                            // The guest's token goes along, so the guest merges into the Steam account.
                            let (c, before) = session::to_sign_in(&c, &shared, &store, true);
                            match c.json("steamOpenidStart", &[], Some(json!({ "game": cfg.game })))
                            {
                                Ok(v) if v["ok"] == true => {
                                    lock(&shared).browser_url =
                                        v["url"].as_str().map(str::to_string);
                                    let poll = v["poll"].as_str().unwrap_or_default().to_string();
                                    let (pc, ps, back) = (c.clone(), shared.clone(), jobs);
                                    std::thread::spawn(move || {
                                        poll_browser_login(pc, before, poll, ps, back)
                                    });
                                }
                                Ok(v) => {
                                    lock(&shared).login = Some(Err(v["error"]["message"]
                                        .as_str()
                                        .unwrap_or("Steam sign-in refused")
                                        .to_string()))
                                }
                                Err(e) => lock(&shared).login = Some(Err(e.message)),
                            }
                        }
                        Job::Browser(platform, this, jobs) => {
                            let (c, before) = session::to_sign_in(&c, &shared, &store, true);
                            let ask = json!({ "game": cfg.game, "platform": platform });
                            let start = |c: &Client| {
                                c.json("playersBrowserLoginStart", &[], Some(ask.clone()))
                            };
                            let nobody = Client {
                                player_token: None,
                                ..c.clone()
                            };
                            let mut out = start(&c);
                            // Somebody with an account signs in as another: nothing of theirs goes along.
                            if matches!(&out, Ok(v) if v["error"]["code"] == "not_a_guest") {
                                out = start(&nobody);
                            }
                            let why = match out {
                                Ok(v) if v["ok"] == true => {
                                    let mut s = lock(&shared);
                                    if s.browser_try != this {
                                        continue;
                                    }
                                    let text = |name: &str| {
                                        v[name].as_str().unwrap_or_default().to_string()
                                    };
                                    s.browser_url = Some(text("url"));
                                    s.browser_code = Some(BrowserCode {
                                        code: text("code_display"),
                                        verify_url: text("verify_url"),
                                    });
                                    drop(s);
                                    let ps = shared.clone();
                                    std::thread::spawn(move || {
                                        poll_code_login(nobody, before, &v, this, ps, jobs)
                                    });
                                    continue;
                                }
                                Ok(v) => v["error"]["message"]
                                    .as_str()
                                    .unwrap_or("sign-in refused")
                                    .to_string(),
                                Err(e) => e.message,
                            };
                            browser_over(&shared, this, why);
                        }
                        Job::SignedIn(..) if run.is_let_go() => {}
                        Job::LetGo => break,
                        Job::SignedIn(v, before) => {
                            if v["player_token"].as_str().is_none_or(str::is_empty) {
                                lock(&shared).login = Some(Err("sign-in refused".into()));
                                continue;
                            }
                            let along = who_signed_in(&before, &v, &store, &shared);
                            c.player_token = v["player_token"].as_str().map(str::to_string);
                            lock(&shared).forgotten = None;
                            let live = before.is_live() && !lock(&shared).signed_out;
                            let kept = stays_apart(&v).filter(|_| live);
                            signed_in(&shared, &v, along, false, &store, cfg.merge);
                            note_account(&store, true, &shared);
                            after_login(&c, &cfg, &shared, &cache_path);
                            sync_achievements(&c, &cfg.game, &shared);
                            let mut s = lock(&shared);
                            s.moving = None;
                            s.player_change = Some(PlayerChange::SignedIn);
                            s.stays_apart = kept;
                            s.login = Some(Ok(()));
                        }
                    }
                }
            })
            .expect("partii-account thread");
        Account {
            st,
            jobs: tx,
            files,
            cache_file,
            edge,
            key,
            game,
            merge,
            analytics,
            session,
        }
    }

    /// Signed in and the first fetch is done. It stays false while offline, and for good when the
    /// game's key is missing or revoked (`error` says so): never hold the game up on it.
    pub fn ready(&self) -> bool {
        lock(&self.st).ready
    }
    pub fn player_id(&self) -> Option<String> {
        lock(&self.st).player_id.clone()
    }
    /// The player token (None until signed in, and while `signed_out`). It changes after `login`.
    pub fn player_token(&self) -> Option<String> {
        lock(&self.st).player_token.clone()
    }
    /// An API client signed in as this player, for any operation (player
    /// content: `ugcPublish`, `ugcVote`, …). Calls block, so make them off
    /// the frame. None until signed in; ask again after `login`.
    pub fn client(&self) -> Option<partii_client::Client> {
        let token = self.player_token()?;
        Some(Client {
            base: self.edge.clone(),
            key: self.key.clone(),
            player_token: Some(token),
            ..Default::default()
        })
    }
    /// Only a device guest (no email, Steam, … linked)? None until known.
    /// Publishing player content needs a signed-in player.
    /// Also true while `signed_out`.
    pub fn is_guest(&self) -> Option<bool> {
        let s = lock(&self.st);
        if s.signed_out {
            return Some(true);
        }
        s.is_guest()
    }
    /// The player's sign-in ended in the middle of the game (signed out from another device, for
    /// example), and nobody has signed in since. Show it, for example "You've been signed out. Sign
    /// in again to keep your progress.", with a way to sign in (`login`, `steam_browser_login`).
    /// `take_player_change` tells the moment, once.
    ///
    /// The game goes on. `player_id` and `read_save` stay the player's, `is_guest` says true and
    /// `player_token` is None. What it saves and unlocks stays on this device and goes up when the
    /// same player signs in again, here or at a later start; never as anyone else. Nothing is sent
    /// to Partii as them until then.
    pub fn signed_out(&self) -> bool {
        lock(&self.st).signed_out
    }
    /// The providers linked to the player ("device", "steam", "email", …).
    pub fn providers(&self) -> Vec<String> {
        lock(&self.st).providers.clone().unwrap_or_default()
    }
    /// Sign in with a provider; the guest becomes (or merges into) that
    /// account. `fields` are the provider's: Steam `{"ticket": hex}`, email
    /// `{"email", "code"}` (send the code first with `playersEmailStart`
    /// through `client()`), Apple/Google `{"id_token"}`, Discord `{"code"}`.
    /// The outcome arrives via `take_login`; saves and entitlements are
    /// fetched again.
    pub fn login(&self, provider: &str, fields: Value) {
        let mut body = if fields.is_object() {
            fields
        } else {
            json!({})
        };
        body["provider"] = json!(provider);
        if body.get("game").is_none() {
            body["game"] = json!(self.game);
        }
        let mut s = lock(&self.st);
        (s.login, s.stays_apart) = (None, None);
        s.next_browser_try();
        drop(s);
        let _ = self.jobs.send(Job::Login(body));
    }
    pub fn take_login(&self) -> Option<Result<(), String>> {
        lock(&self.st).login.take()
    }
    /// A sign-in that went through, and the player who was here until then stays a player of its
    /// own: why, in words to show. Once; it's there when `take_login` says `Ok` (for a start from the
    /// partii launcher: when `ready` is true). None after most sign-ins; the next one clears it.
    ///
    /// ```no_run
    /// # let acct = partii_account::Account::start(Default::default());
    /// # fn show(_: &str) {}
    /// match acct.take_login() {
    ///     Some(Ok(())) => match acct.take_kept() {
    ///         Some(kept) => show(&kept.message),
    ///         None => show("You're signed in."),
    ///     },
    ///     Some(Err(why)) => show(&why),
    ///     None => {} // not answered yet
    /// }
    /// ```
    pub fn take_kept(&self) -> Option<KeptApart> {
        lock(&self.st).stays_apart.take()
    }
    /// Why the player changed, once, by the time `ready` is true (the newest, if there were more),
    /// and in the middle of a game when their sign-in ends (`signed_out`): so ask each frame.
    /// None at a plain start, as the guest or as the stored player, and while a banned player stays
    /// who they are (`error` says so). A game that stores `player_token` stores each one it gets, and
    /// deletes it only when the player signs out in the game: not after `SignInEnded` or `PlayerGone`,
    /// nor while `player_token` is None. A game's own sign-out (it starts again without a token) is
    /// not told: the game did it.
    pub fn take_player_change(&self) -> Option<PlayerChange> {
        lock(&self.st).player_change.take()
    }
    /// Who this player is by now, as this device knows it: the account a guest joined here, also at an
    /// earlier start, or the guest who took their place. None: nobody else. For what a game keeps on
    /// the device under a player's id: hand it on to the player named here, and to nobody else. It
    /// says so once the saves have been handed on, a moment after the sign-in. It reads a file, so ask
    /// when you need it, not each frame.
    pub fn became(&self, player: &str) -> Option<String> {
        let now = self.files.became(player.to_string());
        (now != player).then_some(now)
    }
    /// Hand the platform a purchase made in a platform store, to verify and
    /// unlock the game on every platform: App Store `("appstore",
    /// {"transaction": "<StoreKit 2 Transaction.id>"})`, Google Play
    /// `("play", {"purchase_token", "product_id"})`. Use it for new
    /// purchases and for restores (each of `Transaction.currentEntitlements`).
    /// The outcome arrives via `take_receipt`; on success `owns` is fetched
    /// again. Errors are (code, message); `claimed_by_another_account` means
    /// the purchase belongs to another signed-in partii account (ask the
    /// player to sign in to it). Finish the StoreKit transaction only after Ok.
    pub fn submit_receipt(&self, store: &str, fields: Value) {
        let mut body = if fields.is_object() {
            fields
        } else {
            json!({})
        };
        body["store"] = json!(store);
        body["game"] = json!(self.game);
        lock(&self.st).receipt = None;
        let _ = self.jobs.send(Job::Receipt(body));
    }
    pub fn take_receipt(&self) -> Option<Result<(), (String, String)>> {
        lock(&self.st).receipt.take()
    }
    /// "Sign in through Steam" in the browser: needs no Steam key, so it
    /// works for every game (and is the fallback when `login("steam", …)`
    /// answers `steam_not_set_up`). Open the URL from `take_browser_url` in
    /// the browser; the outcome arrives via `take_login`.
    pub fn steam_browser_login(&self) {
        let mut s = lock(&self.st);
        (s.login, s.stays_apart) = (None, None);
        s.next_browser_try();
        drop(s);
        let _ = self.jobs.send(Job::SteamBrowser(self.jobs.clone()));
    }
    /// Sign in on Partii's own page in the browser, with whatever the player's account signs in with:
    /// the game never handles an email code or a password. For a game that wasn't started from the
    /// Partii app. `platform`: `"desktop"`, `"ios"`, `"android"` or `"console"`.
    ///
    /// Open the URL from `take_browser_url`, and show `browser_code` while it's there: the page asks
    /// the player to compare it. The outcome arrives via `take_login`: a code works for 10
    /// minutes, and without a connection it may say so a minute later. A guest's progress goes along,
    /// as with `login`.
    pub fn browser_login(&self, platform: &str) {
        let mut s = lock(&self.st);
        (s.login, s.stays_apart) = (None, None);
        let this = s.next_browser_try();
        drop(s);
        let job = Job::Browser(platform.to_string(), this, self.jobs.clone());
        let _ = self.jobs.send(job);
    }
    /// The code to show while a `browser_login` waits for the player. None: none is waiting.
    pub fn browser_code(&self) -> Option<BrowserCode> {
        lock(&self.st).browser_code.clone()
    }
    /// The player closed the sign-in: stop waiting for `browser_login`. `take_login` says nothing
    /// then, unless they had just said yes on the page: that sign-in still counts.
    pub fn cancel_browser_login(&self) {
        lock(&self.st).next_browser_try();
    }
    /// The URL to open for `browser_login` or `steam_browser_login`, once.
    pub fn take_browser_url(&self) -> Option<String> {
        lock(&self.st).browser_url.take()
    }
    /// Does the player own `sku` (e.g. "full")? None while unknown.
    pub fn owns(&self, sku: &str) -> Option<bool> {
        lock(&self.st)
            .owns
            .as_ref()
            .map(|o| o.iter().any(|s| s == sku))
    }
    /// The last sign-in or network problem (cleared once signed in), else why a save or an
    /// achievement of this player waits (cleared once it's stored). A save that's sent again by
    /// itself says "Not saved yet, trying again". While `signed_out` there's always one.
    pub fn error(&self) -> Option<String> {
        let s = lock(&self.st);
        let save = || {
            let why = s.kept_now().map(|k| &k.why).filter(|w| !w.is_empty());
            why.last().cloned()
        };
        // Offline since the start: that the save waits says more to a player than the network's words.
        let offline = !s.ready && s.kept_now().any(|k| k.again);
        s.error
            .clone()
            .filter(|_| !offline)
            .or_else(save)
            .or_else(|| s.unlocks_refused.clone())
            .or_else(|| s.signed_out.then(|| session::SIGNED_OUT.into()))
    }
    /// Ask the platform again (after a purchase in the browser).
    pub fn refresh(&self) {
        let _ = self.jobs.send(Job::Refresh);
    }
    /// Listen for this player buying the game, for `for_` (keep calling while a buy
    /// screen is open). partii answers within about a second of the purchase;
    /// `owns` then turns true and `take_purchased` returns true once.
    pub fn watch_purchase(&self, for_: std::time::Duration) {
        let _ = self
            .jobs
            .send(Job::WatchPurchase(std::time::Instant::now() + for_));
    }
    /// True once after a purchase that `watch_purchase` heard about.
    pub fn take_purchased(&self) -> bool {
        std::mem::take(&mut lock(&self.st).purchased)
    }
    /// Buy one of the game's items (docs/BUYING.md): opens Partii's buy sheet in the browser
    /// (partii.games/buy/<game>/<item>), where the player pays with Pops or a card, and waits for
    /// the edge to say how it ended: `take_buy` returns it once. Returns the purchase id.
    /// The sheet buys as this game's player whatever the browser is signed in as (a buy link,
    /// `playersBuyLink`; an older edge gets the plain address). When no browser could be opened,
    /// `take_buy_url` has the address to show (a moment after the call: the link is asked for first).
    pub fn buy(&self, item: &str) -> String {
        self.buy_with(item, 1)
    }
    /// `buy` for a consumable, `quantity` at once (1-100).
    pub fn buy_with(&self, item: &str, quantity: u32) -> String {
        let pid = buy::new_purchase_id();
        let _ = self.jobs.send(Job::Buy {
            item: item.to_string(),
            purchase_id: pid.clone(),
            quantity: quantity.clamp(1, 100),
            jobs: self.jobs.clone(),
        });
        pid
    }
    /// Buy the game itself (BUY FULL GAME) on Partii's buy sheet: the same library copy the website
    /// sells (Pops 10% off, or a card). `take_buy` reports it (item `"game"`), and `owns("full")` turns
    /// true by itself once it's bought (the entitlements are fetched again).
    pub fn buy_game(&self) -> String {
        self.buy(buy::GAME)
    }
    /// The buy sheet's address, once, when `buy` couldn't open a browser (show it as a link or QR).
    pub fn take_buy_url(&self) -> Option<String> {
        lock(&self.st).buy_url.take()
    }
    /// A buy that ended (bought, cancelled, failed or timed out), once each.
    pub fn take_buy(&self) -> Option<BuyOutcome> {
        let mut s = lock(&self.st);
        if s.buys.is_empty() {
            None
        } else {
            Some(s.buys.remove(0))
        }
    }
    /// How many of an item the player holds (an unlock: 1 when owned); None until fetched
    /// (`refresh_items`; a buy refreshes it when it ends).
    pub fn item_count(&self, item: &str) -> Option<i64> {
        lock(&self.st)
            .items
            .as_ref()
            .map(|m| m.get(item).copied().unwrap_or(0))
    }
    /// Fetch the items the player holds (call once at start for `item_count`).
    pub fn refresh_items(&self) {
        let _ = self.jobs.send(Job::Items);
    }
    /// Start buying the game; the URL to open arrives via `take_checkout`.
    pub fn start_checkout(&self) {
        let _ = self.jobs.send(Job::Checkout);
    }
    pub fn take_checkout(&self) -> Option<Result<String, String>> {
        lock(&self.st).checkout.take()
    }
    /// A slot's JSON text: this player's save that Partii doesn't have yet (`save_waits`), else the
    /// last copy Partii had, also without a connection. None if there is none that this device knows
    /// of, which before `ready` only means that Partii wasn't asked yet.
    ///
    /// So read each slot once `ready` is true, and again whenever `take_save_changed` names it: that
    /// also covers a game that starts to play without waiting for `ready`, or offline.
    ///
    /// ```no_run
    /// # use partii_account::{Account, AccountConfig};
    /// # struct Progress; impl Progress { fn load(_: Option<String>) -> Self { Progress } }
    /// let acct = Account::start(AccountConfig {
    ///     slots: vec!["progress".into()],
    ///     ..AccountConfig::default()
    /// });
    /// let mut progress = Progress::load(None);
    /// let mut read = false;
    /// // Each frame (without a connection `ready` stays false: `error` says so, and the last copy
    /// // on this device is what there is):
    /// if !read && (acct.ready() || acct.error().is_some()) {
    ///     read = true;
    ///     progress = Progress::load(acct.read_save("progress"));
    /// }
    /// while let Some(slot) = acct.take_save_changed() {
    ///     // Something newer is there: take it in (or ask the player), then save on.
    ///     if slot == "progress" { progress = Progress::load(acct.read_save("progress")); }
    /// }
    /// ```
    pub fn read_save(&self, slot: &str) -> Option<String> {
        let (text, fetch) = lock(&self.st).read(slot);
        if fetch {
            let _ = self.jobs.send(Job::Fetch(slot.to_string()));
        }
        text
    }
    /// A slot with something in it that the game hasn't read, once each: read it again
    /// (`read_save`). It names a slot when
    ///
    /// * what the game wrote was stored together with something else (`merge`, `merge_objects`), or
    ///   wasn't stored because another save stayed (`take_save_error` says "conflict" too);
    /// * the game read or wrote it before Partii's was here, and Partii's is another one.
    ///
    /// A game that never asks keeps saving what it has: its writes are then merged with what it
    /// didn't see each time, or don't get stored.
    pub fn take_save_changed(&self) -> Option<String> {
        let mut s = lock(&self.st);
        (!s.changed.is_empty()).then(|| s.changed.remove(0))
    }
    /// Pending or stored? True: what `read_save` gives isn't on the platform yet (being sent, waiting
    /// for a connection, or for the player to sign in again). For a game that wants to say "Only on
    /// this device so far"; `error` says why.
    pub fn save_waits(&self, slot: &str) -> bool {
        let s = lock(&self.st);
        let waits = s.kept_now().any(|k| k.slot == slot);
        waits
    }
    /// The slot's revision as last seen (0 = never written).
    pub fn save_rev(&self, slot: &str) -> i64 {
        lock(&self.st).saves.get(slot).map(|(r, _)| *r).unwrap_or(0)
    }
    /// Queue a write of JSON text (it is stored as parsed JSON) to a slot. True only means that the
    /// kit has it: it doesn't say that Partii does. `save_waits` says whether it's still pending, for
    /// example while `signed_out`; don't show "Saved" before that is false. If it can't be stored,
    /// `take_save_error` says why. If another device saved meanwhile, `AccountConfig::merge` combines both. Without one this write goes over theirs if
    /// it was made from what the game read; if it had to wait, or the game never read the slot,
    /// theirs stays and `take_save_conflict` has this one.
    /// The game may go on saving the slot while you ask the player which of the two to keep.
    ///
    /// So read a slot first (`read_save` has an example). One the game only ever writes, like its
    /// settings, goes into `AccountConfig::last_write_wins`; else its saves stop being stored as soon
    /// as there is one from an earlier start (`take_save_error` and the log say so):
    ///
    /// ```no_run
    /// # use partii_account::{Account, AccountConfig};
    /// let acct = Account::start(AccountConfig {
    ///     last_write_wins: vec!["settings".into()],
    ///     ..AccountConfig::default()
    /// });
    /// acct.write_save("settings", r#"{"volume":7}"#);
    /// ```
    pub fn write_save(&self, slot: &str, contents: &str) -> bool {
        if let Err(e) = serde_json::from_str::<serde::de::IgnoredAny>(contents) {
            let problem = ("bad_json".to_string(), e.to_string());
            say(&mut lock(&self.st), slot, Some(problem));
            return true;
        }
        // Kept first, so it's there whatever happens to the sending.
        lock(&self.st).write(self.merge, slot, contents);
        self.jobs.send(Job::Write(slot.to_string())).is_ok()
    }
    /// Writes the platform hasn't stored yet: not answered, or waiting on this device (one per
    /// slot, the newest). It stays above 0 while there's no connection, while Partii is down, and
    /// while this player's saves are refused; `error` says why.
    ///
    /// Before quitting, give the last save a moment, but never wait without a limit. What isn't
    /// sent by then is on this device and goes out the next time the game runs:
    ///
    /// ```no_run
    /// # let acct = partii_account::Account::start(Default::default());
    /// let limit = std::time::Instant::now() + std::time::Duration::from_secs(2);
    /// while acct.pending_writes() > 0 && std::time::Instant::now() < limit {
    ///     std::thread::sleep(std::time::Duration::from_millis(20));
    /// }
    /// ```
    pub fn pending_writes(&self) -> usize {
        lock(&self.st).kept_now().count()
    }
    /// A write that wasn't stored, once each (the newest per slot; a later write of
    /// the slot that is stored clears it). These wait on this device, and a newer write of the
    /// slot takes their place:
    ///
    /// * No answer, or Partii was down or busy ("network", "unexpected", "internal",
    ///   "rate_limited", …): sent again by itself, with growing pauses, also after a restart.
    /// * Refused because of who's signed in (HTTP 401 or 403: signed out, banned, an account
    ///   needed), or "player_changed": sent when the same player is signed in again, never as
    ///   anyone else.
    ///
    /// If another device saved meanwhile, your `merge` combines both; without one the other
    /// device's stays, this says "conflict", and `take_save_conflict` has yours.
    ///
    /// "too_slow": it ran out of time again and again, too much for this connection. It waits for the
    /// next start, sign-in or `refresh`.
    ///
    /// About this device: "not_kept" (it can't be written here, a full disk, and Partii doesn't have
    /// it either: don't let the player quit without a word) and "damaged" (one that waited can't be
    /// read any more).
    ///
    /// What Partii says can never be stored ("bad_request": over 2 MB or a bad slot name,
    /// "server_writes", "not_found") and "bad_json" isn't sent again.
    pub fn take_save_error(&self) -> Option<SaveError> {
        let mut s = lock(&self.st);
        (!s.save_errors.is_empty()).then(|| s.save_errors.remove(0))
    }
    /// A save of this device that lost to another one of the same slot, for a game without a `merge`:
    /// the other one stayed (`read_save`), and this is yours, once per run. It's kept on this
    /// device, the newest per slot, whatever else the game saves there meanwhile, until the player
    /// chose: write yours back as it is, or say that you're done with it (`save_conflict_done`).
    /// Closed before that, the game gets it again the next time.
    ///
    /// Ask openly, for example "There's a save from this device. Is it yours?": where several people
    /// play, it may be somebody else's. A game that never calls this shows it to nobody, and it stays
    /// on the device.
    ///
    /// ```no_run
    /// # let acct = partii_account::Account::start(Default::default());
    /// # let the_player_wants_this_devices = true;
    /// if let Some(mine) = acct.take_save_conflict() {
    ///     if the_player_wants_this_devices {
    ///         acct.write_save(&mine.slot, &mine.contents);
    ///     } else {
    ///         acct.save_conflict_done(&mine.slot);
    ///     }
    /// }
    /// ```
    pub fn take_save_conflict(&self) -> Option<SaveConflict> {
        let mut s = lock(&self.st);
        if !s.ready {
            return None;
        }
        let k = s.take_conflict()?;
        Some(SaveConflict {
            slot: k.slot,
            contents: k.data,
            written_at: k.at,
        })
    }

    /// The game has what it needs of `take_save_conflict`'s save (the player chose the other one, or
    /// the game combined both): it goes from this device. Without this call the game gets it again
    /// at its next start.
    pub fn save_conflict_done(&self, slot: &str) {
        lock(&self.st).conflict_done(slot);
    }

    /// Remove what this device keeps of the player who plays now: the copy of their saves, saves
    /// and achievements Partii doesn't have yet (check `pending_writes` first), what they own. For
    /// a sign-out on a device that others use. What's on Partii stays. Then drop the account and
    /// start it again without the token; until someone signs in, this one keeps nothing on the
    /// device.
    pub fn forget_player(&self) {
        let (me, all, others) = {
            let mut s = lock(&self.st);
            let me = s.me().to_string();
            let mut all = std::mem::take(&mut s.was);
            all.push(me.clone());
            s.forgotten = Some(me.clone());
            s.kept.retain(|k| k.player != me);
            s.saves.clear();
            s.given.clear();
            s.asked.clear();
            s.changed.clear();
            s.save_errors.clear();
            s.stays_apart = None;
            s.achieved.clear();
            s.owns = None;
            s.unlocks.retain(|a| a.player.as_deref() != Some(&me));
            (me, all, s.unlocks.clone())
        };
        self.files.forget(&me, &others);
        self.analytics.forget(&all);
        let _ = std::fs::remove_file(&self.cache_file);
    }

    /// Record an event: a name like "level_complete" ([a-z][a-z0-9_.]*)
    /// and flat props (strings up to 200 chars, numbers, bools). Queued and
    /// sent in batches; nothing happens with analytics off. An event belongs to whoever was playing
    /// when it happened; if somebody else plays when it's sent, it goes out without a player.
    pub fn track(&self, name: &str, props: Value) {
        let whose = lock(&self.st).whose_event();
        self.analytics.track(whose, &self.session, name, props);
    }
    /// Report a bug: kind "panic", "error" or "warning", a message, an
    /// optional backtrace, and flat context (screen, mode, mission, …).
    /// Reports of the same bug group together on the dashboard. Sent at once.
    pub fn report_error(&self, kind: &str, message: &str, backtrace: Option<&str>, context: Value) {
        let whose = lock(&self.st).whose_event();
        self.analytics
            .report_error(whose, &self.session, kind, message, backtrace, context);
    }
    /// The player's "share anonymous stats" switch. Off drops what's queued.
    pub fn set_analytics(&self, on: bool) {
        self.analytics.set_enabled(on);
    }
    /// Full game (true) or demo (false), for the dashboard's filter.
    pub fn set_owned(&self, owned: bool) {
        self.analytics.set_owned(owned);
    }
    /// This launch's session id (events and error reports carry it).
    pub fn session_id(&self) -> &str {
        &self.session
    }
    /// Unlock an achievement (its id from `partii achievements set`). Safe to
    /// call every time it's earned: it's sent once, queued on disk while
    /// offline, and `achieved` is true at once. It stays the player's who earned
    /// it: if someone else signs in first, it waits until they are back.
    pub fn unlock_achievement(&self, id: &str) {
        self.queue_achievement(id, None);
    }
    /// Progress toward an achievement with a goal (steps so far, e.g. rounds
    /// won); it unlocks when progress reaches the goal. Progress only goes up.
    pub fn achievement_progress(&self, id: &str, progress: u64) {
        self.queue_achievement(id, Some(progress));
    }
    fn queue_achievement(&self, id: &str, progress: Option<u64>) {
        {
            let mut s = lock(&self.st);
            if s.achieved.contains(id) {
                return;
            }
            if progress.is_none() {
                s.achieved.insert(id.to_string());
            }
            let player = s.whose();
            s.unlocks.retain(|a| {
                !(a.id == id && a.player == player && progress.is_some() && a.progress.is_some())
            });
            let a = QueuedAchievement {
                id: id.to_string(),
                progress,
                at: now_ms(),
                player,
            };
            s.unlocks_known.insert(a.key());
            s.unlocks.push(a);
            s.queue_changed();
        }
        let _ = self.jobs.send(Job::Achievements);
    }
    /// Unlocked (as partii has it, or unlocked on this device and queued).
    pub fn achieved(&self, id: &str) -> bool {
        lock(&self.st).achieved.contains(id)
    }
    /// Achievements partii just confirmed as newly unlocked, once each:
    /// show a toast for them.
    pub fn take_unlocked(&self) -> Vec<String> {
        std::mem::take(&mut lock(&self.st).newly)
    }
    /// An achievement that can never be stored (the game has none with this id, …), once each.
    /// It isn't sent again.
    pub fn take_achievement_error(&self) -> Option<AchievementError> {
        let mut s = lock(&self.st);
        (!s.achievement_errors.is_empty()).then(|| s.achievement_errors.remove(0))
    }

    /// On quit: waits until the last save is on this device (milliseconds, on a slow disk 2 seconds at
    /// most; dropping the `Account` does too), records session_end {secs} and sends what's queued,
    /// waiting up to `wait`. True when everything went; the rest is sent next launch.
    pub fn end_session(&self, wait: std::time::Duration) -> bool {
        self.files_done();
        let whose = lock(&self.st).whose_event();
        self.analytics.end_session(whose, &self.session, wait)
    }
}

fn read_queue(path: &Path) -> Vec<QueuedAchievement> {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default()
}

/// Send this player's queued achievements in order. Answered ones leave the queue, an id the
/// game doesn't define too (it won't start working by retrying). A network failure keeps the rest
/// for later, by the same growing pauses as a save (`unlocks_next`); a refusal because of who's
/// signed in, until they sign in again or something else is sent.
fn send_achievements(c: &Client, game: &str, st: &Mutex<State>) {
    let early = lock(st).unlocks_next.is_some_and(|t| t > Instant::now());
    if early {
        return;
    }
    if c.player_token.is_none() {
        lock(st).unlocks_next = None;
        return;
    }
    loop {
        let next = {
            let s = lock(st);
            let mut q = s.unlocks.iter();
            q.find(|a| a.player.is_some() && a.player == s.player_id)
                .cloned()
        };
        let Some(a) = next else {
            lock(st).unlocks_next = None;
            return;
        };
        let mut body = json!({ "at": a.at });
        if let Some(p) = a.progress {
            body["progress"] = json!(p);
        }
        let reply = ask(
            c,
            st,
            "achievementsUnlock",
            &[("game", game), ("achievement", a.id.as_str())],
            Some(body),
        );
        // No verdict of Partii's: later.
        if reply.unsure() || (reply.body["ok"] != true && saves::code_of(&reply).is_none()) {
            let mut s = lock(st);
            s.unlocks_refused = Some(TRYING_AGAIN.into());
            s.unlocks_tries += 1;
            s.unlocks_next = Some(Instant::now() + pause(s.unlocks_tries, 120, reply.wait));
            return;
        }
        let (status, v) = (reply.status, reply.body);
        let ok = v["ok"] == true;
        let (code, message) = refusal(&v);
        let mut s = lock(st);
        (s.unlocks_tries, s.unlocks_next) = (0, None);
        if !ok && waits(status, &code) {
            s.unlocks_refused = Some(waiting_words(status, &message));
            return;
        }
        s.unlocks_refused = None;
        if v["unlocked"] == true {
            s.achieved.insert(a.id.clone());
        }
        if v["newly"] == true {
            s.newly.push(a.id.clone());
        }
        if !ok {
            s.achievement_errors.push(AchievementError {
                id: a.id.clone(),
                code,
                message,
            });
        }
        // The game may have queued more meanwhile: drop just the one sent.
        let at = |d: &QueuedAchievement| d.key() == a.key() && d.player == a.player;
        if let Some(i) = s.unlocks.iter().position(at) {
            s.unlocks.remove(i);
        }
        s.queue_changed();
    }
}

/// After sign-in: send what's queued, then learn what's already unlocked.
fn sync_achievements(c: &Client, game: &str, st: &Mutex<State>) {
    send_achievements(c, game, st);
    if let Ok(v) = json_as(c, st, "playersAchievements", &[("game", game)], None) {
        if let Some(list) = v["achievements"].as_array() {
            let mut s = lock(st);
            for a in list {
                if a["unlocked_at"].is_number() {
                    if let Some(id) = a["id"].as_str() {
                        s.achieved.insert(id.to_string());
                    }
                }
            }
        }
    }
}

/// After signing in to an account: a merge can change what the player owns and has saved. What
/// waited for this player is sent.
fn after_login(c: &Client, cfg: &AccountConfig, st: &Mutex<State>, cache: &Path) {
    refresh(c, &cfg.game, st, cache);
    let slots: Vec<String> = lock(st)
        .saves
        .keys()
        .cloned()
        .chain(cfg.slots.iter().cloned())
        .collect();
    for slot in slots {
        fetch(c, &cfg.game, st, &slot);
    }
    send_kept(c, cfg, st, Round::SignedIn);
}

/// Poll a browser sign-in (every 2 s, up to its 30 minutes) on its own thread,
/// so queued saves keep flowing meanwhile.
fn poll_browser_login(
    c: Client,
    before: session::Before,
    poll: String,
    st: Arc<Mutex<State>>,
    jobs: Sender<Job>,
) {
    let until = std::time::Instant::now() + std::time::Duration::from_secs(31 * 60);
    while std::time::Instant::now() < until {
        std::thread::sleep(std::time::Duration::from_secs(2));
        let Ok(v) = c.json("steamOpenidPoll", &[], Some(json!({ "poll": poll }))) else {
            continue;
        };
        match v["status"].as_str() {
            Some("pending") => continue,
            Some("done") => {
                lock(&st).browser_url = None;
                if v["player_token"].is_string() {
                    let _ = jobs.send(Job::SignedIn(v, before));
                }
                return;
            }
            _ => break,
        }
    }
    let mut s = lock(&st);
    s.browser_url = None;
    s.login = Some(Err("Steam sign-in wasn't finished in time".into()));
}

/// A `browser_login` that didn't sign anybody in: why, unless it doesn't count any more.
fn browser_over(st: &Mutex<State>, this: u64, why: String) {
    let mut s = lock(st);
    if s.browser_try == this {
        s.next_browser_try();
        s.login = Some(Err(why));
    }
}

/// Wait for the player's yes on Partii's page, as often as Partii says, on a thread of its own.
fn poll_code_login(
    c: Client,
    before: session::Before,
    started: &Value,
    this: u64,
    st: Arc<Mutex<State>>,
    jobs: Sender<Job>,
) {
    let every = |v: &Value| v["interval_s"].as_f64().map(|s| s.clamp(0.0, 60.0));
    let poll = started["poll_token"].as_str().unwrap_or_default();
    let mut wait = every(started).unwrap_or(5.0);
    let lasts = started["expires_in"].as_f64().unwrap_or(600.0);
    // (A yes in the last second is still there a little later.)
    let until = Instant::now() + Duration::from_secs_f64(lasts.clamp(0.0, 3600.0) + 60.0);
    while Instant::now() < until {
        std::thread::sleep(Duration::from_secs_f64(wait));
        if lock(&st).browser_try != this {
            return;
        }
        let ask = json!({ "poll_token": poll });
        let Ok(v) = c.json("playersBrowserLoginPoll", &[], Some(ask)) else {
            continue;
        };
        match v["status"].as_str() {
            Some("pending") => wait = every(&v).unwrap_or(wait),
            Some("approved") => {
                let mut s = lock(&st);
                // Partii gives it out once, and the guest is part of the account by now. Only if
                // somebody else signed in here in this very moment, they stay.
                if s.browser_try == this || before.still_plays(&s) {
                    if s.browser_try == this {
                        s.next_browser_try();
                    }
                    drop(s);
                    let _ = jobs.send(Job::SignedIn(v, before));
                }
                return;
            }
            Some("denied") => {
                let why = v["message"].as_str().unwrap_or("The sign-in was refused.");
                return browser_over(&st, this, why.into());
            }
            Some(_) => break,
            // Too soon, or Partii is busy.
            None => wait = every(&v["error"]).unwrap_or(wait),
        }
    }
    browser_over(
        &st,
        this,
        "The sign-in wasn't finished in time. Try again.".into(),
    );
}

fn fetch(c: &Client, game: &str, st: &Mutex<State>, slot: &str) {
    if let Ok(v) = json_as(c, st, "savesGet", &[("game", game), ("slot", slot)], None) {
        if v["ok"] == true {
            let rev = v["save"]["rev"].as_i64().unwrap_or(0);
            let text = serde_json::to_string(&v["save"]["data"]).unwrap_or_default();
            lock(st).saw(slot, rev, text);
        } else if v["error"]["code"] == "not_found" {
            // This player has nothing in the slot, whatever was shown before.
            lock(st).saw(slot, 0, "null".into());
        }
    }
}

/// Hold playersEntitlementsWait open until the game is owned or the watch ends.
fn watch_purchase(c: &Client, game: &str, st: &Mutex<State>, cache: &Path) {
    let whose = lock(st).me().to_string();
    loop {
        let let_go = runs::of(st).is_let_go();
        let until = lock(st).watching.filter(|_| !let_go);
        let Some(until) = until.filter(|u| *u > std::time::Instant::now()) else {
            break;
        };
        let secs = until
            .saturating_duration_since(std::time::Instant::now())
            .as_secs()
            .clamp(1, 25)
            .to_string();
        match json_as(
            c,
            st,
            "playersEntitlementsWait",
            &[("game", game), ("timeout", secs.as_str())],
            None,
        ) {
            Ok(v) if v["owned"] == true => {
                refresh_of(&whose, c, game, st, cache);
                lock(st).purchased = true;
                break;
            }
            Ok(v) if v["ok"] == true => {}
            // Signed out: it's over until somebody asks again.
            Ok(v) if session::is_over(&v) => break,
            // Offline or refused: wait a little before asking again.
            _ => std::thread::sleep(std::time::Duration::from_secs(3)),
        }
    }
    lock(st).watching = None;
}

fn refresh(c: &Client, game: &str, st: &Mutex<State>, cache: &Path) {
    let whose = lock(st).me().to_string();
    refresh_of(&whose, c, game, st, cache);
}

/// `whose`: who `c` plays as.
fn refresh_of(whose: &str, c: &Client, game: &str, st: &Mutex<State>, cache: &Path) {
    let Ok(v) = json_as(c, st, "playersEntitlements", &[("game", game)], None) else {
        return;
    };
    if v["ok"] != true {
        return;
    }
    let owns: Vec<String> = v["entitlements"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|e| e["game"] == game)
        .filter_map(|e| e["sku"].as_str().map(str::to_string))
        .collect();
    {
        let mut s = lock(st);
        if s.me() != whose {
            // Somebody else signed in meanwhile.
            return;
        }
        s.owns = Some(owns.clone());
        if s.forgotten.is_some() {
            return;
        }
    }
    if runs::of(st).has_next() {
        return;
    }
    let cached = Cached {
        game: game.into(),
        player: (!whose.is_empty()).then(|| whose.into()),
        owns,
        signed: v["signed"].as_str().unwrap_or("").to_string(),
        until: now_ms() + WEEK_MS,
    };
    if let Ok(s) = serde_json::to_string(&cached) {
        let _ = std::fs::write(cache, s);
    }
}

/// A job asked of an account that can't sign in: its answer, at once.
fn refuse(job: Job, st: &Mutex<State>, code: &str, message: &str) {
    let (code, message) = (code.to_string(), message.to_string());
    match job {
        Job::Login(_) | Job::SteamBrowser(_) => lock(st).login = Some(Err(message)),
        Job::Browser(_, this, _) => browser_over(st, this, message),
        Job::Checkout => lock(st).checkout = Some(Err(message)),
        Job::Receipt(_) => lock(st).receipt = Some(Err((code, message))),
        Job::Buy {
            item, purchase_id, ..
        } => lock(st).buys.push(BuyOutcome {
            purchase_id,
            item,
            status: BuyStatus::Failed(message),
        }),
        Job::Write(_)
        | Job::Fetch(_)
        | Job::Refresh
        | Job::SignedIn(..)
        | Job::Achievements
        | Job::WatchPurchase(_)
        | Job::LetGo
        | Job::Items => {}
    }
}

/// What `take_save_error` says of this slot from here on.
fn say(s: &mut State, slot: &str, problem: Option<(String, String)>) {
    s.save_errors.retain(|e| e.slot != slot);
    if let Some((code, message)) = problem {
        s.save_errors.push(SaveError {
            slot: slot.to_string(),
            code,
            message,
        });
    }
}

enum Next {
    Job(Job),
    /// A save or an achievement that couldn't be sent is due again.
    SendAgain,
    Over,
}

/// The game's next job, or the time to send a waiting save again.
fn next_job(rx: &Receiver<Job>, later: &mut VecDeque<Job>, st: &Mutex<State>) -> Next {
    if let Some(job) = later.pop_front() {
        return Next::Job(job);
    }
    if runs::of(st).is_let_go() {
        // What was asked before that, and no more.
        return rx.try_recv().map_or(Next::Over, Next::Job);
    }
    let next = {
        let s = lock(st);
        let again = s.kept_now().filter(|k| k.again);
        let saves = again.map(|k| k.next.unwrap_or_else(Instant::now));
        saves.chain(s.unlocks_next).min()
    };
    let got = match next {
        Some(t) => rx.recv_timeout(t.saturating_duration_since(Instant::now())),
        None => rx.recv().map_err(|_| RecvTimeoutError::Disconnected),
    };
    match got {
        Ok(job) => Next::Job(job),
        Err(RecvTimeoutError::Timeout) => Next::SendAgain,
        Err(RecvTimeoutError::Disconnected) => Next::Over,
    }
}

/// A merge that unions two JSON objects, for saves that are maps of independent entries. Where both
/// have a key, this device's wins; but Partii's wins over a save that had to wait here (no
/// connection, signed out) or that was written without reading what was there: that one is older, or
/// knew less. For numbers that only go up (a level, coins), write your own that keeps the higher one.
pub fn merge_objects(_slot: &str, mine: &str, theirs: &str) -> Option<String> {
    let (Ok(Value::Object(m)), Ok(Value::Object(mut t))) = (
        serde_json::from_str::<Value>(mine),
        serde_json::from_str::<Value>(theirs),
    ) else {
        return None;
    };
    let theirs_win = saves::merging_a_waited_save();
    for (k, v) in m {
        if !theirs_win || !t.contains_key(&k) {
            t.insert(k, v);
        }
    }
    serde_json::to_string(&Value::Object(t)).ok()
}

/// The items the player holds in this game (playersItems), into `items`.
fn fetch_items(c: &Client, game: &str, st: &Arc<Mutex<State>>) {
    if let Ok(v) = json_as(c, st, "playersItems", &[("game", game)], None) {
        let mut m = HashMap::new();
        for i in v["items"].as_array().into_iter().flatten() {
            if i["game"].as_str().is_none_or(|g| g == game) {
                if let Some(id) = i["item"].as_str() {
                    m.insert(id.to_string(), i["count"].as_i64().unwrap_or(0));
                }
            }
        }
        lock(st).items = Some(m);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What waits in the files of the game "g", as the next start finds it.
    fn kept_on_disk(dir: &Path) -> Vec<KeptSave> {
        files_of(dir).load().0
    }

    fn files_of(dir: &Path) -> Store {
        let queue = dir.join("partii-achievements-g.json");
        Store::new(dir.join("partii-saves-g"), queue)
    }

    #[test]
    fn files_map_to_slots() {
        assert_eq!(slot_for("tankii/campaign-saves.json"), "campaign-saves");
        assert_eq!(slot_for("my save!.json"), "my-save-");
    }

    #[test]
    fn device_id_is_made_once() {
        let dir = std::env::temp_dir().join(format!("partii-account-test-{}", now_ms()));
        let a = device_id(&dir);
        assert!(a.len() >= 16);
        assert_eq!(device_id(&dir), a);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn racing_first_launches_agree_on_one_device_id() {
        let dir = std::env::temp_dir().join(format!("partii-account-race-{}", now_ms()));
        let ids: Vec<String> = (0..8)
            .map(|_| {
                let d = dir.clone();
                std::thread::spawn(move || device_id(&d))
            })
            .collect::<Vec<_>>()
            .into_iter()
            .map(|h| h.join().unwrap())
            .collect();
        assert!(ids.iter().all(|i| i == &ids[0]), "{ids:?}");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// The panic hook is process-wide: tests that set it take turns.
    static HOOK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// A panic through the hook is reported with its raw frames (module +
    /// offset) and build ids, for a stripped build to be symbolized offline.
    #[test]
    fn a_panic_report_carries_raw_frames() {
        let _hook = HOOK.lock().unwrap_or_else(|p| p.into_inner());
        #[inline(never)]
        fn panics_here() {
            panic!("raw frames test panic");
        }
        let dir = std::env::temp_dir().join(format!("partii-account-panic-{}", now_ms()));
        install_panic_hook(dir.clone());
        let _ = std::panic::catch_unwind(panics_here);
        let _ = std::panic::take_hook();
        let written: Vec<Value> =
            serde_json::from_str(&std::fs::read_to_string(dir.join("partii-panic.json")).unwrap())
                .unwrap();
        let entry = written
            .iter()
            .find(|p| p["message"] == "raw frames test panic")
            .expect("the hook wrote it");
        let native = cfg!(any(
            all(
                any(target_os = "linux", target_os = "android"),
                target_pointer_width = "64",
                not(target_arch = "arm")
            ),
            target_os = "macos",
            target_os = "ios",
            windows
        ));
        if native {
            let frames = entry["frames"].as_array().expect("frames");
            assert!(frames.len() >= 3 && frames.len() <= 96, "{entry}");
            let me = std::env::current_exe()
                .unwrap()
                .file_name()
                .unwrap()
                .to_string_lossy()
                .into_owned();
            assert_eq!(entry["main"], json!(me), "{entry}");
            assert!(
                frames.iter().filter(|f| f["module"] == json!(me)).count() >= 2,
                "{entry}"
            );
            assert!(
                entry["modules"]
                    .as_array()
                    .is_some_and(|m| !m.is_empty() && m.len() <= 24),
                "{entry}"
            );
        } else {
            assert!(entry.get("frames").is_none(), "{entry}");
        }
        // The next launch (offline here) queues the report with them.
        let a = Account::start(AccountConfig {
            edge: "http://127.0.0.1:9".into(),
            key: Some("pk_x".into()),
            game: "panicframes".into(),
            data_dir: dir.clone(),
            version: "1.0.0".into(),
            ..AccountConfig::default()
        });
        assert!(!a.end_session(std::time::Duration::from_secs(5)));
        let kept: Value = serde_json::from_str(
            &std::fs::read_to_string(dir.join("partii-analytics-panicframes.json")).unwrap(),
        )
        .unwrap();
        let e = kept["errors"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["message"] == "raw frames test panic")
            .expect("queued")
            .clone();
        assert_eq!(e["kind"], "panic");
        for k in ["frames", "modules", "build_id", "main", "arch"] {
            assert_eq!(e.get(k), entry.get(k), "{k}: {e}");
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A track build's panic carries its track (read at hook install) into the
    /// report's context; a production build's has none, not a null.
    #[test]
    fn a_panic_report_carries_the_track() {
        let _hook = HOOK.lock().unwrap_or_else(|p| p.into_inner());
        assert_eq!(
            analytics::track_of(Some("playtest-dec".into())).as_deref(),
            Some("playtest-dec")
        );
        for bad in ["", "Dev", "a b", "x".repeat(33).as_str()] {
            assert_eq!(analytics::track_of(Some(bad.into())), None, "{bad:?}");
        }
        assert_eq!(analytics::track_of(None), None);

        let dir = std::env::temp_dir().join(format!("partii-account-track-{}", now_ms()));
        analytics::install_hook(dir.clone(), Some("playtest".into()));
        let _ = std::panic::catch_unwind(|| panic!("track test panic"));
        let _ = std::panic::take_hook();
        analytics::install_hook(dir.clone(), None);
        let _ = std::panic::catch_unwind(|| panic!("no track test panic"));
        let _ = std::panic::take_hook();
        let written: Vec<Value> =
            serde_json::from_str(&std::fs::read_to_string(dir.join("partii-panic.json")).unwrap())
                .unwrap();
        let entry = |m: &str| written.iter().find(|p| p["message"] == m).expect(m).clone();
        assert_eq!(entry("track test panic")["track"], "playtest");
        assert!(entry("no track test panic").get("track").is_none());

        // The next launch (offline here) queues both, the track in context.
        let a = Account::start(AccountConfig {
            edge: "http://127.0.0.1:9".into(),
            key: Some("pk_x".into()),
            game: "panictrack".into(),
            data_dir: dir.clone(),
            version: "1.0.0".into(),
            ..AccountConfig::default()
        });
        assert!(!a.end_session(std::time::Duration::from_secs(5)));
        let kept: Value = serde_json::from_str(
            &std::fs::read_to_string(dir.join("partii-analytics-panictrack.json")).unwrap(),
        )
        .unwrap();
        let queued = |m: &str| {
            kept["errors"]
                .as_array()
                .unwrap()
                .iter()
                .find(|e| e["message"] == m)
                .expect(m)
                .clone()
        };
        let with = queued("track test panic");
        assert_eq!(with["context"]["track"], "playtest", "{with}");
        let without = queued("no track test panic");
        assert!(without["context"].get("track").is_none(), "{without}");
        assert!(without["context"].get("thread").is_some(), "{without}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn analytics_wait_on_disk_while_offline() {
        let dir = std::env::temp_dir().join(format!("partii-account-offline-{}", now_ms()));
        // Nothing listens on port 9: every send fails like a dead network.
        let cfg = AccountConfig {
            edge: "http://127.0.0.1:9".into(),
            key: Some("pk_x".into()),
            game: "offline".into(),
            data_dir: dir.clone(),
            version: "1.0.0".into(),
            ..AccountConfig::default()
        };
        let a = Account::start(cfg.clone());
        a.track("level_complete", json!({ "mission": 1 }));
        a.report_error("error", "boom", None, json!({ "screen": "menu" }));
        assert!(!a.end_session(std::time::Duration::from_secs(5)));
        let kept: Value = serde_json::from_str(
            &std::fs::read_to_string(dir.join("partii-analytics-offline.json")).unwrap(),
        )
        .unwrap();
        let names: Vec<&str> = kept["events"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, ["session_start", "level_complete", "session_end"]);
        assert_eq!(kept["errors"][0]["message"], "boom");
        assert_eq!(kept["events"][1]["session"], json!(a.session_id()));
        // The player turns stats off: the next launch drops what waited.
        let b = Account::start(AccountConfig {
            analytics: false,
            ..cfg
        });
        b.track("x", json!({}));
        assert!(b.end_session(std::time::Duration::from_millis(500)));
        assert!(!dir.join("partii-analytics-offline.json").exists());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn achievements_queue_on_disk_while_offline() {
        let dir = std::env::temp_dir().join(format!("partii-account-ach-{}", now_ms()));
        std::fs::create_dir_all(&dir).unwrap();
        let cfg = AccountConfig {
            edge: "http://127.0.0.1:9".into(),
            key: Some("pk_x".into()),
            game: "offline".into(),
            data_dir: dir.clone(),
            analytics: false,
            ..AccountConfig::default()
        };
        let a = Account::start(cfg);
        a.unlock_achievement("first_win");
        a.unlock_achievement("first_win");
        a.achievement_progress("hundred", 10);
        a.achievement_progress("hundred", 25);
        assert!(a.achieved("first_win"));
        assert!(!a.achieved("hundred"));
        a.files_done();
        let q: Vec<QueuedAchievement> = serde_json::from_str(
            &std::fs::read_to_string(dir.join("partii-achievements-offline.json")).unwrap(),
        )
        .unwrap();
        // One unlock (not two), and only the latest progress.
        assert_eq!(
            q.iter()
                .map(|x| (x.id.as_str(), x.progress))
                .collect::<Vec<_>>(),
            [("first_win", None), ("hundred", Some(25))]
        );
        assert!(a.take_unlocked().is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A tiny stand-in for partii: every call answers ok; the purchase wait says
    /// "owned" on its second call, and entitlements list the game from then on.
    fn fake_partii() -> String {
        use std::io::{BufRead, BufReader, Write};
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = format!("http://{}", l.local_addr().unwrap());
        std::thread::spawn(move || {
            let mut waits = 0;
            for s in l.incoming().flatten() {
                let mut r = BufReader::new(s.try_clone().unwrap());
                let mut line = String::new();
                let _ = r.read_line(&mut line);
                let mut len = 0;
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
                let _ = std::io::Read::read_exact(&mut r, &mut body);
                let path = line.split(' ').nth(1).unwrap_or("");
                let owned = waits >= 2;
                let reply = if path.starts_with("/v1/players/me/entitlements/wait") {
                    waits += 1;
                    json!({ "ok": true, "owned": waits >= 2, "entitlements": [] })
                } else if path.starts_with("/v1/players/me/entitlements") {
                    json!({ "ok": true, "entitlements": if owned { json!([{ "game": "buyme", "sku": "full" }]) } else { json!([]) }, "signed": "" })
                } else if path.starts_with("/v1/players/guest") {
                    json!({ "ok": true, "player": { "id": "p1", "providers": ["device"] }, "player_token": "pt" })
                } else {
                    json!({ "ok": true })
                };
                let b = reply.to_string();
                let mut s = s;
                let _ = write!(s, "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}", b.len(), b);
            }
        });
        addr
    }

    #[test]
    fn watch_purchase_hears_the_purchase() {
        let dir = std::env::temp_dir().join(format!("partii-account-buy-{}", now_ms()));
        std::fs::create_dir_all(&dir).unwrap();
        let cfg = AccountConfig {
            edge: fake_partii(),
            key: Some("pk_x".into()),
            game: "buyme".into(),
            data_dir: dir.clone(),
            analytics: false,
            ..AccountConfig::default()
        };
        let a = Account::start(cfg);
        let until = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !a.ready() && std::time::Instant::now() < until {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert_eq!(a.owns("full"), Some(false));
        a.watch_purchase(std::time::Duration::from_secs(30));
        while !a.take_purchased() {
            assert!(
                std::time::Instant::now() < until,
                "the purchase never arrived"
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert_eq!(a.owns("full"), Some(true));
        assert!(!a.take_purchased());
        let _ = std::fs::remove_dir_all(dir);
    }

    /// partii for a buy through a buy link: the device's guest (p_guest) asks for the link; on the sheet
    /// it signs in to an account it already had (p_ada) and joins it, so the status (asked with the
    /// guest's token) answers bought with moved_to, and the device's guest call lands on p_ada from then.
    /// old: an edge without buy links (404 for playersBuyLink). Keeps every path asked, with its token.
    fn fake_buy_partii(old: bool) -> (String, Arc<Mutex<Vec<String>>>) {
        use std::io::{BufRead, BufReader, Write};
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = format!("http://{}", l.local_addr().unwrap());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        std::thread::spawn(move || {
            let mut polls = 0;
            for s in l.incoming().flatten() {
                let mut r = BufReader::new(s.try_clone().unwrap());
                let mut line = String::new();
                let _ = r.read_line(&mut line);
                let (mut len, mut auth) = (0, String::new());
                loop {
                    let mut h = String::new();
                    if r.read_line(&mut h).unwrap_or(0) == 0 || h == "\r\n" {
                        break;
                    }
                    let lower = h.to_ascii_lowercase();
                    if let Some(v) = lower.strip_prefix("content-length:") {
                        len = v.trim().parse().unwrap_or(0);
                    }
                    if lower.starts_with("authorization:") {
                        auth = h[14..].trim().to_string();
                    }
                }
                let mut body = vec![0; len];
                let _ = std::io::Read::read_exact(&mut r, &mut body);
                let path = line.split(' ').nth(1).unwrap_or("").to_string();
                log.lock().unwrap().push(format!("{path} {auth}"));
                let merged = polls >= 2;
                let (status, reply) = if path.starts_with("/v1/players/guest") {
                    let (id, t) = if merged {
                        ("p_ada", "pt_ada")
                    } else {
                        ("p_guest", "pt_guest")
                    };
                    (
                        200,
                        json!({ "ok": true, "player": { "id": id, "providers": if merged { json!(["device", "email"]) } else { json!(["device"]) } }, "player_token": t }),
                    )
                } else if path.starts_with("/v1/players/me/buys/link") {
                    if old {
                        (
                            404,
                            json!({ "ok": false, "error": { "code": "not_found", "message": "no such route" } }),
                        )
                    } else {
                        (
                            200,
                            json!({ "ok": true, "url": "https://partii.games/buy/buyme/game?purchase_id=pur_x&link=bl_test" }),
                        )
                    }
                } else if path.starts_with("/v1/players/me/buys/") {
                    polls += 1;
                    if polls >= 2 {
                        (
                            200,
                            json!({ "ok": true, "status": "bought", "item": "game", "count": 1, "moved_to": if old { Value::Null } else { json!({ "id": "p_ada" }) } }),
                        )
                    } else {
                        (200, json!({ "ok": true, "status": "open" }))
                    }
                } else if path.starts_with("/v1/players/me/entitlements") {
                    (
                        200,
                        json!({ "ok": true, "entitlements": if merged { json!([{ "game": "buyme", "sku": "full" }]) } else { json!([]) }, "signed": "" }),
                    )
                } else {
                    (200, json!({ "ok": true, "items": [] }))
                };
                let b = reply.to_string();
                let mut s = s;
                let _ = write!(s, "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}", b.len(), b);
            }
        });
        (addr, seen)
    }

    fn buying(old: bool) -> (Account, Arc<Mutex<Vec<String>>>, PathBuf) {
        let dir = std::env::temp_dir().join(format!("partii-account-link-{}-{}", now_ms(), old));
        std::fs::create_dir_all(&dir).unwrap();
        let (edge, seen) = fake_buy_partii(old);
        let a = Account::start(AccountConfig {
            edge,
            key: Some("pk_x".into()),
            game: "buyme".into(),
            data_dir: dir.clone(),
            analytics: false,
            ..AccountConfig::default()
        });
        let until = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !a.ready() && std::time::Instant::now() < until {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        (a, seen, dir)
    }

    fn wait_buy(a: &Account) -> BuyOutcome {
        let until = std::time::Instant::now() + std::time::Duration::from_secs(20);
        loop {
            if let Some(d) = a.take_buy() {
                return d;
            }
            assert!(std::time::Instant::now() < until, "the buy never ended");
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }

    #[test]
    fn buy_game_goes_through_a_buy_link_and_follows_the_merge() {
        let (a, seen, dir) = buying(false);
        assert_eq!(a.owns("full"), Some(false));
        let pid = a.buy_game();
        let done = wait_buy(&a);
        assert_eq!(
            (done.purchase_id.as_str(), done.item.as_str(), &done.status),
            (pid.as_str(), "game", &BuyStatus::Bought { count: 1 })
        );
        // No browser in tests: the link (not the plain address) is what's shown.
        assert_eq!(
            a.take_buy_url().as_deref(),
            Some("https://partii.games/buy/buyme/game?purchase_id=pur_x&link=bl_test")
        );
        // The guest asked for the link with its own token; after the merge the game is the account.
        assert!(seen
            .lock()
            .unwrap()
            .iter()
            .any(|l| l.starts_with("/v1/players/me/buys/link Bearer pt_guest")));
        let until = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while a.owns("full") != Some(true) || a.player_id().as_deref() != Some("p_ada") {
            assert!(
                std::time::Instant::now() < until,
                "the game never followed: {:?} {:?}",
                a.owns("full"),
                a.player_id()
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert_eq!(a.player_token().as_deref(), Some("pt_ada"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn an_older_edge_gets_the_plain_address() {
        let (a, _seen, dir) = buying(true);
        let pid = a.buy("gold-tank");
        let done = wait_buy(&a);
        assert_eq!(done.status, BuyStatus::Bought { count: 1 });
        assert_eq!(
            a.take_buy_url(),
            Some(buy::buy_url(
                &buy::store_for("http://127.0.0.1"),
                "buyme",
                "gold-tank",
                &pid,
                1
            ))
        );
        assert_eq!(a.player_id().as_deref(), Some("p_guest"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn merge_objects_unions_and_mine_wins() {
        let m = merge_objects("s", r#"{"a":1,"b":2}"#, r#"{"b":9,"c":3}"#).unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&m).unwrap(),
            json!({"a":1,"b":2,"c":3})
        );
        assert_eq!(merge_objects("s", "[1]", "{}"), None);
    }

    /// A stand-in for partii: `answer(call, token, body)` gives each reply, where call is "METHOD /path".
    /// Every call is kept as "METHOD /path token".
    fn fake(
        answer: impl Fn(&str, &str, &Value) -> (u16, Value) + Send + 'static,
    ) -> (String, Arc<Mutex<Vec<String>>>) {
        fake_with(answer, None)
    }

    /// How long a call takes to get to Partii, and its answer back.
    type Way = Box<dyn FnMut() -> (Duration, Duration) + Send>;

    /// With a `way`, many calls are under way at a time.
    fn fake_with(
        answer: impl Fn(&str, &str, &Value) -> (u16, Value) + Send + 'static,
        mut way: Option<Way>,
    ) -> (String, Arc<Mutex<Vec<String>>>) {
        use std::io::{BufRead, BufReader, Read, Write};
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = format!("http://{}", l.local_addr().unwrap());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        std::thread::spawn(move || {
            let answer = Arc::new(Mutex::new(answer));
            let serve = move |mut s: std::net::TcpStream, there: Duration, back: Duration| {
                let mut r = BufReader::new(s.try_clone().unwrap());
                let mut line = String::new();
                let _ = r.read_line(&mut line);
                let (mut len, mut token) = (0, "-".to_string());
                loop {
                    let mut h = String::new();
                    if r.read_line(&mut h).unwrap_or(0) == 0 || h == "\r\n" {
                        break;
                    }
                    let lower = h.to_ascii_lowercase();
                    if let Some(v) = lower.strip_prefix("content-length:") {
                        len = v.trim().parse().unwrap_or(0);
                    } else if lower.starts_with("authorization: bearer ") {
                        token = h[22..].trim().to_string();
                    }
                }
                let mut body = vec![0; len];
                let _ = r.read_exact(&mut body);
                let mut words = line.split([' ', '?']);
                let call = format!(
                    "{} {}",
                    words.next().unwrap_or(""),
                    words.next().unwrap_or("")
                );
                log.lock().unwrap().push(format!("{call} {token}"));
                let body = serde_json::from_slice(&body).unwrap_or(Value::Null);
                std::thread::sleep(there);
                let (status, reply) = (answer.lock().unwrap())(&call, &token, &body);
                std::thread::sleep(back);
                let b = reply.to_string();
                let _ = write!(s, "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{b}", b.len());
            };
            for s in l.incoming().flatten() {
                match &mut way {
                    None => serve(s, Duration::ZERO, Duration::ZERO),
                    Some(way) => {
                        let ((there, back), serve) = (way(), serve.clone());
                        std::thread::spawn(move || serve(s, there, back));
                    }
                }
            }
        });
        (addr, seen)
    }

    fn no(status: u16, code: &str) -> (u16, Value) {
        (
            status,
            json!({ "ok": false, "error": { "code": code, "message": code } }),
        )
    }

    /// Players whose tokens are "pt_<name>" and whose saves live in `cloud` (player/slot → rev, data).
    /// The device's guest is p_guest; `login` signs in to p_ada with the given `merged`.
    type Cloud = Arc<Mutex<HashMap<String, (i64, Value)>>>;
    fn partii(cloud: Cloud, merged: bool) -> impl Fn(&str, &str, &Value) -> (u16, Value) {
        let player = |name: &str| {
            let providers = if name == "ada" {
                json!(["email"])
            } else {
                json!(["device"])
            };
            json!({ "id": format!("p_{name}"), "providers": providers })
        };
        move |call, token, body| {
            let name = token.trim_start_matches("pt_");
            let (method, path) = call.split_once(' ').unwrap();
            if token == "pt_ended" && path != "/v1/players/guest" {
                return no(401, "unauthorized");
            }
            match path {
                "/v1/players/guest" => (
                    200,
                    json!({ "ok": true, "player": player("guest"), "player_token": "pt_guest" }),
                ),
                "/v1/players/me" => (200, json!({ "ok": true, "player": player(name) })),
                "/v1/players/login" => (
                    200,
                    json!({ "ok": true, "player": player("ada"), "player_token": "pt_ada", "merged": merged }),
                ),
                p if p.starts_with("/v1/saves/") => {
                    let slot = format!("p_{name}/{}", p.rsplit('/').next().unwrap());
                    let mut cloud = cloud.lock().unwrap();
                    let now = cloud.get(&slot).cloned();
                    // Written just now, unless its data says when.
                    let at = |d: &Value| d["at"].as_u64().unwrap_or_else(now_ms);
                    let view = |s: &(i64, Value)| json!({ "rev": s.0, "data": s.1, "updated_at": at(&s.1) });
                    if method == "GET" {
                        return match &now {
                            Some(s) => (200, json!({ "ok": true, "save": view(s) })),
                            None => no(404, "not_found"),
                        };
                    }
                    let rev = now.as_ref().map_or(0, |s| s.0);
                    if body["base_rev"] != json!(rev) {
                        let mut c = no(409, "conflict");
                        c.1["theirs"] = now.as_ref().map_or(Value::Null, view);
                        return c;
                    }
                    cloud.insert(slot, (rev + 1, body["data"].clone()));
                    (200, json!({ "ok": true, "save": { "rev": rev + 1 } }))
                }
                _ => (
                    200,
                    json!({ "ok": true, "entitlements": [], "achievements": [], "items": [] }),
                ),
            }
        }
    }

    fn account(name: &str, edge: String, token: Option<&str>) -> (Account, PathBuf) {
        let dir = std::env::temp_dir().join(format!("partii-account-{name}-{}", now_ms()));
        std::fs::create_dir_all(&dir).unwrap();
        let a = Account::start(AccountConfig {
            edge,
            key: Some("pk_x".into()),
            player_token: token.map(str::to_string),
            game: "g".into(),
            data_dir: dir.clone(),
            slots: vec!["progress".into()],
            merge: Some(merge_objects),
            analytics: false,
            ..AccountConfig::default()
        });
        (a, dir)
    }

    fn until(what: &str, mut f: impl FnMut() -> bool) {
        let end = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !f() {
            assert!(std::time::Instant::now() < end, "timed out: {what}");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    fn count(seen: &Mutex<Vec<String>>, call: &str) -> usize {
        let seen = seen.lock().unwrap();
        seen.iter().filter(|l| l.starts_with(call)).count()
    }

    #[test]
    fn an_ended_stored_token_becomes_the_guest_once() {
        let cloud = Cloud::default();
        let (edge, seen) = fake(partii(cloud.clone(), false));
        let (a, dir) = account("ended", edge, Some("pt_ended"));
        // Written as the player whose sign-in turns out to have ended: never the guest's.
        a.write_save("progress", r#"{"coins":99}"#);
        until("ready", || a.ready());
        assert_eq!(a.player_id().as_deref(), Some("p_guest"));
        assert_eq!(a.player_token().as_deref(), Some("pt_guest"));
        assert_eq!(count(&seen, "GET /v1/players/me pt_ended"), 1);
        assert_eq!(count(&seen, "POST /v1/players/guest -"), 1);
        a.write_save("other", r#"{"coins":1}"#);
        until("writes answered", || a.pending_writes() == 0);
        // (The write may also have been queued after the answer: then it's the guest's own.)
        if let Some(e) = a.take_save_error() {
            assert_eq!(
                (e.slot.as_str(), e.code.as_str()),
                ("progress", "player_changed")
            );
            assert!(!cloud.lock().unwrap().contains_key("p_guest/progress"));
        }
        assert_eq!(a.read_save("other").as_deref(), Some(r#"{"coins":1}"#));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_stored_token_is_kept_when_banned_or_while_partii_is_down() {
        // 403: still this player, and no guest to get around it.
        let (edge, seen) = fake(|_, _, _| no(403, "banned"));
        let (a, dir) = account("banned", edge, Some("pt_sam"));
        until("ready", || a.ready());
        assert_eq!(a.player_token().as_deref(), Some("pt_sam"));
        assert_eq!(a.error().as_deref(), Some("banned"));
        assert_eq!(a.take_player_change(), None);
        assert_eq!(count(&seen, "POST /v1/players/guest"), 0);
        a.write_save("progress", "{}");
        until("answered", || a.pending_writes() == 0);
        assert_eq!(a.take_save_error().unwrap().code, "banned");
        let _ = std::fs::remove_dir_all(dir);

        // A 500 first, then fine again: the write waited, is theirs, and merges with the save
        // the game hadn't seen when it wrote.
        let cloud = Cloud::default();
        let sam = (3, json!({"hat":"red"}));
        cloud.lock().unwrap().insert("p_sam/progress".into(), sam);
        let (up, down) = (partii(cloud.clone(), false), Mutex::new(true));
        let (edge, seen) = fake(move |call, token, body| {
            if std::mem::take(&mut *down.lock().unwrap()) {
                return no(500, "internal");
            }
            up(call, token, body)
        });
        let (a, dir) = account("down", edge, Some("pt_sam"));
        a.write_save("progress", r#"{"coins":5}"#);
        until("ready", || a.ready() && a.pending_writes() == 0);
        assert_eq!(a.player_id().as_deref(), Some("p_sam"));
        assert_eq!(
            cloud.lock().unwrap()["p_sam/progress"].1,
            json!({"coins":5,"hat":"red"})
        );
        assert_eq!(count(&seen, "POST /v1/players/guest"), 0);
        assert_eq!(a.take_save_error(), None);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_revoked_key_is_asked_once_and_everything_answers() {
        let (edge, seen) = fake(|_, _, _| no(401, "unauthorized"));
        let (a, dir) = account("revoked", edge, Some("pt_sam"));
        a.write_save("progress", "{}");
        until("answered", || a.pending_writes() == 0);
        let e = a.take_save_error().unwrap();
        assert_eq!(
            (e.slot.as_str(), e.code.as_str()),
            ("progress", "unauthorized")
        );
        assert!(!a.ready());
        assert!(a.error().is_some());
        assert_eq!(a.take_player_change(), None);
        a.login("email", json!({}));
        until("login refused", || matches!(a.take_login(), Some(Err(_))));
        let pid = a.buy("hat");
        until("buy refused", || {
            a.take_buy().is_some_and(|b| b.purchase_id == pid)
        });
        // The old loop asked again after 1 s, then 2 s, ...
        std::thread::sleep(std::time::Duration::from_millis(3500));
        assert_eq!(
            *seen.lock().unwrap(),
            ["GET /v1/players/me pt_sam", "POST /v1/players/guest -"]
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_next_player_never_sees_the_last_ones_save() {
        let cloud = Cloud::default();
        let up = partii(cloud.clone(), false);
        // Ada's "extra" can't be read just then: still not the guest's.
        let (edge, _) = fake(move |call, token, body| {
            if token == "pt_ada" && call.starts_with("GET") && call.ends_with("/extra") {
                return no(500, "internal");
            }
            up(call, token, body)
        });
        let (a, dir) = account("changed", edge, None);
        until("ready", || a.ready());
        for slot in ["progress", "extra"] {
            a.write_save(slot, r#"{"coins":10}"#);
        }
        a.unlock_achievement("first");
        until("saved", || a.pending_writes() == 0);
        assert!(a.read_save("extra").is_some());
        // Signed in to an account the guest didn't merge into. A write the game queued behind the
        // sign-in, before it was answered, was still the guest's.
        a.login("email", json!({}));
        a.write_save("progress", r#"{"coins":11}"#);
        until("login", || a.take_login() == Some(Ok(())));
        until("answered", || a.pending_writes() == 0);
        assert_eq!(a.player_id().as_deref(), Some("p_ada"));
        assert_eq!(a.take_save_error().unwrap().code, "player_changed");
        for slot in ["progress", "extra"] {
            assert_eq!(a.read_save(slot), None, "{slot}");
            assert_eq!(a.save_rev(slot), 0, "{slot}");
        }
        assert!(!a.achieved("first"));
        assert!(!cloud
            .lock()
            .unwrap()
            .keys()
            .any(|k| k.starts_with("p_ada/")));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_merged_guests_progress_goes_along_and_merges() {
        let cloud = Cloud::default();
        let (edge, _) = fake(partii(cloud.clone(), true));
        let (a, dir) = account("merged", edge, None);
        until("ready", || a.ready());
        a.write_save("progress", r#"{"coins":10}"#);
        until("saved", || a.pending_writes() == 0);
        let ada = (1, json!({"hat":"red"}));
        cloud.lock().unwrap().insert("p_ada/progress".into(), ada);
        // The write is queued before the sign-in is answered: it has never seen Ada's save.
        a.login("email", json!({}));
        a.write_save("progress", r#"{"coins":12}"#);
        until("login", || a.take_login() == Some(Ok(())));
        until("saved", || a.pending_writes() == 0);
        assert_eq!(a.take_save_error(), None);
        assert_eq!(
            cloud.lock().unwrap()["p_ada/progress"].1,
            json!({"coins":12,"hat":"red"})
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_save_that_fails_says_so() {
        let refuse = Arc::new(Mutex::new(None));
        let (up, why) = (partii(Cloud::default(), false), refuse.clone());
        let (edge, _) = fake(move |call, token, body| match *why.lock().unwrap() {
            Some((status, code)) if call.starts_with("PUT") => no(status, code),
            _ => up(call, token, body),
        });
        let (a, dir) = account("fails", edge, None);
        until("ready", || a.ready());
        let write = |text: &str| {
            a.write_save("progress", text);
            until("answered", || a.pending_writes() == 0);
            a.take_save_error().map(|e| e.code)
        };
        assert_eq!(write("{}"), None);
        assert_eq!(write("not json").as_deref(), Some("bad_json"));
        *refuse.lock().unwrap() = Some((409, "conflict"));
        assert_eq!(write("{}").as_deref(), Some("conflict"));
        // Refused because of who's signed in: said too, and it waits.
        for (status, code) in [
            (401, "unauthorized"),
            (403, "account_needed"),
            (500, "internal"),
        ] {
            *refuse.lock().unwrap() = Some((status, code));
            a.write_save("progress", "{}");
            assert_eq!(refusal_of(&a).code, code);
            assert_eq!(a.pending_writes(), 1);
        }
        // Not taken, then stored after all: nothing to report.
        a.write_save("progress", "{}");
        *refuse.lock().unwrap() = None;
        until("answered", || a.pending_writes() == 0);
        assert_eq!(write("{}"), None);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_player_change_says_why_once() {
        // Every stored token is refused with `answer`; the device's guest is p_guest.
        let start = |name: &str, token: Option<&str>, answer: Value| {
            let up = partii(Cloud::default(), false);
            let (edge, _) = fake(move |call, token, body| {
                if call == "GET /v1/players/me" {
                    return (401, json!({ "ok": false, "error": answer }));
                }
                up(call, token, body)
            });
            let (a, dir) = account(name, edge, token);
            a.write_save("progress", "{}");
            until("ready", || a.ready() && a.pending_writes() == 0);
            let _ = std::fs::remove_dir_all(dir);
            a
        };
        let (ada, sam) = (
            token_for("p_ada"),
            claims_token(json!({"pid": "p_sam", "g": 1})),
        );
        let gone = json!({ "code": "unauthorized", "reason": "player_gone" });
        for (token, answer, why) in [
            (
                &ada,
                json!({ "code": "signed_out" }),
                PlayerChange::SignInEnded,
            ),
            (
                &ada,
                json!({ "code": "switched_player" }),
                PlayerChange::SignInEnded,
            ),
            (
                &ada,
                json!({ "code": "unauthorized", "reason": "session_expired" }),
                PlayerChange::SignInEnded,
            ),
            (
                &ada,
                json!({ "code": "unauthorized" }),
                PlayerChange::SignInEnded,
            ),
            (&ada, gone, PlayerChange::PlayerGone),
            // A guest was never signed in, so was never signed out.
            (
                &sam,
                json!({ "code": "unauthorized", "reason": "session_expired" }),
                PlayerChange::PlayerGone,
            ),
        ] {
            let a = start("why", Some(token), answer);
            assert_eq!(a.player_id().as_deref(), Some("p_guest"));
            assert_eq!(a.take_player_change(), Some(why));
            assert_eq!(a.take_player_change(), None);
        }
        // A plain guest; so are a restart after the switch and one after the game's own sign-out.
        let a = start("plain", None, json!({}));
        assert_eq!(a.take_player_change(), None);
        // This device's guest with an old token: renewed, the same player, and the write is theirs.
        let a = start(
            "renewed",
            Some(&token_for("p_guest")),
            json!({ "code": "unauthorized", "reason": "session_expired" }),
        );
        assert_eq!(a.take_player_change(), None);
        assert_eq!(a.take_save_error(), None);
        assert_eq!(a.read_save("progress").as_deref(), Some("{}"));
        // A sign-in says so, over an older reason nobody took.
        let a = start("again", Some(&ada), json!({ "code": "signed_out" }));
        a.login("email", json!({}));
        until("login", || a.take_login() == Some(Ok(())));
        assert_eq!(a.take_player_change(), Some(PlayerChange::SignedIn));
        assert_eq!(a.take_player_change(), None);
    }

    /// A token for this player, as the platform makes them.
    fn token_for(player: &str) -> String {
        claims_token(json!({ "pid": player, "exp": 1 }))
    }

    fn claims_token(claims: Value) -> String {
        const ABC: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
        let claims = claims.to_string();
        let mut out = String::from("pt_");
        for c in claims.as_bytes().chunks(3) {
            let n = c.iter().fold(0u32, |n, b| (n << 8) | *b as u32) << (8 * (3 - c.len()));
            for i in 0..=c.len() {
                out.push(ABC[(n >> (18 - 6 * i)) as usize & 63] as char);
            }
        }
        out + ".sig"
    }

    #[test]
    fn a_token_names_its_player() {
        for id in ["p_ada", "p_ad", "p_a", "p_2nnl"] {
            assert_eq!(token_player(&token_for(id)).as_deref(), Some(id));
        }
        assert_eq!(token_player("pt_guest"), None);
        assert_eq!(token_player("nonsense"), None);
    }

    /// Partii for the achievements tests: the guest is p_guest, any token is its player's ("ended"
    /// ones answer 401), and a login is p_ada's. Unlocks land in `got` as "player achievement".
    fn unlocks(
        got: Arc<Mutex<Vec<String>>>,
        ended: Option<String>,
        merged: bool,
    ) -> impl Fn(&str, &str, &Value) -> (u16, Value) {
        move |call, token, _| {
            let player = |id: &str| json!({ "id": id, "providers": ["device"] });
            let path = call.split_once(' ').unwrap().1;
            if path == "/v1/players/guest" {
                let t = token_for("p_guest");
                return (
                    200,
                    json!({ "ok": true, "player": player("p_guest"), "player_token": t }),
                );
            }
            if ended.as_deref() == Some(token) {
                return no(401, "unauthorized");
            }
            let me = token_player(token).unwrap_or_default();
            if path == "/v1/players/login" {
                let t = token_for("p_ada");
                return (
                    200,
                    json!({ "ok": true, "player": player("p_ada"), "player_token": t, "merged": merged }),
                );
            }
            if path == "/v1/players/me" {
                return (200, json!({ "ok": true, "player": player(&me) }));
            }
            if path.ends_with("/unlock") {
                let a = path.split("/achievements/").nth(1).unwrap();
                got.lock()
                    .unwrap()
                    .push(format!("{me} {}", a.split('/').next().unwrap()));
                return (200, json!({ "ok": true, "unlocked": true, "newly": true }));
            }
            (
                200,
                json!({ "ok": true, "entitlements": [], "achievements": [], "items": [] }),
            )
        }
    }

    /// The game on this device (`dir`), with this token.
    fn launch(dir: &Path, edge: &str, token: Option<String>) -> Account {
        Account::start(AccountConfig {
            edge: edge.into(),
            key: Some("pk_x".into()),
            player_token: token,
            game: "g".into(),
            data_dir: dir.into(),
            analytics: false,
            ..AccountConfig::default()
        })
    }

    const OFFLINE: &str = "http://127.0.0.1:9";

    fn new_dir(name: &str) -> PathBuf {
        static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let id = std::process::id();
        let dir = format!("partii-account-{name}-{}-{id}-{n}", now_ms());
        let dir = std::env::temp_dir().join(dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn an_offline_achievement_waits_for_the_player_who_earned_it() {
        let dir = new_dir("earner");
        // Sam plays offline, then a guest does.
        launch(&dir, OFFLINE, Some(token_for("p_sam"))).unlock_achievement("sams");
        launch(&dir, OFFLINE, None).unlock_achievement("guests");
        let got = Arc::new(Mutex::new(Vec::new()));
        let (edge, _) = fake(unlocks(got.clone(), None, false));
        // Ada is next, online: nothing the others earned goes to Ada.
        let a = launch(&dir, &edge, Some(token_for("p_ada")));
        a.unlock_achievement("adas");
        until("ready", || a.ready() && got.lock().unwrap().len() == 1);
        assert_eq!(*got.lock().unwrap(), ["p_ada adas"]);
        assert!(!a.achieved("sams") && !a.achieved("guests"));
        let queue = dir.join("partii-achievements-g.json");
        let left = |n| until("in the file", || read_queue(&queue).len() == n);
        left(2);
        // Then the guest, then Sam: each gets their own.
        let g = launch(&dir, &edge, None);
        until("ready", || g.ready());
        assert_eq!(got.lock().unwrap()[1..], ["p_guest guests"]);
        left(1);
        let s = launch(&dir, &edge, Some(token_for("p_sam")));
        until("ready", || s.ready());
        assert_eq!(got.lock().unwrap()[2..], ["p_sam sams"]);
        until("nothing waits", || !queue.exists());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn an_ended_sign_ins_achievements_never_go_to_the_guest() {
        let dir = new_dir("ended-earner");
        let sam = token_for("p_sam");
        launch(&dir, OFFLINE, Some(sam.clone())).unlock_achievement("sams");
        let got = Arc::new(Mutex::new(Vec::new()));
        let (edge, _) = fake(unlocks(got.clone(), Some(sam), false));
        let a = launch(&dir, &edge, Some(token_for("p_sam")));
        until("ready", || a.ready());
        assert_eq!(a.player_id().as_deref(), Some("p_guest"));
        a.unlock_achievement("guests");
        until("sent", || !got.lock().unwrap().is_empty());
        assert_eq!(*got.lock().unwrap(), ["p_guest guests"]);
        assert_eq!(
            read_queue(&dir.join("partii-achievements-g.json"))[0]
                .player
                .as_deref(),
            Some("p_sam")
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_guests_achievements_go_along_only_when_they_merge() {
        for merged in [true, false] {
            let dir = new_dir(if merged { "merges" } else { "stays" });
            let got = Arc::new(Mutex::new(Vec::new()));
            let up = unlocks(got.clone(), None, merged);
            // The guest's unlock can't be sent: Partii fails it until the guest signs in as Ada.
            let (edge, _) = fake(move |call, token, body| {
                if call.ends_with("/unlock") && token == token_for("p_guest") {
                    return no(500, "internal");
                }
                up(call, token, body)
            });
            let a = launch(&dir, &edge, None);
            until("ready", || a.ready());
            a.unlock_achievement("first");
            a.login("email", json!({}));
            until("login", || a.take_login() == Some(Ok(())));
            assert_eq!(a.player_id().as_deref(), Some("p_ada"));
            let want: &[&str] = if merged { &["p_ada first"] } else { &[] };
            assert_eq!(*got.lock().unwrap(), want);
            assert_eq!(a.achieved("first"), merged);
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn an_older_versions_queue_goes_to_whoever_signs_in_next() {
        let dir = new_dir("older");
        let queue = dir.join("partii-achievements-g.json");
        std::fs::write(&queue, r#"[{"id":"old","progress":null,"at":1}]"#).unwrap();
        let got = Arc::new(Mutex::new(Vec::new()));
        let (edge, _) = fake(unlocks(got.clone(), None, false));
        let a = launch(&dir, &edge, Some(token_for("p_sam")));
        until("ready", || a.ready());
        assert_eq!(*got.lock().unwrap(), ["p_sam old"]);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Who's refused: a token → (status, code) for every write (saves and unlocks), while it's set.
    type Refused = Arc<Mutex<HashMap<String, (u16, &'static str)>>>;

    /// `partii` that refuses writes, and keeps unlocks in `cloud` as "p_<name>/unlock/<id>".
    fn refusing(cloud: Cloud, merged: bool, refused: Refused) -> (String, Arc<Mutex<Vec<String>>>) {
        let up = partii(cloud.clone(), merged);
        fake(move |call, token, body| {
            let unlock = call.ends_with("/unlock");
            if unlock || call.starts_with("PUT") {
                if let Some((status, code)) = refused.lock().unwrap().get(token) {
                    return no(*status, code);
                }
            }
            if unlock {
                let id = call.split('/').rev().nth(1).unwrap();
                if id == "unknown" {
                    return no(404, "not_found");
                }
                let who = token.trim_start_matches("pt_");
                let key = format!("p_{who}/unlock/{id}");
                cloud.lock().unwrap().insert(key, (1, json!(1)));
                return (200, json!({ "ok": true, "unlocked": true, "newly": true }));
            }
            up(call, token, body)
        })
    }

    /// The game on this device, with a save slot and a merge.
    fn play(dir: &Path, edge: &str, token: Option<&str>, merge: Option<Merge>) -> Account {
        let a = Account::start(AccountConfig {
            edge: edge.into(),
            key: Some("pk_x".into()),
            player_token: token.map(str::to_string),
            game: "g".into(),
            data_dir: dir.into(),
            slots: vec!["progress".into()],
            merge,
            analytics: false,
            ..AccountConfig::default()
        });
        until("ready", || a.ready());
        a
    }

    /// Refuse Sam's writes.
    fn refuse(refused: &Refused, status: u16, code: &'static str) {
        let mut refused = refused.lock().unwrap();
        refused.insert("pt_sam".into(), (status, code));
    }

    /// Another device wrote.
    fn put(cloud: &Cloud, slot: &str, rev: i64, data: Value) {
        cloud.lock().unwrap().insert(slot.into(), (rev, data));
    }

    const TRYING: &str = "Not saved yet, trying again";

    fn refusal_of(a: &Account) -> SaveError {
        let mut e = None;
        until("refused", || {
            e = a.take_save_error();
            e.is_some()
        });
        e.unwrap()
    }

    #[test]
    fn a_refused_save_waits_and_is_sent_when_its_player_is_back() {
        for (status, code) in [(401, "signed_out"), (403, "banned")] {
            let dir = new_dir(code);
            let (cloud, refused) = (Cloud::default(), Refused::default());
            let (edge, seen) = refusing(cloud.clone(), false, refused.clone());
            let a = play(&dir, &edge, Some("pt_sam"), None);
            a.write_save("progress", r#"{"level":1}"#);
            until("saved", || a.pending_writes() == 0);
            assert_eq!(a.error(), None);
            // Signed out, or banned, in the middle of the game.
            refused
                .lock()
                .unwrap()
                .insert("pt_sam".into(), (status, code));
            a.write_save("progress", r#"{"level":2}"#);
            assert_eq!(refusal_of(&a).code, code);
            assert_eq!(a.pending_writes(), 1);
            let said = a.error().expect("error says why");
            assert!(said.contains("Not saved yet"), "{said}");
            // One question for one write: it isn't asked again by itself.
            std::thread::sleep(std::time::Duration::from_millis(2500));
            assert_eq!(count(&seen, "PUT"), 2);
            assert_eq!(a.pending_writes(), 1);
            // A newer write of the slot takes its place.
            a.write_save("progress", r#"{"level":3}"#);
            assert_eq!(refusal_of(&a).code, code);
            assert_eq!(a.pending_writes(), 1);
            drop(a);

            // The guest and another player on this device: nothing of Sam's.
            for (token, who) in [(None, "p_guest"), (Some("pt_ada"), "p_ada")] {
                let b = play(&dir, &edge, token, None);
                assert_eq!(b.player_id().as_deref(), Some(who));
                assert_eq!((b.pending_writes(), b.error()), (0, None));
                b.write_save("other", "1");
                until("saved", || b.pending_writes() == 0);
                assert_eq!(b.read_save("progress"), None);
                assert!(!cloud
                    .lock()
                    .unwrap()
                    .contains_key(&format!("{who}/progress")));
            }

            // Sam again, with a new token.
            refused.lock().unwrap().clear();
            let a = play(&dir, &edge, Some("pt_sam"), None);
            assert_eq!((a.pending_writes(), a.error()), (0, None));
            assert_eq!(a.take_save_error(), None);
            assert_eq!(a.read_save("progress").as_deref(), Some(r#"{"level":3}"#));
            assert_eq!(
                cloud.lock().unwrap()["p_sam/progress"],
                (2, json!({"level":3}))
            );
            until("gone from the disk", || kept_on_disk(&dir).is_empty());
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn a_refused_save_is_sent_after_signing_in_again_in_the_same_game() {
        let dir = new_dir("again");
        let (cloud, refused) = (Cloud::default(), Refused::default());
        let (edge, _) = refusing(cloud.clone(), false, refused.clone());
        let a = play(&dir, &edge, None, None);
        a.login("email", json!({}));
        until("login", || a.take_login() == Some(Ok(())));
        refused
            .lock()
            .unwrap()
            .insert("pt_ada".into(), (401, "signed_out"));
        a.write_save("progress", r#"{"level":2}"#);
        a.unlock_achievement("first");
        refusal_of(&a);
        refused.lock().unwrap().clear();
        a.login("email", json!({}));
        until("login", || a.take_login() == Some(Ok(())));
        assert_eq!((a.pending_writes(), a.error()), (0, None));
        let cloud = cloud.lock().unwrap();
        assert_eq!(cloud["p_ada/progress"].1, json!({"level":2}));
        assert!(cloud.contains_key("p_ada/unlock/first"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_waiting_save_and_another_devices_go_by_the_revision() {
        // The other device's save says it's from 1970, or from far in the future: no clock decides.
        for at in [1u64, 9_999_999_999_999] {
            let theirs = json!({"hat":"red","at":at});
            for (merge, want) in [
                (
                    Some(merge_objects as Merge),
                    json!({"coins":5,"hat":"red","at":at}),
                ),
                (None, theirs.clone()),
            ] {
                let dir = new_dir("elsewhere");
                let (cloud, refused) = (Cloud::default(), Refused::default());
                let (edge, _) = refusing(cloud.clone(), false, refused.clone());
                refuse(&refused, 401, "signed_out");
                let a = play(&dir, &edge, Some("pt_sam"), merge);
                a.write_save("progress", r#"{"coins":5}"#);
                refusal_of(&a);
                drop(a);
                put(&cloud, "p_sam/progress", 4, theirs.clone());
                refused.lock().unwrap().clear();
                let a = play(&dir, &edge, Some("pt_sam"), merge);
                assert_eq!(cloud.lock().unwrap()["p_sam/progress"].1, want);
                assert_eq!(a.read_save("progress"), Some(want.to_string()));
                assert_eq!((a.pending_writes(), a.error()), (0, None));
                if merge.is_some() {
                    assert_eq!(a.take_save_error(), None);
                    assert_eq!(a.take_save_conflict(), None);
                    continue;
                }
                assert_eq!(a.take_save_error().unwrap().code, "conflict");
                drop(a);
                // Not another player's, and still there after a restart, until it's taken.
                let g = play(&dir, &edge, None, None);
                assert_eq!(g.take_save_conflict(), None);
                drop(g);
                let a = play(&dir, &edge, Some("pt_sam"), None);
                let mine = a.take_save_conflict().unwrap();
                assert_eq!(
                    (mine.slot.as_str(), mine.contents.as_str()),
                    ("progress", r#"{"coins":5}"#)
                );
                assert_eq!(a.take_save_conflict(), None);
                a.files_done();
                assert_eq!(kept_on_disk(&dir).len(), 1);
                // Written again, it's the save, and nothing waits any more.
                a.write_save(&mine.slot, &mine.contents);
                until("saved", || a.pending_writes() == 0);
                until("gone", || kept_on_disk(&dir).is_empty());
                assert_eq!(
                    cloud.lock().unwrap()["p_sam/progress"],
                    (5, json!({"coins":5}))
                );
                let _ = std::fs::remove_dir_all(dir);
            }
        }
    }

    #[test]
    fn a_save_written_offline_is_there_after_a_restart() {
        for merge in [None, Some(merge_objects as Merge)] {
            for (reads, elsewhere) in [(true, false), (true, true), (false, false), (false, true)] {
                let dir = new_dir("offline");
                let cloud = Cloud::default();
                let (edge, _) = fake(partii(cloud.clone(), false));
                let a = play(&dir, &edge, None, merge);
                a.write_save("progress", r#"{"level":1}"#);
                until("saved", || a.pending_writes() == 0);
                drop(a);
                // Started without a connection: saved twice, then closed.
                let a = launch(&dir, OFFLINE, None);
                if reads {
                    // The last copy Partii had is on this device.
                    let there = a.read_save("progress");
                    assert_eq!(there.as_deref(), Some(r#"{"level":1}"#));
                    assert!(!a.save_waits("progress"));
                }
                a.write_save("progress", r#"{"level":2}"#);
                a.write_save("progress", r#"{"level":3}"#);
                until("kept", || a.error().as_deref() == Some(TRYING));
                a.files_done();
                let kept = kept_on_disk(&dir);
                assert_eq!((kept.len(), &*kept[0].data), (1, r#"{"level":3}"#));
                assert_eq!(a.pending_writes(), 1);
                drop(a);
                let newer = json!({"level":7,"hat":"red"});
                if elsewhere {
                    put(&cloud, "p_guest/progress", 2, newer.clone());
                }
                let a = play(&dir, &edge, None, merge);
                assert_eq!((a.pending_writes(), a.error()), (0, None));
                // Made from what's still on Partii, the save made offline is the save. Else it's
                // not written over what the game didn't see.
                let want = match (reads, elsewhere) {
                    (true, false) => json!({"level":3}),
                    (false, false) => json!({"level":1}),
                    (_, true) => newer,
                };
                assert_eq!(cloud.lock().unwrap()["p_guest/progress"].1, want);
                let lost = (elsewhere || !reads) && merge.is_none();
                assert_eq!(
                    a.take_save_conflict().map(|c| c.contents),
                    lost.then(|| r#"{"level":3}"#.to_string())
                );
                let _ = std::fs::remove_dir_all(dir);
            }
        }
    }

    #[test]
    fn an_offline_start_shows_the_save_that_waits() {
        for merge in [None, Some(merge_objects as Merge)] {
            let dir = new_dir("shows");
            let cloud = Cloud::default();
            let (up, down) = (partii(cloud.clone(), false), Arc::new(Mutex::new(false)));
            let broken = down.clone();
            let (edge, _) = fake(move |call, token, body| {
                if call.starts_with("PUT") && *broken.lock().unwrap() {
                    return no(500, "internal");
                }
                up(call, token, body)
            });
            // This device's guest: saved, then a save that Partii couldn't take.
            let a = play(&dir, &edge, None, merge);
            a.write_save("progress", r#"{"level":1}"#);
            until("saved", || a.pending_writes() == 0);
            assert!(!a.save_waits("progress"));
            *down.lock().unwrap() = true;
            a.write_save("progress", r#"{"level":2,"key":1}"#);
            refusal_of(&a);
            assert_eq!(
                a.read_save("progress").as_deref(),
                Some(r#"{"level":2,"key":1}"#)
            );
            assert!(a.save_waits("progress"));
            drop(a);

            // Offline: the game sees it, and says so. It plays on from there, and uses the key up.
            let a = launch(&dir, OFFLINE, None);
            assert_eq!(
                a.read_save("progress").as_deref(),
                Some(r#"{"level":2,"key":1}"#)
            );
            assert!(a.save_waits("progress") && !a.save_waits("other"));
            assert_eq!(a.pending_writes(), 1);
            a.write_save("progress", r#"{"level":3}"#);
            until("kept", || {
                a.read_save("progress").as_deref() == Some(r#"{"level":3}"#)
            });
            assert_eq!(a.pending_writes(), 1);
            drop(a);

            // Another player on this device sees nothing of it.
            let b = launch(&dir, OFFLINE, Some(token_for("p_ada")));
            assert_eq!((b.read_save("progress"), b.pending_writes()), (None, 0));
            assert!(!b.save_waits("progress"));
            drop(b);

            *down.lock().unwrap() = false;
            let a = play(&dir, &edge, None, merge);
            assert_eq!((a.pending_writes(), a.error()), (0, None));
            assert_eq!((a.take_save_error(), a.take_save_conflict()), (None, None));
            assert!(!a.save_waits("progress"));
            assert_eq!(
                cloud.lock().unwrap()["p_guest/progress"],
                (2, json!({"level":3}))
            );
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn what_the_game_makes_of_a_waiting_save_keeps_its_revision() {
        // Sam's save waits since revision 1, and another device saved revision 2, which this one
        // fetched. The game plays on from the waiting save: still no reason to write over theirs.
        let dir = new_dir("lineage");
        let (cloud, refused) = (Cloud::default(), Refused::default());
        let (edge, _) = refusing(cloud.clone(), false, refused.clone());
        let a = play(&dir, &edge, Some("pt_sam"), None);
        a.write_save("progress", r#"{"level":1}"#);
        until("saved", || a.pending_writes() == 0);
        refuse(&refused, 500, "internal");
        a.write_save("progress", r#"{"level":2}"#);
        refusal_of(&a);
        drop(a);
        put(&cloud, "p_sam/progress", 2, json!({"level":7}));
        let a = play(&dir, &edge, Some("pt_sam"), None);
        assert_eq!(a.read_save("progress").as_deref(), Some(r#"{"level":2}"#));
        a.write_save("progress", r#"{"level":3}"#);
        until("kept", || {
            a.read_save("progress").as_deref() == Some(r#"{"level":3}"#)
        });
        refused.lock().unwrap().clear();
        until("answered", || a.pending_writes() == 0);
        assert_eq!(
            cloud.lock().unwrap()["p_sam/progress"].1,
            json!({"level":7})
        );
        assert_eq!(a.read_save("progress").as_deref(), Some(r#"{"level":7}"#));
        assert_eq!(a.take_save_conflict().unwrap().contents, r#"{"level":3}"#);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_guests_and_an_accounts_waiting_saves_become_one() {
        // Ada has a save waiting on this device; so has the guest, who then joins Ada.
        let dir = new_dir("become-one");
        let (cloud, refused) = (Cloud::default(), Refused::default());
        let (edge, _) = refusing(cloud.clone(), true, refused.clone());
        for token in ["pt_ada", "pt_guest"] {
            let mut refused = refused.lock().unwrap();
            refused.insert(token.into(), (403, "banned"));
        }
        let merge = Some(merge_objects as Merge);
        let a = play(&dir, &edge, Some("pt_ada"), merge);
        a.write_save("progress", r#"{"ada":1}"#);
        refusal_of(&a);
        drop(a);
        let g = play(&dir, &edge, None, merge);
        g.write_save("progress", r#"{"guest":1}"#);
        refusal_of(&g);
        refused.lock().unwrap().clear();
        g.login("email", json!({}));
        until("login", || g.take_login() == Some(Ok(())));
        assert_eq!(g.pending_writes(), 0);
        assert_eq!(
            cloud.lock().unwrap()["p_ada/progress"].1,
            json!({"ada":1,"guest":1})
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn an_achievement_without_an_answer_is_sent_again_by_itself() {
        let dir = new_dir("unlock-again");
        let (cloud, refused) = (Cloud::default(), Refused::default());
        let (edge, seen) = refusing(cloud.clone(), false, refused.clone());
        let a = play(&dir, &edge, Some("pt_sam"), None);
        refuse(&refused, 500, "internal");
        for id in ["first", "second", "third"] {
            a.unlock_achievement(id);
        }
        until("waits", || a.error().as_deref() == Some(TRYING));
        std::thread::sleep(std::time::Duration::from_millis(700));
        // One question for all of them, not one each.
        assert_eq!(count(&seen, "POST /v1/games/g/achievements/"), 1);
        refused.lock().unwrap().clear();
        until("sent", || cloud.lock().unwrap().len() == 3);
        let mut got = Vec::new();
        until("said", || {
            got.extend(a.take_unlocked());
            got.len() == 3 && a.error().is_none()
        });
        assert_eq!(got, ["first", "second", "third"]);
        a.files_done();
        assert!(!dir.join("partii-achievements-g.json").exists());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_save_partii_couldnt_take_is_sent_again_by_itself() {
        for (status, code) in [(500, "internal"), (429, "rate_limited")] {
            let dir = new_dir(code);
            let (cloud, refused) = (Cloud::default(), Refused::default());
            let (edge, seen) = refusing(cloud.clone(), false, refused.clone());
            let a = play(&dir, &edge, Some("pt_sam"), None);
            refuse(&refused, status, code);
            a.write_save("progress", r#"{"level":0}"#);
            assert_eq!(refusal_of(&a).code, code);
            assert_eq!(a.error().as_deref(), Some(TRYING));
            // A game that saves all the time doesn't ask all the time; only the newest waits.
            for level in 1..=50 {
                a.write_save("progress", &json!({ "level": level }).to_string());
            }
            until("one waits", || a.pending_writes() == 1);
            std::thread::sleep(std::time::Duration::from_millis(4000));
            // After 0 s, then 1 to 2 s, then 2 to 4 s more, then 4 to 8.
            let asked = count(&seen, "PUT");
            assert!((2..=3).contains(&asked), "{asked}");
            assert_eq!(a.take_save_error(), None, "said once");
            refused.lock().unwrap().clear();
            until("saved", || a.pending_writes() == 0);
            assert_eq!(a.error(), None);
            assert_eq!(
                cloud.lock().unwrap()["p_sam/progress"],
                (1, json!({"level":50}))
            );
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn partii_says_how_long_to_wait() {
        let dir = new_dir("wait");
        let cloud = Cloud::default();
        let (up, first) = (partii(cloud.clone(), false), Mutex::new(true));
        let (edge, seen) = fake(move |call, token, body| {
            if call.starts_with("PUT") && std::mem::take(&mut *first.lock().unwrap()) {
                let mut busy = no(429, "rate_limited");
                busy.1["error"]["retry_after_ms"] = json!(4000);
                return busy;
            }
            up(call, token, body)
        });
        let a = play(&dir, &edge, Some("pt_sam"), None);
        a.write_save("progress", r#"{"level":1}"#);
        refusal_of(&a);
        std::thread::sleep(std::time::Duration::from_millis(3500));
        assert_eq!(count(&seen, "PUT"), 1);
        until("saved", || a.pending_writes() == 0);
        assert_eq!(count(&seen, "PUT"), 2);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_save_that_landed_without_an_answer_is_no_conflict() {
        // Partii stores the first write, and its answer never arrives. JavaScript writes 2.0 as 2.
        let dir = new_dir("lost");
        let cloud = Cloud::default();
        let (up, first) = (partii(cloud.clone(), false), Mutex::new(true));
        let stored = cloud.clone();
        let (edge, _) = fake(move |call, token, body| {
            let answer = up(call, token, body);
            if call.starts_with("PUT") && std::mem::take(&mut *first.lock().unwrap()) {
                put(&stored, "p_sam/progress", 1, json!({"x":2,"level":1}));
                return no(502, "internal");
            }
            answer
        });
        let a = play(&dir, &edge, Some("pt_sam"), None);
        a.write_save("progress", r#"{"level":1,"x":2.0}"#);
        refusal_of(&a);
        a.write_save("progress", r#"{"level":2,"x":2.0}"#);
        until("saved", || a.pending_writes() == 0);
        assert_eq!((a.take_save_error(), a.take_save_conflict()), (None, None));
        assert_eq!(cloud.lock().unwrap()["p_sam/progress"].1["level"], 2);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_slot_that_cant_be_stored_now_doesnt_hold_up_the_others() {
        let dir = new_dir("others");
        let cloud = Cloud::default();
        let up = partii(cloud.clone(), false);
        let (edge, seen) = fake(move |call, token, body| {
            if call.starts_with("PUT") && call.ends_with("/sick") {
                return no(500, "internal");
            }
            up(call, token, body)
        });
        let a = play(&dir, &edge, Some("pt_sam"), None);
        a.write_save("sick", "1");
        refusal_of(&a);
        for n in 1..=30 {
            a.write_save("progress", &n.to_string());
            until("saved", || a.pending_writes() == 1);
        }
        assert_eq!(cloud.lock().unwrap()["p_sam/progress"], (30, json!(30)));
        let sick = seen.lock().unwrap();
        let sick = sick.iter().filter(|l| l.contains("/sick ")).count();
        assert!(sick <= 2, "asked {sick} times");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_page_that_isnt_partiis_answer_drops_nothing() {
        // A hotel's sign-in page: 200, and no JSON of ours.
        let dir = new_dir("portal");
        let cloud = Cloud::default();
        let (up, portal) = (partii(cloud.clone(), false), Arc::new(Mutex::new(false)));
        let on = portal.clone();
        let (edge, _) = fake(move |call, token, body| {
            if *on.lock().unwrap() {
                return (200, Value::Null);
            }
            up(call, token, body)
        });
        let a = play(&dir, &edge, Some("pt_sam"), None);
        *portal.lock().unwrap() = true;
        a.write_save("progress", "1");
        refusal_of(&a);
        assert_eq!(a.pending_writes(), 1);
        assert_eq!(a.error().as_deref(), Some(TRYING));
        *portal.lock().unwrap() = false;
        until("saved", || a.pending_writes() == 0);
        assert_eq!(cloud.lock().unwrap()["p_sam/progress"].1, json!(1));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_merged_guests_refused_save_goes_along() {
        for merged in [true, false] {
            let dir = new_dir(if merged { "krw-along" } else { "krw-stays" });
            let (cloud, refused) = (Cloud::default(), Refused::default());
            let (edge, _) = refusing(cloud.clone(), merged, refused.clone());
            refused
                .lock()
                .unwrap()
                .insert("pt_guest".into(), (403, "account_needed"));
            let a = play(&dir, &edge, None, Some(merge_objects));
            a.write_save("progress", r#"{"coins":5}"#);
            refusal_of(&a);
            assert_eq!(a.pending_writes(), 1);
            a.login("email", json!({}));
            until("login", || a.take_login() == Some(Ok(())));
            assert_eq!((a.pending_writes(), a.error()), (0, None));
            assert_eq!(cloud.lock().unwrap().contains_key("p_ada/progress"), merged);
            drop(a);
            // Not merged: it waits for the guest.
            refused.lock().unwrap().clear();
            let g = play(&dir, &edge, None, None);
            assert_eq!(g.read_save("progress").is_some(), !merged);
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn a_save_that_can_never_be_stored_is_dropped_and_says_why() {
        for (status, code) in [(400, "bad_request"), (403, "server_writes")] {
            let dir = new_dir("never");
            let refused = Refused::default();
            let (edge, seen) = refusing(Cloud::default(), false, refused.clone());
            refused
                .lock()
                .unwrap()
                .insert("pt_sam".into(), (status, code));
            let a = play(&dir, &edge, Some("pt_sam"), None);
            a.write_save("progress", "{}");
            assert_eq!(refusal_of(&a).code, code);
            until("dropped", || a.pending_writes() == 0);
            assert_eq!(a.error(), None);
            drop(a);
            play(&dir, &edge, Some("pt_sam"), None);
            assert_eq!(count(&seen, "PUT"), 1);
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn a_player_refused_from_the_start_keeps_what_they_write() {
        // Banned: Partii answers 403 to everything. A revoked key: 401 to everything, the guest's too.
        for (status, code) in [(403, "banned"), (401, "unauthorized")] {
            let dir = new_dir("krw-start");
            let sam = token_for("p_sam");
            let (edge, seen) = fake(move |_, _, _| no(status, code));
            let a = launch(&dir, &edge, Some(sam.clone()));
            a.write_save("progress", r#"{"level":2}"#);
            assert_eq!(refusal_of(&a).code, code);
            assert_eq!(a.pending_writes(), 1);
            assert_eq!(a.error().as_deref(), Some(code));
            // (What comes with a start may still be under way.)
            settle(500);
            let asked = seen.lock().unwrap().len();
            std::thread::sleep(std::time::Duration::from_millis(1500));
            assert_eq!(seen.lock().unwrap().len(), asked);
            let kept = kept_on_disk(&dir);
            assert_eq!(
                (kept[0].player.as_str(), &kept[0].data),
                ("p_sam", &r#"{"level":2}"#.to_string())
            );
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn a_save_of_the_last_player_waits_for_them() {
        let dir = new_dir("krw-last");
        let cloud = Cloud::default();
        let (edge, _) = fake(partii(cloud.clone(), false));
        let a = play(&dir, &edge, None, None);
        // Queued behind the sign-in, so it's the guest's.
        a.login("email", json!({}));
        a.write_save("progress", r#"{"coins":11}"#);
        until("login", || a.take_login() == Some(Ok(())));
        assert_eq!(refusal_of(&a).code, "player_changed");
        assert_eq!((a.pending_writes(), a.error()), (0, None));
        drop(a);
        let g = play(&dir, &edge, None, None);
        assert_eq!(g.read_save("progress").as_deref(), Some(r#"{"coins":11}"#));
        assert!(!cloud.lock().unwrap().contains_key("p_ada/progress"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn an_achievement_the_game_doesnt_have_is_dropped_and_said() {
        let dir = new_dir("krw-unknown");
        let (edge, seen) = refusing(Cloud::default(), false, Refused::default());
        let a = play(&dir, &edge, Some("pt_sam"), None);
        a.unlock_achievement("unknown");
        a.unlock_achievement("first");
        until("sent", || a.take_unlocked() == ["first"]);
        let e = a.take_achievement_error().unwrap();
        assert_eq!((e.id.as_str(), e.code.as_str()), ("unknown", "not_found"));
        assert_eq!(a.take_achievement_error(), None);
        assert_eq!(a.error(), None);
        drop(a);
        play(&dir, &edge, Some("pt_sam"), None);
        assert_eq!(count(&seen, "POST /v1/games/g/achievements/unknown"), 1);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_kept_save_outlives_a_partii_that_is_down() {
        let dir = new_dir("krw-down");
        let (cloud, refused) = (Cloud::default(), Refused::default());
        let (edge, _) = refusing(cloud.clone(), false, refused.clone());
        let refuse = |status, code| {
            refused
                .lock()
                .unwrap()
                .insert("pt_sam".into(), (status, code))
        };
        refuse(401, "signed_out");
        let a = play(&dir, &edge, Some("pt_sam"), Some(merge_objects));
        a.write_save("progress", r#"{"level":9,"hat":"red"}"#);
        refusal_of(&a);
        drop(a);
        refuse(500, "internal");
        let a = play(&dir, &edge, Some("pt_sam"), Some(merge_objects));
        assert_eq!(a.pending_writes(), 1);
        // The game never saw it, so what it writes now is merged with it.
        refused.lock().unwrap().clear();
        a.write_save("progress", r#"{"level":1}"#);
        until("saved", || a.pending_writes() == 0);
        assert_eq!(
            cloud.lock().unwrap()["p_sam/progress"].1,
            json!({"level":9,"hat":"red"})
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_refused_achievement_waits_for_its_player() {
        for (status, code) in [(401, "signed_out"), (403, "banned")] {
            let dir = new_dir("krw-unlock");
            let (cloud, refused) = (Cloud::default(), Refused::default());
            let (edge, seen) = refusing(cloud.clone(), false, refused.clone());
            refused
                .lock()
                .unwrap()
                .insert("pt_sam".into(), (status, code));
            let a = play(&dir, &edge, Some("pt_sam"), None);
            a.unlock_achievement("first");
            until("says why", || a.error().is_some());
            std::thread::sleep(std::time::Duration::from_millis(1500));
            assert_eq!(count(&seen, "POST /v1/games/g/achievements/first"), 1);
            drop(a);
            let g = play(&dir, &edge, None, None);
            assert_eq!(g.error(), None);
            refused.lock().unwrap().clear();
            let a = play(&dir, &edge, Some("pt_sam"), None);
            assert_eq!(a.error(), None);
            assert_eq!(a.take_unlocked(), ["first"]);
            let got: Vec<String> = cloud.lock().unwrap().keys().cloned().collect();
            assert_eq!(got, ["p_sam/unlock/first"]);
            let _ = std::fs::remove_dir_all(dir);
        }
    }
    // ---- Saves: what's kept, and what goes over what. The first helpers know the files; the rest
    // is the public API.

    /// The files that hold what waits.
    fn waiting_files(dir: &Path) -> Vec<PathBuf> {
        let all = std::fs::read_dir(dir.join("partii-saves-g"));
        let all = all.into_iter().flatten().flatten().map(|e| e.path());
        all.filter(|p| p.extension().is_some_and(|x| x == "wait"))
            .collect()
    }

    /// From here on nothing can be written there (a full disk), or it can again.
    #[cfg(unix)]
    fn disk_full(dir: &Path, full: bool) {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::Permissions::from_mode(if full { 0o500 } else { 0o700 });
        std::fs::set_permissions(dir.join("partii-saves-g"), mode).unwrap();
    }

    fn settle(ms: u64) {
        std::thread::sleep(Duration::from_millis(ms));
    }

    /// A game's own merge: the higher level.
    fn higher(_: &str, mine: &str, theirs: &str) -> Option<String> {
        let level = |s: &str| serde_json::from_str::<Value>(s).unwrap()["level"].as_i64();
        Some(
            if level(mine) >= level(theirs) {
                mine
            } else {
                theirs
            }
            .to_string(),
        )
    }

    fn launch_with(dir: &Path, edge: &str, merge: Option<Merge>) -> Account {
        Account::start(AccountConfig {
            edge: edge.into(),
            key: Some("pk_x".into()),
            game: "g".into(),
            data_dir: dir.into(),
            slots: vec!["progress".into()],
            merge,
            analytics: false,
            ..AccountConfig::default()
        })
    }

    const MERGES: [Option<Merge>; 3] = [None, Some(merge_objects), Some(higher)];

    /// Partii that can be `down`: 503 for everything, or only for saves being written.
    fn may_fail(cloud: Cloud, all: bool) -> (String, Arc<Mutex<bool>>) {
        let (up, down) = (partii(cloud, false), Arc::new(Mutex::new(false)));
        let d = down.clone();
        let (edge, _) = fake(move |c, t, b| {
            if *d.lock().unwrap() && (all || c.starts_with("PUT")) {
                return no(503, "down");
            }
            up(c, t, b)
        });
        (edge, down)
    }

    #[test]
    fn a_new_game_begun_offline_never_replaces_progress() {
        for merge in MERGES {
            // Closed offline, and online again at the next start; or the connection is back while playing.
            for restart in [true, false] {
                let dir = new_dir("begun-offline");
                let cloud = Cloud::default();
                let (edge, down) = may_fail(cloud.clone(), true);
                let a = play(&dir, &edge, None, merge);
                a.write_save("progress", r#"{"level":50,"hat":"red"}"#);
                until("saved", || a.pending_writes() == 0);
                drop(a);
                *down.lock().unwrap() = true;
                let a = launch_with(&dir, &edge, merge);
                until("offline", || a.error().is_some());
                // The game doesn't look, and begins anew.
                a.write_save("progress", r#"{"level":1}"#);
                settle(100);
                *down.lock().unwrap() = false;
                let a = if restart {
                    drop(a);
                    play(&dir, &edge, None, merge)
                } else {
                    until("ready", || a.ready());
                    a
                };
                until("answered", || a.pending_writes() == 0);
                let want = json!({"level":50,"hat":"red"});
                assert_eq!(cloud.lock().unwrap()["p_guest/progress"].1, want);
                let mine = a.take_save_conflict().map(|c| c.contents);
                assert_eq!(mine.is_some(), merge.is_none(), "{mine:?}");
                let _ = std::fs::remove_dir_all(dir);
            }
        }
    }

    /// What went to the log.
    static WARNED: Mutex<Vec<String>> = Mutex::new(Vec::new());
    struct Warned;
    impl log::Log for Warned {
        fn enabled(&self, _: &log::Metadata) -> bool {
            true
        }
        fn log(&self, r: &log::Record) {
            WARNED.lock().unwrap().push(r.args().to_string());
        }
        fn flush(&self) {}
    }

    #[test]
    fn a_slot_written_unread_tells_its_maker_why() {
        let _ = log::set_logger(&Warned);
        log::set_max_level(log::LevelFilter::Warn);
        let dir = new_dir("why");
        let cloud = Cloud::default();
        put(&cloud, "p_guest/only-here", 7, json!({"level":50}));
        let (edge, _) = fake(partii(cloud, false));
        let a = play(&dir, &edge, None, None);
        for _ in 0..2 {
            a.write_save("only-here", r#"{"level":1}"#);
            let e = refusal_of(&a);
            assert_eq!(e.code, "conflict");
            assert!(e.message.contains(r#"read_save("only-here")"#), "{e:?}");
            // Each time to the game, once to the log.
            let said = WARNED.lock().unwrap();
            assert_eq!(said.iter().filter(|m| m.contains(&e.message)).count(), 1);
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_new_game_begun_online_without_reading_replaces_nothing() {
        for merge in MERGES {
            let dir = new_dir("begun-online");
            let cloud = Cloud::default();
            put(&cloud, "p_guest/progress", 7, json!({"level":50}));
            let (edge, _) = fake(partii(cloud.clone(), false));
            let a = play(&dir, &edge, None, merge);
            a.write_save("progress", r#"{"level":1}"#);
            until("answered", || a.pending_writes() == 0);
            let there = cloud.lock().unwrap()["p_guest/progress"].1.clone();
            assert_eq!(there, json!({"level":50}));
            // It hears so, merged or not.
            assert_eq!(a.take_save_error().is_some(), merge.is_none());
            assert_eq!(a.take_save_changed().as_deref(), Some("progress"));
            assert_eq!(a.take_save_changed(), None);
            // Once it has read it, its own saves count.
            assert_eq!(a.read_save("progress").as_deref(), Some(r#"{"level":50}"#));
            a.write_save("progress", r#"{"level":2}"#);
            until("answered", || a.pending_writes() == 0);
            let there = cloud.lock().unwrap()["p_guest/progress"].1.clone();
            assert_eq!(there, json!({"level":2}));
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn the_last_copy_is_there_offline_and_goes_by_its_player() {
        let dir = new_dir("copy");
        let cloud = Cloud::default();
        let (edge, _) = fake(partii(cloud.clone(), false));
        let a = play(&dir, &edge, None, None);
        a.write_save("progress", r#"{"level":50}"#);
        until("saved", || a.pending_writes() == 0);
        drop(a);
        let a = launch(&dir, OFFLINE, None);
        assert_eq!(a.read_save("progress").as_deref(), Some(r#"{"level":50}"#));
        drop(a);
        let b = launch(&dir, OFFLINE, Some(token_for("p_ada")));
        assert_eq!(b.read_save("progress"), None);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn two_processes_of_a_game_keep_each_others_saves() {
        for merge in MERGES {
            for slot in ["other", "progress"] {
                let dir = new_dir("two");
                let cloud = Cloud::default();
                let (edge, down) = may_fail(cloud.clone(), false);
                let b = play(&dir, &edge, None, merge);
                let a = launch_with(&dir, OFFLINE, merge);
                a.write_save("progress", r#"{"level":9}"#);
                until("kept", || !waiting_files(&dir).is_empty());
                settle(50);
                // The second one started before the first kept anything.
                *down.lock().unwrap() = true;
                b.write_save(slot, r#"{"level":2}"#);
                refusal_of(&b);
                settle(100);
                *down.lock().unwrap() = false;
                until("sent", || b.pending_writes() == 0);
                settle(100);
                drop((a, b));
                let c = play(&dir, &edge, None, merge);
                until("sent", || c.pending_writes() == 0);
                let mut all: Vec<String> = c
                    .take_save_conflict()
                    .map(|c| c.contents)
                    .into_iter()
                    .collect();
                all.extend(cloud.lock().unwrap().values().map(|s| s.1.to_string()));
                assert!(all.iter().any(|t| t == r#"{"level":9}"#), "{slot}: {all:?}");
                let _ = std::fs::remove_dir_all(dir);
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_full_disk_is_said_and_no_old_file_comes_back() {
        for merge in MERGES {
            let dir = new_dir("full");
            let cloud = Cloud::default();
            let (edge, down) = may_fail(cloud.clone(), false);
            *down.lock().unwrap() = true;
            let a = play(&dir, &edge, None, merge);
            a.write_save("progress", r#"{"level":1,"coins":5}"#);
            refusal_of(&a);
            until("kept", || !waiting_files(&dir).is_empty());
            settle(50);
            disk_full(&dir, true);
            a.write_save("progress", r#"{"level":2,"coins":50}"#);
            let mut said = Vec::new();
            until("said", || {
                said.extend(a.take_save_error().map(|e| e.code));
                said.iter().any(|c| c == "not_kept")
            });
            *down.lock().unwrap() = false;
            until("sent", || a.pending_writes() == 0);
            a.write_save("progress", r#"{"level":30,"coins":900}"#);
            until("sent", || a.pending_writes() == 0);
            drop(a);
            disk_full(&dir, false);
            let a = play(&dir, &edge, None, merge);
            until("sent", || a.pending_writes() == 0);
            let there = cloud.lock().unwrap()["p_guest/progress"].1.clone();
            assert_eq!(there, json!({"level":30,"coins":900}));
            assert_eq!((a.take_save_error(), a.take_save_conflict()), (None, None));
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn a_damaged_file_costs_one_save_and_is_said() {
        let cut: fn(String) -> String = |t| t[..t.len() - 9].to_string();
        let turned: fn(String) -> String = |t| t.replace("\\\"level\\\":", "\\\"levem\\\":");
        for damage in [cut, |_| String::new(), turned] {
            let dir = new_dir("damaged");
            let cloud = Cloud::default();
            let (edge, _) = fake(partii(cloud.clone(), false));
            let a = launch(&dir, OFFLINE, None);
            a.write_save("a", r#"{"level":9}"#);
            a.write_save("b", r#"{"level":9}"#);
            until("kept", || kept_on_disk(&dir).len() == 2);
            drop(a);
            let file = waiting_files(&dir).into_iter().max().unwrap();
            let text = damage(std::fs::read_to_string(&file).unwrap());
            std::fs::write(&file, text).unwrap();
            let a = play(&dir, &edge, None, None);
            let e = a.take_save_error().expect("said");
            assert_eq!(e.code, "damaged");
            until("sent", || a.pending_writes() == 0);
            let good = if e.slot == "a" { "b" } else { "a" };
            assert_eq!(a.read_save(&e.slot), None);
            let there = cloud.lock().unwrap().clone();
            assert_eq!(there.len(), 1);
            assert_eq!(there[&format!("p_guest/{good}")].1, json!({"level":9}));
            // Put aside for whoever wants to look, and said once.
            let mut aside = file.into_os_string();
            aside.push(".bad");
            assert!(Path::new(&aside).exists());
            drop(a);
            assert_eq!(play(&dir, &edge, None, None).take_save_error(), None);
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn an_old_save_doesnt_undo_newer_progress_with_merge_objects() {
        let dir = new_dir("old-save");
        let cloud = Cloud::default();
        let (edge, _) = fake(partii(cloud.clone(), false));
        let merge = Some(merge_objects as Merge);
        let a = play(&dir, &edge, None, merge);
        a.write_save("progress", r#"{"level":3,"coins":5}"#);
        until("saved", || a.pending_writes() == 0);
        drop(a);
        let a = launch(&dir, OFFLINE, None);
        a.read_save("progress");
        a.write_save("progress", r#"{"level":4,"coins":6,"hat":"red"}"#);
        drop(a);
        // Weeks later: the other device is at level 80.
        put(
            &cloud,
            "p_guest/progress",
            40,
            json!({"level":80,"coins":9000}),
        );
        let a = play(&dir, &edge, None, merge);
        until("sent", || a.pending_writes() == 0);
        let there = cloud.lock().unwrap()["p_guest/progress"].1.clone();
        assert_eq!(there, json!({"level":80,"coins":9000,"hat":"red"}));
        // A save made while playing on from there is the game's word again.
        a.read_save("progress");
        put(&cloud, "p_guest/progress", 50, json!({"level":80,"key":1}));
        a.write_save("progress", r#"{"level":81}"#);
        until("sent", || a.pending_writes() == 0);
        let there = cloud.lock().unwrap()["p_guest/progress"].1.clone();
        assert_eq!(there, json!({"level":81,"key":1}));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn only_partiis_own_no_drops_a_save() {
        for (status, body) in [
            (200, json!({})),
            (404, json!({"message":"no route"})),
            (400, json!({"error":"bad gateway"})),
            (403, json!({"error":"blocked"})),
            (
                400,
                json!({"ok":false,"error":{"code":"something_new","message":"?"}}),
            ),
        ] {
            let dir = new_dir("not-partii");
            let up = partii(Cloud::default(), false);
            let b2 = body.clone();
            let (edge, _) = fake(move |c, t, b| {
                if c.starts_with("PUT") {
                    return (status, b2.clone());
                }
                up(c, t, b)
            });
            let a = play(&dir, &edge, None, None);
            a.write_save("progress", r#"{"level":9}"#);
            refusal_of(&a);
            assert!(a.save_waits("progress"), "{status} {body}");
            assert_eq!(a.read_save("progress").as_deref(), Some(r#"{"level":9}"#));
            let _ = std::fs::remove_dir_all(dir);
        }
        for code in ["bad_request", "server_writes", "not_found"] {
            let dir = new_dir("partii-says-no");
            let up = partii(Cloud::default(), false);
            let (edge, _) = fake(move |c, t, b| {
                if c.starts_with("PUT") {
                    return no(400, code);
                }
                up(c, t, b)
            });
            let a = play(&dir, &edge, None, None);
            a.write_save("progress", r#"{"level":9}"#);
            assert_eq!(refusal_of(&a).code, code);
            assert_eq!(a.pending_writes(), 0);
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_sign_in_without_a_token_is_none_and_nothing_spins() {
        let dir = new_dir("no-token");
        let up = partii(Cloud::default(), false);
        let (edge, _) = fake(move |c, t, b| {
            if c.ends_with("/unlock") {
                return no(503, "down");
            } else if c.ends_with("/login") {
                return (200, json!({"ok":true}));
            }
            up(c, t, b)
        });
        let a = play(&dir, &edge, None, None);
        a.unlock_achievement("x");
        until("tried", || a.error().is_some());
        a.login("email", json!({"email":"a@example.com","code":"123456"}));
        let mut done = None;
        until("answered", || {
            done = a.take_login();
            done.is_some()
        });
        assert!(done.unwrap().is_err());
        assert_eq!(a.player_id().as_deref(), Some("p_guest"));
        // Past the next try, the account's threads rest (a spinning one is busy in every second).
        settle(2500);
        let ticks = || -> HashMap<PathBuf, u64> {
            let all = std::fs::read_dir("/proc/self/task").unwrap().flatten();
            let of = |p: PathBuf| {
                let name = std::fs::read_to_string(p.join("comm")).ok()?;
                let stat = std::fs::read_to_string(p.join("stat")).ok()?;
                let v = stat.rsplit(')').next()?.split_whitespace().skip(11);
                let spent = v.take(2).filter_map(|n| n.parse::<u64>().ok()).sum();
                name.starts_with("partii-account").then_some((p, spent))
            };
            all.filter_map(|t| of(t.path())).collect()
        };
        let second = || {
            let before = ticks();
            settle(1000);
            let spent = |(p, t): (PathBuf, u64)| t.saturating_sub(*before.get(&p)?).into();
            ticks().into_iter().filter_map(spent).max().unwrap_or(0u64)
        };
        let least = (0..3).map(|_| second()).min().unwrap();
        assert!(least < 40, "{least}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[cfg(unix)]
    #[test]
    fn achievements_go_once_when_their_file_cant_be_written() {
        use std::os::unix::fs::PermissionsExt;
        let mode =
            |p: &Path, m| std::fs::set_permissions(p, std::fs::Permissions::from_mode(m)).unwrap();
        let dir = new_dir("queue-ro");
        let a = launch(&dir, OFFLINE, None);
        a.unlock_achievement("x");
        a.unlock_achievement("y");
        let file = dir.join("partii-achievements-g.json");
        until("queued", || read_queue(&file).len() == 2);
        drop(a);
        let (edge, seen) = fake(unlocks(Default::default(), None, false));
        // Everything this start needs is there already.
        drop(play(&new_dir("warm"), &edge, None, None));
        std::fs::create_dir_all(dir.join("partii-saves-g")).unwrap();
        mode(&file, 0o444);
        mode(&dir, 0o555);
        let a = launch(&dir, &edge, None);
        until("ready", || a.ready());
        a.unlock_achievement("z");
        settle(1500);
        assert_eq!(count(&seen, "POST /v1/games/g/achievements/"), 3);
        assert_eq!(a.take_unlocked().len(), 3);
        mode(&dir, 0o755);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_revision_at_the_top_of_its_range() {
        let dir = new_dir("top");
        let up = partii(Cloud::default(), false);
        let (edge, _) = fake(move |c, t, b| {
            if !c.starts_with("PUT") {
                return up(c, t, b);
            }
            if b["base_rev"] == json!(i64::MAX) {
                return (200, json!({"ok":true}));
            }
            let mut r = no(409, "conflict");
            r.1["theirs"] = json!({"rev": i64::MAX, "data": {}});
            r
        });
        let a = play(&dir, &edge, None, Some(merge_objects));
        for level in ["1", "2"] {
            a.write_save("progress", level);
            until("answered", || a.pending_writes() == 0);
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_save_that_never_gets_through_is_said_and_rests() {
        let dir = new_dir("slow");
        let up = partii(Cloud::default(), false);
        let (edge, seen) = fake(move |c, t, b| {
            if c.starts_with("PUT") {
                settle(call_limit().as_millis() as u64 + 200);
            }
            up(c, t, b)
        });
        let a = play(&dir, &edge, None, None);
        a.write_save("progress", r#"{"level":9}"#);
        let mut codes = Vec::new();
        let end = Instant::now() + Duration::from_secs(20);
        while !codes.iter().any(|c| c == "too_slow") {
            assert!(Instant::now() < end, "{codes:?}");
            codes.extend(a.take_save_error().map(|e| e.code));
            settle(20);
        }
        let tries = count(&seen, "PUT");
        settle(4000);
        assert_eq!((count(&seen, "PUT"), a.pending_writes()), (tries, 1));
        assert!(a.error().unwrap().starts_with("Not saved yet"));
        assert_eq!(a.read_save("progress").as_deref(), Some(r#"{"level":9}"#));
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Tests that measure milliseconds don't run next to the one with all the threads.
    static QUIET: Mutex<()> = Mutex::new(());

    #[test]
    fn a_big_save_doesnt_hold_up_the_frame() {
        let _quiet = QUIET.lock().unwrap_or_else(|p| p.into_inner());
        let dir = new_dir("frame");
        let (edge, _) = fake(partii(Cloud::default(), false));
        let a = play(&dir, &edge, None, None);
        let many: Vec<String> = (0..180_000).map(|i| i.to_string()).collect();
        a.write_save("progress", &json!({ "d": many }).to_string());
        let mut worst = Duration::ZERO;
        until("saved", || {
            for _ in 0..10 {
                let t = Instant::now();
                let _ = a.error();
                worst = worst.max(t.elapsed());
            }
            a.pending_writes() == 0
        });
        assert!(worst < Duration::from_millis(50), "{worst:?}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[cfg(unix)]
    #[test]
    fn whats_kept_is_the_owners_and_not_forever() {
        use std::os::unix::fs::PermissionsExt;
        let dir = new_dir("private");
        let saves = dir.join("partii-saves-g");
        let files = || -> Vec<PathBuf> {
            let all = std::fs::read_dir(&saves).unwrap().flatten();
            all.map(|e| e.path())
                .filter(|p| p.extension().is_some_and(|x| x == "wait" || x == "seen"))
                .collect()
        };
        for player in ["p_sam", "p_ada"] {
            let a = launch(&dir, OFFLINE, Some(token_for(player)));
            // Its first try is over: nothing of it writes the file again later.
            until("offline", || a.error().is_some());
            a.write_save("progress", r#"{"level":1}"#);
        }
        assert_eq!(files().len(), 2);
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&saves), 0o700);
        assert!(files().iter().all(|f| mode(f) == 0o600));
        // Sam plays every day until day 60, Ada never again.
        let day = |n: u64| std::time::SystemTime::now() + Duration::from_secs(n * 86_400);
        let store = files_of(&dir);
        let left = |player: &str, n: u64| {
            store.tidy(player, day(n));
            files()
                .iter()
                .filter(|p| p.extension().is_some_and(|x| x == "wait"))
                .count()
        };
        assert_eq!(left("p_sam", 60), 2);
        // After 90 days once more, a week later: Ada's is gone.
        assert_eq!([89, 91, 97].map(|n| left("p_sam", n)), [2, 2, 2]);
        assert_eq!([98, 99].map(|n| left("p_sam", n)), [1, 1]);
        // The 90 days begin when Sam doesn't play here any more: on day 99.
        assert_eq!([188, 190, 196].map(|n| left("p_eve", n)), [1, 1, 1]);
        let sam = launch(&dir, OFFLINE, Some(token_for("p_sam")));
        assert_eq!(sam.read_save("progress").as_deref(), Some(r#"{"level":1}"#));
        drop(sam);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn forget_player_leaves_nothing_of_them() {
        let dir = new_dir("forget");
        let (cloud, refused) = (Cloud::default(), Refused::default());
        let (edge, _) = refusing(cloud.clone(), false, refused.clone());
        let g = play(&dir, &edge, None, None);
        g.write_save("progress", r#"{"who":"guest"}"#);
        until("saved", || g.pending_writes() == 0);
        drop(g);
        let a = play(&dir, &edge, Some("pt_sam"), None);
        a.write_save("progress", r#"{"diary":1}"#);
        until("saved", || a.pending_writes() == 0);
        refuse(&refused, 401, "signed_out");
        a.write_save("notes", r#"{"diary":2}"#);
        refusal_of(&a);
        a.unlock_achievement("first");
        a.forget_player();
        assert_eq!((a.pending_writes(), a.read_save("progress")), (0, None));
        // Nothing comes back, whatever was under way.
        a.write_save("progress", r#"{"diary":3}"#);
        a.refresh();
        settle(300);
        drop(a);
        settle(100);
        let mut all = vec![dir.clone()];
        while let Some(p) = all.pop() {
            if p.is_dir() {
                all.extend(std::fs::read_dir(p).unwrap().flatten().map(|e| e.path()));
            } else {
                let text = String::from_utf8_lossy(&std::fs::read(&p).unwrap()).into_owned();
                assert!(
                    !text.contains("diary") && !text.contains("p_sam"),
                    "{p:?}: {text}"
                );
            }
        }
        let g = launch(&dir, OFFLINE, None);
        assert_eq!(
            g.read_save("progress").as_deref(),
            Some(r#"{"who":"guest"}"#)
        );
        let _ = std::fs::remove_dir_all(dir);
    }
    /// Not a test of its own: the other process of `another_process_waits_for_the_lock`.
    #[test]
    fn holds_the_lock_for_another_test() {
        let Ok(dir) = std::env::var("PARTII_TEST_LOCK") else {
            return;
        };
        let _one = files_of(Path::new(&dir))
            .locked(Duration::from_secs(2))
            .expect("the lock");
        std::fs::write(Path::new(&dir).join("held"), "").unwrap();
        settle(60_000);
    }

    #[test]
    fn another_process_waits_for_the_lock() {
        let dir = new_dir("lock");
        let mut other = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "tests::holds_the_lock_for_another_test"])
            .env("PARTII_TEST_LOCK", &dir)
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        until("held", || dir.join("held").exists());
        let store = files_of(&dir);
        // It's kept out for as long as it waits, and no longer.
        let start = Instant::now();
        assert!(
            store.locked(Duration::from_secs(2)).is_none(),
            "two at once"
        );
        assert!(start.elapsed() >= Duration::from_secs(2));
        // A process that's killed leaves no lock behind.
        other.kill().unwrap();
        other.wait().unwrap();
        assert!(
            store.locked(Duration::from_secs(2)).is_some(),
            "still locked"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_file_is_whole_while_its_replaced() {
        let dir = new_dir("whole");
        let file = dir.join("x.wait");
        let text = |n: usize| format!("{n}\n").repeat(20_000);
        saves::write_whole(&file, &text(0)).unwrap();
        let (f, over) = (file.clone(), Arc::new(Mutex::new(false)));
        let done = over.clone();
        let reader = std::thread::spawn(move || {
            let mut reads = 0;
            while !*done.lock().unwrap() {
                let t = std::fs::read_to_string(&f).expect("there at all times");
                let first = t.lines().next().unwrap().to_string();
                assert_eq!(t.lines().count(), 20_000);
                assert!(t.lines().all(|l| l == first), "two saves in one file");
                reads += 1;
            }
            reads
        });
        let wrote: Vec<_> = (1..200)
            .map(|n| saves::write_whole(&file, &text(n)))
            .collect();
        *over.lock().unwrap() = true;
        assert!(reader.join().unwrap() > 0);
        assert!(wrote.iter().all(Result::is_ok), "{wrote:?}");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), text(199));
        assert_eq!(
            std::fs::read_dir(&dir).unwrap().count(),
            1,
            "nothing left over"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Windows: another program (a virus scanner, a backup) has the file open for itself alone.
    #[cfg(windows)]
    #[test]
    fn a_file_held_by_another_program_is_said_and_written_later() {
        use std::os::windows::fs::OpenOptionsExt;
        let dir = new_dir("held");
        let (edge, down) = may_fail(Cloud::default(), false);
        *down.lock().unwrap() = true;
        let a = play(&dir, &edge, None, None);
        a.write_save("progress", r#"{"level":1}"#);
        refusal_of(&a);
        a.files_done();
        let mut o = std::fs::OpenOptions::new();
        let file = waiting_files(&dir).pop().unwrap();
        let held = o.read(true).share_mode(0).open(file).unwrap();
        a.write_save("progress", r#"{"level":2}"#);
        until("said", || {
            a.take_save_error().is_some_and(|e| e.code == "not_kept")
        });
        drop(held);
        until("written", || {
            kept_on_disk(&dir)
                .iter()
                .any(|k| k.data == r#"{"level":2}"#)
        });
        let _ = std::fs::remove_dir_all(dir);
    }
    #[test]
    fn a_slot_that_is_only_written_goes_on_being_saved() {
        for merge in MERGES {
            let dir = new_dir("only-written");
            let cloud = Cloud::default();
            let (edge, down) = may_fail(cloud.clone(), false);
            let start = |edge: &str| {
                Account::start(AccountConfig {
                    edge: edge.into(),
                    key: Some("pk_x".into()),
                    game: "g".into(),
                    data_dir: dir.clone(),
                    merge,
                    last_write_wins: vec!["settings".into()],
                    analytics: false,
                    ..AccountConfig::default()
                })
            };
            let there = || cloud.lock().unwrap()["p_guest/settings"].1.clone();
            for n in 1..=9 {
                let a = start(&edge);
                until("ready", || a.ready());
                a.write_save("settings", &json!({ "volume": n }).to_string());
                until("saved", || a.pending_writes() == 0);
                assert_eq!(there(), json!({ "volume": n }));
                assert_eq!((a.take_save_error(), a.take_save_changed()), (None, None));
                assert_eq!(a.take_save_conflict(), None);
            }
            // Another device wrote, and this one waited: it's still the last that counts.
            *down.lock().unwrap() = true;
            let a = start(&edge);
            until("ready", || a.ready());
            a.write_save("settings", r#"{"volume":10}"#);
            refusal_of(&a);
            drop(a);
            put(
                &cloud,
                "p_guest/settings",
                40,
                json!({"volume":3,"dark":true}),
            );
            *down.lock().unwrap() = false;
            let a = start(&edge);
            a.write_save("settings", r#"{"volume":11}"#);
            until("saved", || a.ready() && a.pending_writes() == 0);
            assert_eq!(there(), json!({"volume":11}));
            assert_eq!(a.take_save_conflict(), None);
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    /// The game's loop of `read_save`'s docs, on a new device: it reads before the sign-in is through.
    #[test]
    fn a_game_that_read_too_early_is_told_to_read_again() {
        for merge in MERGES {
            // The slot is named in the config, or not.
            for named in [true, false] {
                let dir = new_dir("too-early");
                let cloud = Cloud::default();
                put(&cloud, "p_guest/progress", 7, json!({"level":5}));
                let up = partii(cloud.clone(), false);
                let (edge, _) = fake(move |c, t, b| {
                    settle(20);
                    up(c, t, b)
                });
                let a = Account::start(AccountConfig {
                    edge,
                    key: Some("pk_x".into()),
                    game: "g".into(),
                    data_dir: dir.clone(),
                    slots: named.then(|| "progress".to_string()).into_iter().collect(),
                    merge,
                    analytics: false,
                    ..AccountConfig::default()
                });
                assert_eq!(a.read_save("progress"), None);
                until("told", || {
                    a.take_save_changed().as_deref() == Some("progress")
                });
                assert_eq!(a.read_save("progress").as_deref(), Some(r#"{"level":5}"#));
                for level in [6, 7, 8] {
                    a.write_save("progress", &json!({ "level": level }).to_string());
                    until("saved", || a.pending_writes() == 0);
                    assert_eq!((a.take_save_error(), a.take_save_changed()), (None, None));
                }
                let there = cloud.lock().unwrap()["p_guest/progress"].1.clone();
                assert_eq!(there, json!({"level":8}));
                let _ = std::fs::remove_dir_all(dir);
            }
        }
    }

    #[test]
    fn what_was_stored_differently_is_said_and_a_new_device_isnt() {
        let dir = new_dir("differently");
        let cloud = Cloud::default();
        let (edge, _) = fake(partii(cloud.clone(), false));
        // Nothing there, read too early or not: no news.
        let a = launch_with(&dir, &edge, Some(merge_objects));
        assert_eq!(a.read_save("progress"), None);
        until("ready", || a.ready());
        a.write_save("progress", r#"{"a":1}"#);
        until("saved", || a.pending_writes() == 0);
        assert_eq!(a.take_save_changed(), None);
        // Another device wrote: it's in what's stored now, and the game's next save knows nothing of it.
        put(&cloud, "p_guest/progress", 9, json!({"b":2}));
        for n in 2..4 {
            a.write_save("progress", &json!({ "a": n }).to_string());
            until("saved", || a.pending_writes() == 0);
            assert_eq!(a.take_save_changed().as_deref(), Some("progress"));
        }
        assert_eq!(a.read_save("progress").as_deref(), Some(r#"{"a":3,"b":2}"#));
        a.write_save("progress", r#"{"a":4}"#);
        until("saved", || a.pending_writes() == 0);
        assert_eq!(a.take_save_changed(), None);
        drop(a);
        // The next start, offline first: the copy is old by the time Partii answers.
        put(&cloud, "p_guest/progress", 20, json!({"c":3}));
        let a = launch_with(&dir, &edge, Some(merge_objects));
        a.read_save("progress");
        until("told", || a.take_save_changed().is_some());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_lock_somebody_else_holds_doesnt_hold_up_the_game() {
        let _quiet = QUIET.lock().unwrap_or_else(|p| p.into_inner());
        let dir = new_dir("held-lock");
        drop(launch(&dir, OFFLINE, Some(token_for("p_sam"))));
        settle(100);
        let store = files_of(&dir);
        let one = store.locked(Duration::from_secs(2)).expect("the lock");
        let quick = |what: &str, start: Instant| {
            assert!(
                start.elapsed() < Duration::from_millis(350),
                "{what}: {:?}",
                start.elapsed()
            );
        };
        let t = Instant::now();
        let a = launch(&dir, OFFLINE, Some(token_for("p_sam")));
        quick("start", t);
        let t = Instant::now();
        a.write_save("progress", r#"{"level":9}"#);
        a.read_save("progress");
        quick("write and read", t);
        // It gets there without the lock too, and is gone again after forget_player.
        until("kept", || !waiting_files(&dir).is_empty());
        a.write_save("progress", r#"{"level":10}"#);
        let t = Instant::now();
        a.forget_player();
        quick("forget_player", t);
        until("nothing to write", || {
            on_disk(&a.st, Duration::ZERO) && waiting_files(&dir).is_empty()
        });
        let t = Instant::now();
        drop(a);
        quick("the end", t);
        drop(one);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_folder_that_cant_be_locked_is_used_at_once() {
        let dir = new_dir("no-lock");
        // Where the lock's file goes there's a folder.
        std::fs::create_dir_all(dir.join("partii-saves-g/lock")).unwrap();
        let t = Instant::now();
        let a = launch(&dir, OFFLINE, None);
        a.write_save("progress", r#"{"level":9}"#);
        until("kept", || !waiting_files(&dir).is_empty());
        assert!(
            t.elapsed() < Duration::from_millis(1000),
            "{:?}",
            t.elapsed()
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_wrong_clock_deletes_nothing() {
        let days = |n: u64| Duration::from_secs(n * 86_400);
        let now = std::time::SystemTime::now();
        let dir = new_dir("clock");
        launch(&dir, OFFLINE, Some(token_for("p_sam"))).write_save("progress", "1");
        until("kept", || waiting_files(&dir).len() == 1);
        settle(100);
        let store = files_of(&dir);
        let sams = waiting_files(&dir).pop().unwrap();
        let written = |at| {
            let f = std::fs::OpenOptions::new()
                .append(true)
                .open(&sams)
                .unwrap();
            f.set_modified(at).unwrap();
        };
        // Written while the clock said 1970, or next year: it counts from today.
        for at in [std::time::UNIX_EPOCH + days(1), now + days(365)] {
            written(at);
            store.tidy("p_ada", now);
            assert!(sams.exists());
            let since = sams.metadata().unwrap().modified().unwrap();
            assert!(since <= now && since + Duration::from_secs(5) > now);
        }
        // The clock is a year ahead for a day, and right again.
        store.tidy("p_ada", now + days(365));
        store.tidy("p_ada", now + days(366));
        assert!(sams.exists());
        store.tidy("p_ada", now + days(1));
        store.tidy("p_ada", now + days(91));
        assert!(sams.exists(), "the look that was wrong doesn't count");
        store.tidy("p_ada", now + days(99));
        assert!(!sams.exists());
        assert_eq!(
            std::fs::read_dir(sams.parent().unwrap()).unwrap().count(),
            1,
            "the lock"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_save_under_way_doesnt_come_back_after_forget_player() {
        let dir = new_dir("under-way");
        let up = partii(Cloud::default(), false);
        let (edge, _) = fake(move |c, t, b| {
            if c.starts_with("PUT") {
                settle(500);
            }
            up(c, t, b)
        });
        let a = play(&dir, &edge, Some("pt_sam"), None);
        a.write_save("progress", r#"{"diary":1}"#);
        settle(200);
        a.forget_player();
        settle(1000);
        assert_eq!((a.read_save("progress"), a.save_rev("progress")), (None, 0));
        assert_eq!(a.take_save_changed(), None);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_save_that_lost_stays_until_the_game_is_done_with_it() {
        let dir = new_dir("until-done");
        let cloud = Cloud::default();
        put(&cloud, "p_guest/progress", 5, json!({"level":1}));
        let (edge, _) = fake(partii(cloud.clone(), false));
        let a = play(&dir, &edge, None, None);
        a.write_save("progress", r#"{"level":2}"#);
        refusal_of(&a);
        let mine = a.take_save_conflict().unwrap();
        assert_eq!(
            (mine.contents.as_str(), a.take_save_conflict()),
            (r#"{"level":2}"#, None)
        );
        drop(a);
        // Closed before the player chose: it's asked again.
        let a = play(&dir, &edge, None, None);
        assert_eq!(a.take_save_conflict(), Some(mine));
        a.save_conflict_done("progress");
        drop(a);
        let a = play(&dir, &edge, None, None);
        assert_eq!(a.take_save_conflict(), None);
        // Not taken yet: writing on doesn't throw it away unseen.
        a.write_save("progress", r#"{"level":3}"#);
        refusal_of(&a);
        a.read_save("progress");
        a.write_save("progress", r#"{"level":4}"#);
        until("saved", || a.pending_writes() == 0);
        assert_eq!(a.take_save_conflict().unwrap().contents, r#"{"level":3}"#);
        a.write_save("progress", r#"{"level":5}"#);
        until("saved", || a.pending_writes() == 0);
        a.save_conflict_done("progress");
        until("gone", || kept_on_disk(&dir).is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn autosaving_while_the_player_chooses_keeps_both() {
        // As the game wrote it, and as a game that read and wrote the JSON anew has it.
        for mine_again in [
            r#"{"level":9,"hat":"red"}"#,
            r#"{ "hat": "red", "level": 9.0 }"#,
        ] {
            for restart in [false, true] {
                let dir = new_dir("choosing");
                let cloud = Cloud::default();
                let (edge, _) = fake(partii(cloud.clone(), false));
                let a = launch(&dir, OFFLINE, None);
                a.write_save("progress", r#"{"level":9,"hat":"red"}"#);
                a.files_done();
                drop(a);
                put(&cloud, "p_guest/progress", 5, json!({"level":5}));
                let mut a = play(&dir, &edge, None, None);
                until("answered", || a.pending_writes() == 0);
                assert_eq!(a.read_save("progress").as_deref(), Some(r#"{"level":5}"#));
                let mine = a.take_save_conflict().unwrap();
                assert_eq!(mine.contents, r#"{"level":9,"hat":"red"}"#);
                // The question is on the screen, and the game goes on saving.
                for level in [5, 6, 7] {
                    a.write_save("progress", &json!({ "level": level }).to_string());
                    until("saved", || a.pending_writes() == 0);
                }
                assert_eq!(a.take_save_conflict(), None);
                if restart {
                    a.files_done();
                    drop(a);
                    a = play(&dir, &edge, None, None);
                    assert_eq!(a.take_save_conflict(), Some(mine));
                }
                a.write_save("progress", mine_again);
                until("saved", || a.pending_writes() == 0);
                let there = cloud.lock().unwrap()["p_guest/progress"].1.clone();
                assert_eq!(there["level"].as_f64(), Some(9.0));
                assert_eq!((a.take_save_error(), a.take_save_conflict()), (None, None));
                until("gone", || kept_on_disk(&dir).is_empty());
                drop(a);
                let a = play(&dir, &edge, None, None);
                assert_eq!(a.take_save_conflict(), None);
                let _ = std::fs::remove_dir_all(dir);
            }
        }
    }

    /// Partii, with this `kept` in the answer to every sign-in (none: null).
    fn keeping(
        kept: Arc<Mutex<Value>>,
    ) -> impl Fn(&str, &str, &Value) -> (u16, Value) + Send + 'static {
        let rest = partii(Cloud::default(), false);
        move |call, token, body| match call {
            "POST /v1/players/login" => {
                if body["code"] == "wrong" {
                    return no(400, "bad_code");
                }
                let (status, mut v) = rest(call, token, body);
                let kept = kept.lock().unwrap().clone();
                if !kept.is_null() {
                    v["guest_kept"] = json!(true);
                    v["kept"] = kept;
                }
                (status, v)
            }
            "POST /v1/players/steam/openid/start" => (
                200,
                json!({ "ok": true, "url": "http://127.0.0.1:9/x", "poll": "x" }),
            ),
            "POST /v1/players/steam/openid/poll" => {
                let mut v = json!({ "ok": true, "status": "done", "player_token": "pt_ada", "merged": false,
                    "player": { "id": "p_ada", "providers": ["steam"] } });
                v["kept"] = kept.lock().unwrap().clone();
                (200, v)
            }
            _ => rest(call, token, body),
        }
    }

    #[test]
    fn a_sign_in_says_that_the_other_player_stays_apart() {
        let dir = new_dir("apart");
        let kept = Arc::new(Mutex::new(Value::Null));
        let (edge, _) = fake(keeping(kept.clone()));
        let a = play(&dir, &edge, None, None);
        assert_eq!(a.take_kept(), None);
        let sign_in = |answer: Value| {
            *kept.lock().unwrap() = answer;
            a.login("email", json!({ "email": "ada@example.com", "code": "1" }));
            until("login", || a.take_login() == Some(Ok(())));
        };
        let got = || a.take_kept().map(|k| (k.why, k.message));
        let some = |why: &str, message: &str| Some((why.to_string(), message.to_string()));

        // Once.
        sign_in(json!({ "why": "signin", "message": "The other player stays its own." }));
        assert_eq!(got(), some("signin", "The other player stays its own."));
        assert_eq!(got(), None);
        // A reason nobody has heard of, with more in it: handed on.
        sign_in(json!({ "why": "moon_phase", "message": "Not today.", "ticket": { "a": [1] } }));
        assert_eq!(got(), some("moon_phase", "Not today."));
        // Not read: the next sign-in clears it at once, whether it works or not.
        sign_in(json!({ "why": "family", "message": "Stays here." }));
        a.login("email", json!({ "code": "wrong" }));
        assert_eq!(got(), None);
        until("refused", || matches!(a.take_login(), Some(Err(_))));
        assert_eq!(got(), None);
        sign_in(json!({ "why": "family", "message": "Stays here." }));
        sign_in(Value::Null);
        assert_eq!(got(), None);
        // Half of it, or something else altogether: the sign-in stands.
        let words = "The player you had here stays a player of its own.";
        sign_in(json!({ "why": "signin" }));
        assert_eq!(got(), some("signin", words));
        sign_in(json!({ "why": 7, "message": "Stays here." }));
        assert_eq!(got(), some("", "Stays here."));
        for odd in [
            json!({}),
            json!("signin"),
            json!([1]),
            json!(true),
            json!({ "message": null }),
        ] {
            sign_in(odd);
            assert_eq!(got(), None);
        }
        // Nor for whoever plays after a sign-out.
        sign_in(json!({ "why": "family", "message": "Stays here." }));
        a.forget_player();
        assert_eq!(got(), None);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn so_does_a_sign_in_in_the_browser() {
        let dir = new_dir("apart-web");
        let kept = Arc::new(Mutex::new(json!({ "why": "signin", "message": "Stays." })));
        let (edge, _) = fake(keeping(kept.clone()));
        let a = play(&dir, &edge, None, None);
        a.steam_browser_login();
        until("login", || a.take_login() == Some(Ok(())));
        assert_eq!(a.take_kept().unwrap().message, "Stays.");
        a.login("steam", json!({ "ticket": "00" }));
        until("login", || a.take_login() == Some(Ok(())));
        // Not read, and the browser again.
        a.steam_browser_login();
        assert_eq!(a.take_kept(), None);
        *kept.lock().unwrap() = Value::Null;
        until("login", || a.take_login() == Some(Ok(())));
        assert_eq!(a.take_kept(), None);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// The launcher's ticket is in the environment, which is the whole process's: in one of its own.
    #[test]
    fn so_does_a_start_from_the_launcher() {
        if std::env::var("PARTII_LAUNCH_TICKET").is_err() {
            let me = std::env::current_exe().unwrap();
            let done = std::process::Command::new(me)
                .args(["--exact", "tests::so_does_a_start_from_the_launcher"])
                .env("PARTII_LAUNCH_TICKET", "lt_x")
                .output()
                .unwrap();
            let said = String::from_utf8_lossy(&done.stdout);
            assert!(done.status.success() && said.contains("1 passed"), "{said}");
            return;
        }
        let dir = new_dir("apart-launch");
        let kept = Arc::new(Mutex::new(json!({ "why": "family", "message": "Stays." })));
        let (edge, _) = fake(keeping(kept));
        let a = play(&dir, &edge, None, None);
        assert_eq!(a.player_id().as_deref(), Some("p_ada"));
        assert_eq!(a.take_kept().unwrap().why, "family");
        assert_eq!((a.take_kept(), a.take_login()), (None, None));
        let _ = std::fs::remove_dir_all(dir);
    }

    // ---- Signed out in the middle of a game.

    /// Partii with sign-ins that end. A name with a digit is a guest, any other an account.
    #[derive(Default)]
    struct World {
        cloud: Cloud,
        /// Whose this device is: what playersGuest answers.
        device: Option<String>,
        guests: u32,
        tokens: u32,
        /// token -> why it's refused
        over: HashMap<String, Value>,
        /// The next new guest takes this one's place.
        swept: Option<String>,
        /// new guest -> the one whose place it has
        replaces: HashMap<String, String>,
        /// guest -> the account they joined
        joined: HashMap<String, String>,
        /// Who signs in through Steam's page, and the guest whose token opened it.
        steam: Option<&'static str>,
        steam_guest: Option<String>,
        /// playersGuest answers 503.
        guest_down: bool,
        /// Guests who are accounts now, with the same id.
        made: std::collections::HashSet<String>,
        /// The next sign-in happens, and its answer never arrives.
        lose: bool,
        /// playersGuest names a guest who joined, to whoever has their token.
        names: bool,
        /// What playersBuyStatus answers, whoever asks.
        buy: Option<Value>,
    }

    type Shared = Arc<Mutex<World>>;

    fn gone() -> Value {
        json!({ "code": "unauthorized", "message": "this player no longer exists", "reason": "player_gone" })
    }

    fn expired() -> Value {
        json!({ "code": "unauthorized", "message": "this sign-in was ended", "reason": "session_expired" })
    }

    impl World {
        fn is_guest(&self, name: &str) -> bool {
            name.ends_with(|c: char| c.is_ascii_digit()) && !self.made.contains(name)
        }
        fn player(&self, name: &str) -> Value {
            let guest = self.is_guest(name);
            let providers = if guest {
                json!(["device"])
            } else {
                json!(["email", "device"])
            };
            json!({ "id": format!("p_{name}"), "providers": providers })
        }
        fn token(&mut self, name: &str) -> String {
            self.tokens += 1;
            format!("pt_{name}.{}", self.tokens)
        }
        fn end(&mut self, name: &str, why: Value) {
            for n in 0..=self.tokens {
                self.over.insert(format!("pt_{name}.{n}"), why.clone());
            }
            self.over.insert(stored(name), why);
        }
        /// The guest becomes part of the account, with this device and what Partii has of them.
        fn join(&mut self, guest: &str, who: &str, why: Value) {
            self.end(guest, why);
            if self.device.as_deref() == Some(guest) {
                self.device = Some(who.into());
            }
            self.joined.insert(guest.into(), who.into());
            let mut cloud = self.cloud.lock().unwrap();
            let of = format!("p_{guest}/");
            let theirs = Vec::from_iter(cloud.keys().filter(|k| k.starts_with(&of)).cloned());
            for key in theirs {
                let v = cloud.remove(&key).unwrap();
                cloud
                    .entry(key.replace(&of, &format!("p_{who}/")))
                    .or_insert(v);
            }
        }
        /// As it is now, for a start after the power went.
        fn copy(&self) -> World {
            let cloud = self.cloud.lock().unwrap().clone();
            World {
                cloud: Arc::new(Mutex::new(cloud)),
                device: self.device.clone(),
                guests: self.guests,
                tokens: self.tokens,
                over: self.over.clone(),
                swept: self.swept.clone(),
                replaces: self.replaces.clone(),
                joined: self.joined.clone(),
                made: self.made.clone(),
                ..World::default()
            }
        }
    }

    /// The token a game kept of this player.
    fn stored(name: &str) -> String {
        claims_token(json!({ "pid": format!("p_{name}"), "g": 1 }))
    }

    /// Sign out everywhere, from another device: every token of theirs ends, this device comes off.
    fn sign_out(w: &Shared, name: &str) {
        let mut w = w.lock().unwrap();
        w.end(name, expired());
        if w.device.as_deref() == Some(name) {
            w.device = None;
        }
    }

    fn world(w: &Shared) -> (String, Arc<Mutex<Vec<String>>>) {
        fake(answers_of(w))
    }

    fn answers_of(w: &Shared) -> impl Fn(&str, &str, &Value) -> (u16, Value) + Send + 'static {
        let w = w.clone();
        let up = partii(w.lock().unwrap().cloud.clone(), false);
        move |call, token, body| {
            let mut w = w.lock().unwrap();
            let name = |t: &str| {
                if let Some(id) = token_player(t) {
                    return id.trim_start_matches("p_").to_string();
                }
                t.trim_start_matches("pt_")
                    .split('.')
                    .next()
                    .unwrap()
                    .to_string()
            };
            if call == "POST /v1/players/guest" {
                if w.guest_down {
                    return no(503, "down");
                }
                let created = w.device.is_none();
                if created {
                    w.guests += 1;
                    w.device = Some(format!("guest{}", w.guests));
                }
                let who = w.device.clone().unwrap();
                if let Some(old) = w.swept.take().filter(|_| created) {
                    w.replaces.insert(who.clone(), old);
                }
                let replaces = w.replaces.get(&who).cloned();
                let old = body["player_token"].as_str().map(&name);
                let from = old.filter(|g| w.names && w.joined.get(g) == Some(&who));
                let from = from.map(|g| format!("p_{g}"));
                let t = w.token(&who);
                return (
                    200,
                    json!({ "ok": true, "player": w.player(&who), "player_token": t,
                    "created": created, "replaces_guest": replaces, "merged_from": from }),
                );
            }
            let over = w.over.get(token).cloned();
            if call == "POST /v1/players/login" {
                let who = body["who"].as_str().unwrap().to_string();
                let (guest, live) = (name(token), over.is_none());
                let guest = Some(guest).filter(|g| w.is_guest(g));
                let lose = std::mem::take(&mut w.lose);
                if let ("new", Some(guest), true) = (who.as_str(), &guest, live) {
                    // Nobody's address yet: the guest is an account from now on.
                    w.made.insert(guest.clone());
                    let t = w.token(guest);
                    return (
                        200,
                        json!({ "ok": true, "player": w.player(guest), "player_token": t,
                        "merged": false, "merged_from": null, "new": true }),
                    );
                }
                let mut from = None;
                match guest {
                    Some(guest) if live => {
                        w.join(&guest, &who, gone());
                        from = Some(guest);
                    }
                    Some(guest) if w.joined.get(&guest) == Some(&who) => from = Some(guest),
                    _ => {}
                }
                if lose {
                    return no(503, "down");
                }
                let from = from.map(|g| format!("p_{g}"));
                let t = w.token(&who);
                return (
                    200,
                    json!({ "ok": true, "player": w.player(&who), "player_token": t,
                    "merged": live && from.is_some(), "merged_from": from }),
                );
            }
            if call.ends_with("/steam/openid/start") {
                // Whose token goes along merges, if it's a guest's and not over.
                let guest = over.is_none().then_some(name(token));
                w.steam_guest = guest.filter(|g| g.ends_with(|c: char| c.is_ascii_digit()));
                return (
                    200,
                    json!({ "ok": true, "url": "http://127.0.0.1:9/x", "poll": "x" }),
                );
            }
            if call.ends_with("/steam/openid/poll") {
                let who = w.steam.unwrap_or("bob");
                let from = w.steam_guest.take();
                if let Some(guest) = &from {
                    w.join(guest, who, gone());
                }
                let t = w.token(who);
                let from = from.map(|g| format!("p_{g}"));
                return (
                    200,
                    json!({ "ok": true, "status": "done", "player_token": t, "merged": from.is_some(),
                    "merged_from": from, "player": w.player(who) }),
                );
            }
            if let (true, Some(v)) = (call.contains("/buys/") || call.contains("/buy/"), &w.buy) {
                return (200, v.clone());
            }
            if let Some(error) = over {
                return (401, json!({ "ok": false, "error": error }));
            }
            if call == "GET /v1/players/me" {
                return (200, json!({ "ok": true, "player": w.player(&name(token)) }));
            }
            if call.ends_with("/unlock") {
                let id = call.split('/').rev().nth(1).unwrap();
                let key = format!("p_{}/unlock/{id}", name(token));
                w.cloud.lock().unwrap().insert(key, (1, json!(1)));
                return (200, json!({ "ok": true, "unlocked": true, "newly": true }));
            }
            drop(w);
            up(call, &format!("pt_{}", name(token)), body)
        }
    }

    impl Account {
        /// How many saves of this player wait on the disk.
        fn files_of(&self, player: &str) -> usize {
            until("files", || {
                let s = lock(&self.st);
                s.dirty.is_empty() && !s.writing
            });
            let (kept, _) = self.files.load();
            kept.iter().filter(|k| k.player == player).count()
        }
    }

    /// Partii's page: what the polls answer one after the other (the last one stays), and what the
    /// game's calls brought: (path, token). `{"yes": name}` is that player's yes.
    type Page = Arc<Mutex<(Vec<Value>, Vec<(String, String)>)>>;
    fn page(w: &Shared, answers: &[Value]) -> (Page, String) {
        let page: Page = Arc::new(Mutex::new((answers.to_vec(), vec![])));
        let (it, up) = (page.clone(), answers_of(w));
        let started = Mutex::new(String::new());
        let (edge, _) = fake(move |call, token, body| {
            let Some(what) = call.strip_prefix("POST /v1/players/browser-login/") else {
                return up(call, token, body);
            };
            let mut p = it.lock().unwrap();
            p.1.push((what.to_string(), token.to_string()));
            if what == "start" {
                assert_eq!(body, &json!({ "game": "g", "platform": "desktop" }));
                if token_player(token).as_deref() == Some("p_ada") || token.starts_with("pt_ada") {
                    return no(409, "not_a_guest");
                }
                *started.lock().unwrap() = token.to_string();
                let v = json!({ "ok": true, "code": "BCDF2345", "code_display": "BCDF-2345",
                    "url": "http://127.0.0.1:9/link?code=BCDF2345", "verify_url": "http://127.0.0.1:9/link",
                    "poll_token": "bp_x", "interval_s": 0.02, "expires_in": 600 });
                return (200, v);
            }
            assert_eq!((token, body["poll_token"].as_str()), ("-", Some("bp_x")));
            let mut v = p.0[0].clone();
            if p.0.len() > 1 {
                p.0.remove(0);
            }
            if let Some(who) = v["yes"].as_str() {
                let guest = started.lock().unwrap().clone();
                v = up("POST /v1/players/login", &guest, &json!({ "who": who })).1;
                v["status"] = json!("approved");
            }
            (if v["ok"] == true { 200 } else { 429 }, v)
        });
        (page, edge)
    }

    fn pending() -> Value {
        json!({ "ok": true, "status": "pending", "interval_s": 0.02 })
    }

    fn calls(p: &Page, what: &str) -> usize {
        let p = p.lock().unwrap();
        p.1.iter().filter(|(path, _)| path == what).count()
    }

    fn code() -> Option<BrowserCode> {
        Some(BrowserCode {
            code: "BCDF-2345".into(),
            verify_url: "http://127.0.0.1:9/link".into(),
        })
    }

    #[test]
    fn a_yes_on_partiis_page_signs_in_and_the_guests_progress_comes_along() {
        let w = Shared::default();
        let (p, edge) = page(&w, &[pending()]);
        let a = play(&new_dir("bl-yes"), &edge, None, None);
        a.write_save("progress", r#"{"level":3}"#);
        until("saved", || a.pending_writes() == 0);
        assert_eq!(a.browser_code(), None);
        a.browser_login("desktop");
        until("the code", || a.browser_code().is_some());
        assert_eq!(a.browser_code(), code());
        let url = a.take_browser_url();
        assert_eq!(
            url.as_deref(),
            Some("http://127.0.0.1:9/link?code=BCDF2345")
        );
        // Once; the code stays while it waits, and the game goes on as the guest.
        assert_eq!(a.take_browser_url(), None);
        until("polls", || calls(&p, "poll") > 2);
        assert_eq!((a.browser_code(), a.take_login()), (code(), None));
        assert_eq!(a.is_guest(), Some(true));
        // "Too soon" is no answer.
        let slow = json!({ "ok": false, "error": { "code": "slow_down", "message": "x", "interval_s": 0.05 } });
        p.lock().unwrap().0 = vec![slow, pending(), json!({ "yes": "bob" })];
        until("login", || a.take_login() == Some(Ok(())));
        assert_eq!((a.browser_code(), a.is_guest()), (None, Some(false)));
        assert_eq!(cloud_of(&w, "p_bob/progress"), Some(json!({ "level": 3 })));
        let start = p.lock().unwrap().1[0].clone();
        assert!(token_player(&start.1).unwrap_or(start.1).contains("guest1"));
    }

    #[test]
    fn a_no_and_a_code_that_ran_out_say_so_and_the_guest_plays_on() {
        let no = json!({ "ok": true, "status": "denied", "reason": "denied", "message": "Not this time." });
        let late = json!({ "ok": true, "status": "expired" });
        for (name, answer, says) in [
            ("bl-no", no, "Not this time."),
            (
                "bl-late",
                late,
                "The sign-in wasn't finished in time. Try again.",
            ),
        ] {
            let w = Shared::default();
            let (p, edge) = page(&w, &[pending(), answer]);
            let a = play(&new_dir(name), &edge, None, None);
            a.browser_login("desktop");
            let mut said = None;
            until("login", || {
                said = a.take_login();
                said.is_some()
            });
            assert_eq!(said, Some(Err(says.into())));
            assert_eq!((a.browser_code(), a.take_browser_url()), (None, None));
            assert_eq!(a.is_guest(), Some(true));
            // And it asks no more.
            let polls = calls(&p, "poll");
            settle(200);
            assert_eq!(calls(&p, "poll"), polls);
        }
    }

    #[test]
    fn somebody_signed_in_changes_account_and_brings_nothing() {
        let w = Shared::default();
        let (p, edge) = page(&w, &[json!({ "yes": "bob" })]);
        let a = play(&new_dir("bl-other"), &edge, None, None);
        sign_in(&a, "ada");
        a.write_save("progress", r#"{"level":7}"#);
        until("saved", || a.pending_writes() == 0);
        a.browser_login("desktop");
        until("login", || a.take_login() == Some(Ok(())));
        let starts = p.lock().unwrap().1.clone();
        let starts = Vec::from_iter(starts.iter().filter(|c| c.0 == "start").map(|c| c.1 == "-"));
        assert_eq!(starts, [false, true]);
        assert_eq!(cloud_of(&w, "p_ada/progress"), Some(json!({ "level": 7 })));
        assert_eq!(cloud_of(&w, "p_bob/progress"), None);
    }

    #[test]
    fn only_the_last_sign_in_counts_and_a_closed_one_is_quiet() {
        let w = Shared::default();
        let (p, edge) = page(&w, &[pending()]);
        let a = play(&new_dir("bl-close"), &edge, None, None);
        a.browser_login("desktop");
        until("polls", || calls(&p, "poll") > 1);
        a.cancel_browser_login();
        assert_eq!((a.browser_code(), a.take_browser_url()), (None, None));
        settle(200);
        let polls = calls(&p, "poll");
        settle(200);
        assert_eq!((calls(&p, "poll"), a.take_login()), (polls, None));
        // Another way in while the page waits: that one counts, and the page's yes isn't asked for.
        a.browser_login("desktop");
        until("polls", || calls(&p, "poll") > polls + 1);
        sign_in(&a, "cleo");
        assert_eq!(a.browser_code(), None);
        settle(200);
        p.lock().unwrap().0 = vec![json!({ "yes": "bob" })];
        settle(200);
        assert_eq!((a.take_login(), keys_of(&w, "bob").len()), (None, 0));
    }

    #[test]
    fn without_partii_the_browser_sign_in_says_why() {
        let w = Shared::default();
        let (_, edge) = page(&w, &[pending()]);
        let dir = new_dir("bl-off");
        drop(play(&dir, &edge, None, None));
        let a = launch(&dir, OFFLINE, None);
        a.browser_login("desktop");
        let mut said = None;
        until("login", || {
            said = a.take_login();
            said.is_some()
        });
        assert!(matches!(said, Some(Err(why)) if !why.is_empty()));
        assert_eq!((a.browser_code(), a.take_browser_url()), (None, None));
    }

    fn sign_in(a: &Account, who: &str) {
        a.login("email", json!({ "who": who }));
        until("login", || a.take_login() == Some(Ok(())));
    }

    /// Ada plays on this device, has level 1 on Partii, and is signed out from another device.
    fn ada_signed_out(
        name: &str,
        merge: Option<Merge>,
    ) -> (Account, PathBuf, String, Arc<Mutex<Vec<String>>>, Shared) {
        let w = Shared::default();
        let (edge, seen) = world(&w);
        let dir = new_dir(name);
        let a = play(&dir, &edge, None, merge);
        sign_in(&a, "ada");
        a.write_save("progress", r#"{"level":1}"#);
        until("saved", || a.pending_writes() == 0);
        assert_eq!(a.take_player_change(), Some(PlayerChange::SignedIn));
        assert!(!a.signed_out());
        sign_out(&w, "ada");
        seen.lock().unwrap().clear();
        (a, dir, edge, seen, w)
    }

    fn cloud_of(w: &Shared, key: &str) -> Option<Value> {
        let cloud = w.lock().unwrap().cloud.clone();
        let v = cloud.lock().unwrap().get(key).map(|(_, v)| v.clone());
        v
    }

    fn keys_of(w: &Shared, who: &str) -> Vec<String> {
        let cloud = w.lock().unwrap().cloud.clone();
        let cloud = cloud.lock().unwrap();
        let mine = cloud.keys().filter(|k| k.starts_with(&format!("p_{who}")));
        mine.cloned().collect()
    }

    #[test]
    fn a_sign_out_in_the_middle_is_noticed_once_and_then_its_quiet() {
        let (a, dir, _, seen, _) = ada_signed_out("so-once", None);
        a.write_save("progress", r#"{"level":2}"#);
        until("noticed", || a.signed_out());
        assert_eq!(a.take_player_change(), Some(PlayerChange::SignInEnded));
        // Whatever the game goes on doing.
        for level in 3..8 {
            a.write_save("progress", &json!({ "level": level }).to_string());
        }
        a.write_save("other", "1");
        a.read_save("third");
        a.unlock_achievement("first");
        a.refresh();
        a.refresh_items();
        a.watch_purchase(Duration::from_secs(60));
        let pid = a.buy("hat");
        until("the buy ends", || {
            a.take_buy().is_some_and(|b| b.purchase_id == pid)
        });
        settle(4000);
        // One call was refused, and once it asked whether this device is still theirs.
        let asked = seen.lock().unwrap().clone();
        assert_eq!(asked.len(), 2, "{asked:?}");
        assert!(
            asked[0].starts_with("PUT /v1/saves/g/progress pt_ada"),
            "{asked:?}"
        );
        assert_eq!(asked[1], "POST /v1/players/guest -");
        // The truth, and once.
        assert!(a.signed_out());
        assert_eq!(a.take_player_change(), None);
        assert_eq!(a.is_guest(), Some(true));
        assert_eq!((a.player_token(), a.client().is_none()), (None, true));
        assert!(a.error().unwrap().contains("signed out"));
        // Their progress is still what the game sees, and says that it isn't on Partii.
        assert_eq!(a.player_id().as_deref(), Some("p_ada"));
        assert_eq!(a.read_save("progress").as_deref(), Some(r#"{"level":7}"#));
        assert!(a.save_waits("progress") && a.save_waits("other"));
        assert_eq!(a.pending_writes(), 2);
        assert!(a.achieved("first"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_sign_out_noticed_without_a_save_says_so_too() {
        let (a, dir, ..) = ada_signed_out("so-idle", None);
        a.refresh();
        until("noticed", || a.signed_out());
        assert_eq!(a.take_player_change(), Some(PlayerChange::SignInEnded));
        assert_eq!(a.pending_writes(), 0);
        assert_eq!(
            a.error().as_deref(),
            Some("You've been signed out. Sign in again to keep your progress.")
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn everything_arrives_when_the_same_player_signs_in_again() {
        let (a, dir, edge, _, w) = ada_signed_out("so-back", None);
        a.write_save("progress", r#"{"level":2}"#);
        a.write_save("other", r#"{"x":1}"#);
        a.unlock_achievement("first");
        until("noticed", || a.signed_out());
        sign_in(&a, "ada");
        assert!(!a.signed_out());
        assert_eq!((a.pending_writes(), a.error()), (0, None));
        assert_eq!(a.is_guest(), Some(false));
        assert_eq!(a.take_player_change(), Some(PlayerChange::SignedIn));
        assert_eq!(cloud_of(&w, "p_ada/progress"), Some(json!({"level":2})));
        assert_eq!(cloud_of(&w, "p_ada/other"), Some(json!({"x":1})));
        assert!(cloud_of(&w, "p_ada/unlock/first").is_some());
        assert_eq!((a.take_save_conflict(), a.take_kept()), (None, None));
        assert_eq!(keys_of(&w, "guest"), Vec::<String>::new());
        // This device is theirs again: the next start needs no sign-in.
        drop(a);
        let a = play(&dir, &edge, None, None);
        assert_eq!(a.player_id().as_deref(), Some("p_ada"));
        assert_eq!(a.take_player_change(), None);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn nothing_goes_to_somebody_else_who_signs_in() {
        for merge in MERGES {
            let (a, dir, edge, _, w) = ada_signed_out("so-other", merge);
            a.write_save("progress", r#"{"level":2}"#);
            a.unlock_achievement("first");
            until("noticed", || a.signed_out());
            sign_in(&a, "bob");
            assert_eq!(a.player_id().as_deref(), Some("p_bob"));
            assert_eq!((a.pending_writes(), a.error()), (0, None));
            assert_eq!(
                (a.read_save("progress"), a.achieved("first")),
                (None, false)
            );
            a.write_save("progress", r#"{"level":50}"#);
            until("saved", || a.pending_writes() == 0);
            assert_eq!(cloud_of(&w, "p_bob/progress"), Some(json!({"level":50})));
            assert_eq!(keys_of(&w, "bob"), ["p_bob/progress"]);
            assert_eq!(cloud_of(&w, "p_ada/progress"), Some(json!({"level":1})));
            // Also after a restart. Then Ada again.
            drop(a);
            let a = play(&dir, &edge, None, merge);
            assert_eq!(keys_of(&w, "bob"), ["p_bob/progress"]);
            sign_in(&a, "ada");
            assert_eq!(cloud_of(&w, "p_ada/progress"), Some(json!({"level":2})));
            assert!(cloud_of(&w, "p_ada/unlock/first").is_some());
            assert_eq!(keys_of(&w, "bob"), ["p_bob/progress"]);
            assert_eq!(cloud_of(&w, "p_bob/progress"), Some(json!({"level":50})));
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn a_newer_save_of_the_account_is_not_written_over() {
        for (merge, want) in [(None, 9), (Some(higher as Merge), 9)] {
            let (a, dir, _, _, w) = ada_signed_out("so-newer", merge);
            let before = now_ms();
            a.write_save("progress", r#"{"level":2}"#);
            until("noticed", || a.signed_out());
            let cloud = w.lock().unwrap().cloud.clone();
            put(&cloud, "p_ada/progress", 7, json!({"level":9}));
            sign_in(&a, "ada");
            assert_eq!(cloud_of(&w, "p_ada/progress"), Some(json!({"level":want})));
            let mine = a.take_save_conflict();
            assert_eq!(mine.is_some(), merge.is_none());
            if let Some(mine) = mine {
                assert_eq!(mine.contents, r#"{"level":2}"#);
                assert!((before..=now_ms()).contains(&mine.written_at.unwrap()));
            }
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn a_sign_in_that_only_ran_out_is_renewed_and_nobody_notices() {
        let (a, dir, _, seen, w) = ada_signed_out("so-renew", None);
        w.lock().unwrap().device = Some("ada".into());
        a.write_save("progress", r#"{"level":2}"#);
        until("saved", || a.pending_writes() == 0);
        a.unlock_achievement("first");
        until("sent", || cloud_of(&w, "p_ada/unlock/first").is_some());
        assert_eq!(cloud_of(&w, "p_ada/progress"), Some(json!({"level":2})));
        assert_eq!(
            (a.take_player_change(), a.take_save_error(), a.error()),
            (None, None, None)
        );
        assert!(!a.signed_out() && a.is_guest() == Some(false));
        assert_eq!(count(&seen, "POST /v1/players/guest"), 1);
        // Refused again right away: that's enough.
        let token = a.player_token().unwrap();
        w.lock().unwrap().over.insert(token, expired());
        a.write_save("progress", r#"{"level":3}"#);
        until("noticed", || a.signed_out());
        settle(500);
        assert_eq!(count(&seen, "POST /v1/players/guest"), 1);
        assert_eq!(a.pending_writes(), 1);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_device_that_was_switched_or_signed_out_is_not_renewed() {
        for error in [
            json!({ "code": "switched_player" }),
            json!({ "code": "signed_out" }),
            json!({ "code": "unauthorized", "reason": "player_gone" }),
        ] {
            let (a, dir, _, seen, w) = ada_signed_out("so-switched", None);
            {
                let mut w = w.lock().unwrap();
                w.device = Some("ada".into());
                w.over.values_mut().for_each(|e| *e = error.clone());
            }
            a.write_save("progress", r#"{"level":2}"#);
            until("noticed", || a.signed_out());
            settle(200);
            assert_eq!(count(&seen, "POST /v1/players/guest"), 0);
            assert_eq!((a.pending_writes(), count(&seen, "PUT")), (1, 1));
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn no_answer_to_the_renewal_is_asked_again_only_by_the_game() {
        let (a, dir, _, seen, w) = ada_signed_out("so-unasked", None);
        {
            let mut w = w.lock().unwrap();
            (w.device, w.guest_down) = (Some("ada".into()), true);
        }
        a.write_save("progress", r#"{"level":2}"#);
        until("noticed", || a.signed_out());
        settle(3000);
        assert_eq!(count(&seen, "POST /v1/players/guest"), 1);
        w.lock().unwrap().guest_down = false;
        a.refresh();
        until("saved", || a.pending_writes() == 0);
        assert!(!a.signed_out());
        assert_eq!(cloud_of(&w, "p_ada/progress"), Some(json!({"level":2})));
        let _ = std::fs::remove_dir_all(dir);
    }

    /// The device played as an account; the next start has no token and gets a new guest.
    #[test]
    fn a_new_guest_gets_nothing_of_the_account_that_was_signed_out() {
        // `older`: the files are from a version that didn't note that it was an account.
        for older in [false, true] {
            let (a, dir, edge, _, w) = ada_signed_out("so-start", None);
            drop(a);
            // A start as Ada by the device alone, and the sign-out in the middle of that one.
            w.lock().unwrap().device = Some("ada".into());
            let a = play(&dir, &edge, None, None);
            assert_eq!(a.player_id().as_deref(), Some("p_ada"));
            assert_eq!(a.read_save("progress").as_deref(), Some(r#"{"level":1}"#));
            sign_out(&w, "ada");
            a.write_save("progress", r#"{"level":2}"#);
            a.unlock_achievement("first");
            until("refused", || a.error().is_some());
            drop(a);
            if older {
                let _ = std::fs::remove_file(dir.join("partii-saves-g/account"));
            }
            let g = play(&dir, &edge, None, None);
            assert_eq!(g.is_guest(), Some(true));
            assert_eq!((g.read_save("progress"), g.pending_writes()), (None, 0));
            assert_eq!(keys_of(&w, "guest"), Vec::<String>::new());
            if !older {
                assert_eq!(g.take_player_change(), Some(PlayerChange::SignInEnded));
            }
            drop(g);
            // Said once. And a sign-in brings it all back.
            let g = play(&dir, &edge, None, None);
            assert_eq!(g.take_player_change(), None);
            sign_in(&g, "ada");
            assert_eq!(cloud_of(&w, "p_ada/progress"), Some(json!({"level":2})));
            assert!(cloud_of(&w, "p_ada/unlock/first").is_some());
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    /// An idle guest that Partii removed: the new one is the same person.
    #[test]
    fn a_guest_that_was_swept_hands_on_what_waits() {
        for swept in [true, false] {
            let w = Shared::default();
            let (edge, _) = world(&w);
            let dir = new_dir("so-swept");
            drop(play(&dir, &edge, None, None));
            launch_with(&dir, OFFLINE, None).write_save("progress", r#"{"level":2}"#);
            {
                let mut w = w.lock().unwrap();
                w.device = None;
                w.swept = swept.then(|| "p_guest1".to_string());
            }
            let g = play(&dir, &edge, None, None);
            assert_eq!(g.player_id().as_deref(), Some("p_guest2"));
            let got = cloud_of(&w, "p_guest2/progress");
            assert_eq!(got, swept.then(|| json!({"level":2})));
            assert_eq!(g.take_player_change(), None);
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    /// Signed in on the buy sheet while the game saved: the guest's token is over, and still it's
    /// the same person.
    #[test]
    fn a_guest_who_joins_on_the_buy_sheet_goes_along() {
        let w = Shared::default();
        let (edge, _) = world(&w);
        let dir = new_dir("so-sheet");
        let a = play(&dir, &edge, None, None);
        w.lock().unwrap().buy = Some(json!({ "ok": true, "status": "open" }));
        let pid = a.buy("hat");
        until("the sheet", || a.take_buy_url().is_some());
        {
            let mut w = w.lock().unwrap();
            w.device = Some("ada".into());
            let gone = json!({ "code": "unauthorized", "reason": "player_gone" });
            for n in 0..=w.tokens {
                w.over.insert(format!("pt_guest1.{n}"), gone.clone());
            }
        }
        a.write_save("progress", r#"{"level":2}"#);
        until("noticed", || a.signed_out());
        w.lock().unwrap().buy = Some(
            json!({ "ok": true, "status": "bought", "count": 1, "moved_to": { "id": "p_ada" } }),
        );
        until("bought", || {
            a.take_buy().is_some_and(|b| b.purchase_id == pid)
        });
        until("theirs", || {
            cloud_of(&w, "p_ada/progress") == Some(json!({"level":2}))
        });
        assert_eq!(a.player_id().as_deref(), Some("p_ada"));
        until("signed in", || !a.signed_out());
        let _ = std::fs::remove_dir_all(dir);
    }

    /// The start itself was as Ada, by the device. Then Bob signs in after the sign-out, and the game
    /// starts again, as Bob by the device. `linked`: Ada was a guest here who got her account on the
    /// website while the game ran, so the game never heard that she has one.
    #[test]
    fn the_next_start_hands_nothing_of_the_last_account_to_the_new_one() {
        for (linked, browser) in [(false, false), (true, false), (false, true)] {
            let w = Shared::default();
            let (edge, _) = world(&w);
            let dir = new_dir("so-next");
            let who = if linked { "guest1" } else { "ada" };
            if !linked {
                w.lock().unwrap().device = Some("ada".into());
            }
            let a = play(&dir, &edge, None, Some(higher));
            assert_eq!(a.player_id(), Some(format!("p_{who}")));
            a.write_save("progress", r#"{"level":1}"#);
            until("saved", || a.pending_writes() == 0);
            sign_out(&w, who);
            a.write_save("progress", r#"{"level":99}"#);
            a.unlock_achievement("first");
            until("noticed", || a.signed_out());
            if browser {
                a.steam_browser_login();
                until("login", || a.take_login() == Some(Ok(())));
            } else {
                sign_in(&a, "bob");
            }
            a.write_save("progress", r#"{"level":5}"#);
            until("saved", || a.pending_writes() == 0);
            drop(a);
            for _ in 0..2 {
                let a = play(&dir, &edge, None, Some(higher));
                assert_eq!(a.player_id().as_deref(), Some("p_bob"));
                assert_eq!(a.read_save("progress").as_deref(), Some(r#"{"level":5}"#));
                assert_eq!(a.pending_writes(), 0);
                assert_eq!(a.take_player_change(), None);
            }
            assert_eq!(keys_of(&w, "bob"), ["p_bob/progress"]);
            assert_eq!(cloud_of(&w, "p_bob/progress"), Some(json!({"level":5})));
            assert_eq!(
                cloud_of(&w, &format!("p_{who}/progress")),
                Some(json!({"level":1}))
            );
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    fn steam_in(a: &Account) {
        a.steam_browser_login();
        until("login", || a.take_login() == Some(Ok(())));
    }

    /// A guest here joined Ada's account on another device while the game ran, and saved and earned
    /// something since. Whoever signs in now: it's Ada's.
    #[test]
    fn what_a_guest_did_after_joining_elsewhere_is_the_accounts() {
        for merge in [Some(higher as Merge), None] {
            for (why, steam) in [(gone(), false), (expired(), false), (gone(), true)] {
                for who in ["ada", "bob"] {
                    let w = Shared::default();
                    let (edge, _) = world(&w);
                    let dir = new_dir("so-joined");
                    let a = play(&dir, &edge, None, merge);
                    a.write_save("progress", r#"{"level":1}"#);
                    until("saved", || a.pending_writes() == 0);
                    w.lock().unwrap().join("guest1", "ada", why.clone());
                    w.lock().unwrap().steam = Some(who);
                    a.write_save("progress", r#"{"level":2}"#);
                    a.write_save("other", r#"{"x":1}"#);
                    a.unlock_achievement("first");
                    until("noticed", || a.signed_out());
                    if steam {
                        steam_in(&a);
                    } else {
                        sign_in(&a, who);
                    }
                    assert_eq!(a.player_id(), Some(format!("p_{who}")));
                    // (Without a merge the game is asked which of the two it is.)
                    let mine = a.take_save_conflict().map(|c| c.contents);
                    let level = cloud_of(&w, "p_ada/progress") == Some(json!({"level":2}));
                    let theirs = cloud_of(&w, "p_ada/other").is_some()
                        && cloud_of(&w, "p_ada/unlock/first").is_some()
                        && (level || mine.as_deref() == Some(r#"{"level":2}"#));
                    assert_eq!(theirs, who == "ada", "{why} {steam} {who}");
                    assert_eq!(keys_of(&w, "bob"), Vec::<String>::new());
                    let waits = a.files_of("p_guest1");
                    drop(a);
                    // It's still here for the guest, or it's all with the account.
                    assert_eq!(waits, if who == "ada" { 0 } else { 2 });
                    let a = play(&dir, &edge, None, merge);
                    assert_eq!(a.player_id().as_deref(), Some("p_ada"));
                    assert_eq!(a.files_of("p_guest1"), waits);
                    assert_eq!(keys_of(&w, "bob"), Vec::<String>::new());
                    let _ = std::fs::remove_dir_all(dir);
                }
            }
        }
    }

    /// Offline, `who` (whoever this device last played as) saved and earned something.
    fn left_behind(dir: &Path, edge: &str) {
        drop(play(dir, edge, None, None));
        let a = launch_with(dir, OFFLINE, None);
        a.write_save("progress", r#"{"level":99}"#);
        a.unlock_achievement("first");
        until("on the disk", || on_disk(&a.st, Duration::ZERO));
        drop(a);
    }

    /// This device played as Ada, who left something, and is Bob's at the next start.
    #[test]
    fn a_device_that_changed_accounts_hands_nothing_on() {
        // What's in the folder: "" as this version leaves it, "0.4.1" as that one does, "account" as
        // when it stopped between noting the account and noting that it's apart.
        for files in ["", "0.4.1", "account", "nobody"] {
            for guest in [false, true] {
                let w = Shared::default();
                let (edge, _) = world(&w);
                let dir = new_dir("so-files");
                w.lock().unwrap().device = (!guest).then(|| "ada".into());
                left_behind(&dir, &edge);
                let folder = dir.join("partii-saves-g");
                if files == "0.4.1" {
                    let _ = std::fs::remove_file(folder.join("account"));
                }
                if files == "0.4.1" || files == "account" {
                    let _ = std::fs::remove_file(folder.join("apart"));
                }
                if files == "nobody" {
                    std::fs::write(folder.join("apart"), saves::with_sum("")).unwrap();
                }
                if guest {
                    w.lock().unwrap().join("guest1", "bob", gone());
                } else {
                    w.lock().unwrap().device = Some("bob".into());
                }
                for _ in 0..2 {
                    let a = play(&dir, &edge, None, None);
                    assert_eq!(a.player_id().as_deref(), Some("p_bob"));
                    // A guest who joined goes along, unless the files can't say it was a guest.
                    let along = guest && (files.is_empty() || files == "nobody");
                    let got = cloud_of(&w, "p_bob/progress").is_some();
                    assert_eq!((got, a.pending_writes()), (along, 0), "{files} {guest}");
                    assert_eq!(cloud_of(&w, "p_bob/unlock/first").is_some(), along);
                    assert_eq!(
                        a.files_of("p_ada") + a.files_of("p_guest1"),
                        !along as usize
                    );
                }
                if !guest {
                    let a = play(&dir, &edge, None, None);
                    sign_in(&a, "ada");
                    let level = json!({"level":99});
                    assert_eq!(cloud_of(&w, "p_ada/progress"), Some(level));
                    assert!(cloud_of(&w, "p_ada/unlock/first").is_some());
                    assert_eq!(keys_of(&w, "bob"), Vec::<String>::new());
                }
                let _ = std::fs::remove_dir_all(dir);
            }
        }
    }

    /// The game kept the guest's token. That guest was away too long, joined an account, or was
    /// deleted.
    #[test]
    fn a_stored_guest_that_is_gone_goes_along_when_partii_says_where() {
        for (what, to) in [
            ("swept", "guest2"),
            ("joined", "ada"),
            ("deleted", "guest2"),
        ] {
            let w = Shared::default();
            let (edge, _) = world(&w);
            let dir = new_dir("so-stored");
            left_behind(&dir, &edge);
            {
                let mut w = w.lock().unwrap();
                w.end("guest1", gone());
                match what {
                    "joined" => w.join("guest1", "ada", gone()),
                    _ => w.device = None,
                }
                w.swept = (what == "swept").then(|| "p_guest1".into());
            }
            let a = play(&dir, &edge, Some(&stored("guest1")), None);
            assert_eq!(a.player_id(), Some(format!("p_{to}")));
            let along = what != "deleted";
            let got = cloud_of(&w, &format!("p_{to}/progress")).is_some();
            assert_eq!(got, along, "{what}");
            let got = cloud_of(&w, &format!("p_{to}/unlock/first")).is_some();
            assert_eq!(got, along, "{what}");
            assert_eq!(a.files_of("p_guest1"), !along as usize);
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    /// The list of who is apart is damaged: whoever left something here is, and later guests aren't.
    #[test]
    fn a_damaged_list_is_mended() {
        let w = Shared::default();
        let (edge, _) = world(&w);
        let dir = new_dir("so-damaged");
        w.lock().unwrap().device = Some("ada".into());
        left_behind(&dir, &edge);
        let folder = dir.join("partii-saves-g");
        std::fs::write(folder.join("apart"), "torn").unwrap();
        let _ = std::fs::remove_file(folder.join("account"));
        w.lock().unwrap().device = Some("bob".into());
        drop(play(&dir, &edge, None, None));
        assert_eq!(keys_of(&w, "bob"), Vec::<String>::new());
        w.lock().unwrap().device = None;
        drop(play(&dir, &edge, None, None));
        left_behind(&dir, &edge);
        w.lock().unwrap().join("guest1", "carol", gone());
        let a = play(&dir, &edge, None, None);
        assert_eq!(cloud_of(&w, "p_carol/progress"), Some(json!({"level":99})));
        assert_eq!(keys_of(&w, "bob"), Vec::<String>::new());
        sign_in(&a, "ada");
        assert_eq!(cloud_of(&w, "p_ada/progress"), Some(json!({"level":99})));
        let _ = std::fs::remove_dir_all(dir);
    }

    type Watch = Box<dyn FnMut() + Send>;
    static POWER: Mutex<Vec<(PathBuf, Watch)>> = Mutex::new(Vec::new());

    /// Folders on a slow disk: how long each change of a file takes there.
    static SLOW: Mutex<Vec<(PathBuf, Duration)>> = Mutex::new(Vec::new());

    /// See `saves::power`.
    pub(crate) fn power(path: &Path) {
        let slow = SLOW.lock().unwrap().clone();
        for (_, takes) in slow.iter().filter(|(dir, _)| path.starts_with(dir)) {
            std::thread::sleep(*takes);
        }
        let mut all = POWER.lock().unwrap();
        for (_, look) in all.iter_mut().filter(|(dir, _)| path.starts_with(dir)) {
            look();
        }
    }

    /// Run `f`, and then `check` a start on what was on the disk, and at Partii, at every moment
    /// between two changes of a file.
    fn power_goes(dir: &Path, w: &Shared, f: impl FnOnce(), check: impl Fn(&Path, &Shared, usize)) {
        let states = Arc::new(Mutex::new(Vec::new()));
        let look = {
            let (dir, w, states) = (dir.to_path_buf(), w.clone(), states.clone());
            let read = move || {
                let mut files = Vec::new();
                for folder in [dir.clone(), dir.join("partii-saves-g")] {
                    for e in std::fs::read_dir(folder).into_iter().flatten().flatten() {
                        if let Ok(text) = std::fs::read(e.path()) {
                            let path = e.path().strip_prefix(&dir).unwrap().to_path_buf();
                            files.push((path, text));
                        }
                    }
                }
                files.sort();
                files
            };
            move || {
                // One moment, whatever another thread does meanwhile.
                let mut files = read();
                loop {
                    let again = read();
                    if again == files {
                        break;
                    }
                    files = again;
                }
                states
                    .lock()
                    .unwrap()
                    .push((files, w.lock().unwrap().copy()));
            }
        };
        POWER.lock().unwrap().push((dir.into(), Box::new(look)));
        f();
        POWER.lock().unwrap().retain(|(d, _)| d != dir);
        let states = std::mem::take(&mut *states.lock().unwrap());
        assert!(states.len() > 4, "{}", states.len());
        for (n, (files, w)) in states.into_iter().enumerate() {
            let dir = new_dir(&format!("power-{n}"));
            std::fs::create_dir_all(dir.join("partii-saves-g")).unwrap();
            for (path, text) in files {
                std::fs::write(dir.join(path), text).unwrap();
            }
            check(&dir, &Arc::new(Mutex::new(w)), n);
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    /// Everything Ada, or the guest, left is at `to`, once, and nobody is asked about it.
    fn all_there(a: &Account, w: &Shared, to: &str, n: usize) {
        let level = cloud_of(w, &format!("p_{to}/progress"));
        assert_eq!(level, Some(json!({"level":99})), "after {n}");
        let first = cloud_of(w, &format!("p_{to}/unlock/first"));
        assert!(first.is_some(), "after {n}");
        assert_eq!(
            (a.pending_writes(), a.take_save_conflict()),
            (0, None),
            "{n}"
        );
    }

    #[test]
    fn the_power_goes_while_a_new_player_takes_over() {
        for (merge, how) in [None, Some(higher as Merge)]
            .into_iter()
            .flat_map(|m| ["swept", "joined", "stored"].map(|how| (m, how)))
        {
            let w = Shared::default();
            let (edge, _) = world(&w);
            let dir = new_dir("power");
            left_behind(&dir, &edge);
            {
                let mut w = w.lock().unwrap();
                if how == "joined" {
                    w.join("guest1", "ada", gone());
                } else {
                    w.end("guest1", gone());
                    (w.device, w.swept) = (None, Some("p_guest1".into()));
                }
            }
            let to = if how == "joined" { "ada" } else { "guest2" };
            let token = (how == "stored").then(|| stored("guest1"));
            let start = |dir: &Path, w: &Shared, n| {
                let (edge, _) = world(w);
                let a = play(dir, &edge, token.as_deref(), merge);
                assert_eq!(a.player_id(), Some(format!("p_{to}")));
                all_there(&a, w, to, n);
            };
            power_goes(&dir, &w, || start(&dir, &w, 1000), start);
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    /// Ada was signed out in the middle, Bob signs in; or a guest who joined Ada's account signs in
    /// as Ada. Then the next start.
    #[test]
    fn the_power_goes_while_someone_signs_in() {
        for (before, who, steam) in [
            ("ada", "bob", false),
            ("guest1", "bob", false),
            ("ada", "bob", true),
            ("joined", "ada", false),
            ("joined", "ada", true),
        ] {
            let w = Shared::default();
            let (edge, _) = world(&w);
            let dir = new_dir("power-in");
            w.lock().unwrap().device = (before == "ada").then(|| "ada".into());
            w.lock().unwrap().steam = Some(who);
            let a = play(&dir, &edge, None, Some(higher));
            if before == "joined" {
                w.lock().unwrap().join("guest1", "ada", gone());
            } else {
                sign_out(&w, before);
            }
            a.write_save("progress", r#"{"level":99}"#);
            a.unlock_achievement("first");
            until("noticed", || a.signed_out());
            until("on the disk", || on_disk(&a.st, Duration::ZERO));
            let sign = || {
                if steam {
                    steam_in(&a);
                } else {
                    sign_in(&a, who);
                }
                until("on the disk", || on_disk(&a.st, Duration::ZERO));
            };
            power_goes(&dir, &w, sign, |dir, w, n| {
                let (edge, _) = world(w);
                for _ in 0..2 {
                    let a = play(dir, &edge, None, Some(higher));
                    assert_eq!(keys_of(w, "bob"), Vec::<String>::new(), "{before} {n}");
                    if before == "joined" {
                        all_there(&a, w, "ada", n);
                    } else {
                        let whose = format!("p_{before}");
                        assert_eq!(a.files_of(&whose), 1, "{before} {n}");
                    }
                    assert_eq!(keys_of(w, "guest"), Vec::<String>::new());
                }
            });
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    /// A guest signs in here, and the next start is offline: it's the account that plays then.
    #[test]
    fn an_offline_start_after_a_sign_in_plays_as_the_account() {
        for (kept_token, steam) in [(false, false), (true, false), (false, true)] {
            for next in ["ada", "bob", "guest"] {
                let w = Shared::default();
                let (edge, _) = world(&w);
                let dir = new_dir("gf-offline");
                w.lock().unwrap().steam = Some("ada");
                let mut a = play(&dir, &edge, None, None);
                if kept_token {
                    drop(a);
                    a = play(&dir, &edge, Some(&stored("guest1")), None);
                }
                if steam {
                    steam_in(&a);
                } else {
                    sign_in(&a, "ada");
                }
                a.write_save("progress", r#"{"level":1}"#);
                until("saved", || a.pending_writes() == 0);
                drop(a);
                let a = launch_with(&dir, OFFLINE, None);
                assert_eq!(a.read_save("progress").as_deref(), Some(r#"{"level":1}"#));
                a.write_save("progress", r#"{"level":2}"#);
                a.unlock_achievement("first");
                until("on the disk", || on_disk(&a.st, Duration::ZERO));
                assert_eq!((a.files_of("p_ada"), a.files_of("p_guest1")), (1, 0));
                drop(a);
                // Whoever has the device by then.
                if next != "ada" {
                    sign_out(&w, "ada");
                    w.lock().unwrap().device = (next == "bob").then(|| "bob".into());
                }
                let a = play(&dir, &edge, None, None);
                if next != "ada" {
                    assert_eq!(keys_of(&w, "bob"), Vec::<String>::new());
                    assert_eq!(keys_of(&w, "guest"), Vec::<String>::new());
                    let level = json!({"level":1});
                    assert_eq!(cloud_of(&w, "p_ada/progress"), Some(level));
                    sign_in(&a, "ada");
                }
                assert_eq!(cloud_of(&w, "p_ada/progress"), Some(json!({"level":2})));
                assert!(cloud_of(&w, "p_ada/unlock/first").is_some());
                let _ = std::fs::remove_dir_all(dir);
            }
        }
    }

    /// The game plays as somebody else than this device does: once somebody signs in there, the next
    /// offline start is theirs.
    #[test]
    fn a_sign_in_of_another_guest_is_the_next_offline_start() {
        let w = Shared::default();
        let (edge, _) = world(&w);
        let dir = new_dir("gf-other");
        drop(play(&dir, &edge, None, None));
        let a = play(&dir, &edge, Some(&stored("guest9")), None);
        sign_in(&a, "ada");
        a.files_of("");
        assert_eq!(a.files.guest().as_deref(), Some("p_ada"));
        drop(a);
        let a = launch_with(&dir, OFFLINE, None);
        a.write_save("progress", r#"{"level":2}"#);
        until("on the disk", || on_disk(&a.st, Duration::ZERO));
        assert_eq!((a.files_of("p_ada"), a.files_of("p_guest1")), (1, 0));
        let _ = std::fs::remove_dir_all(dir);
    }

    /// The game still has the token from before the sign-in (it stopped before it kept the new one).
    #[test]
    fn an_old_guests_token_after_a_sign_in_is_still_theirs() {
        for (guest, device) in [("guest1", "ada"), ("guest1", "bob"), ("guest9", "ada")] {
            let w = Shared::default();
            let (edge, _) = world(&w);
            let dir = new_dir("gf-token");
            let a = play(&dir, &edge, None, None);
            sign_in(&a, "ada");
            until("on the disk", || on_disk(&a.st, Duration::ZERO));
            drop(a);
            let a = Account::start(AccountConfig {
                edge: OFFLINE.into(),
                key: Some("pk_x".into()),
                player_token: Some(stored(guest)),
                game: "g".into(),
                data_dir: dir.clone(),
                slots: vec!["progress".into()],
                analytics: false,
                ..AccountConfig::default()
            });
            a.write_save("progress", r#"{"level":2}"#);
            a.unlock_achievement("first");
            until("on the disk", || on_disk(&a.st, Duration::ZERO));
            drop(a);
            w.lock().unwrap().device = Some(device.into());
            // The other guest joined somebody else, on another device.
            w.lock().unwrap().end("guest9", gone());
            let a = play(&dir, &edge, Some(&stored(guest)), None);
            assert_eq!(a.player_id(), Some(format!("p_{device}")));
            let hers = guest == "guest1";
            assert_eq!(keys_of(&w, "bob"), Vec::<String>::new());
            assert_eq!(a.files_of("p_guest9"), !hers as usize);
            assert_eq!(a.files_of("p_ada"), (device == "bob") as usize);
            if device == "bob" {
                drop(a);
                w.lock().unwrap().device = None;
                sign_in(&play(&dir, &edge, None, None), "ada");
            }
            let level = cloud_of(&w, "p_ada/progress");
            assert_eq!(level, hers.then(|| json!({"level":2})), "{guest} {device}");
            assert_eq!(cloud_of(&w, "p_ada/unlock/first").is_some(), hers);
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    /// The same for a guest who joins on the buy sheet.
    #[test]
    fn an_offline_start_after_the_buy_sheet_plays_as_the_account() {
        for next in ["ada", "bob"] {
            let w = Shared::default();
            let (edge, _) = world(&w);
            let dir = new_dir("gf-sheet");
            let a = play(&dir, &edge, None, None);
            w.lock().unwrap().join("guest1", "ada", gone());
            w.lock().unwrap().buy = Some(
                json!({ "ok": true, "status": "bought", "count": 1, "moved_to": { "id": "p_ada" } }),
            );
            let pid = a.buy("hat");
            until("bought", || {
                a.take_buy().is_some_and(|b| b.purchase_id == pid)
            });
            until("signed in", || a.player_id().as_deref() == Some("p_ada"));
            a.write_save("progress", r#"{"level":1}"#);
            until("saved", || a.pending_writes() == 0);
            drop(a);
            let a = launch_with(&dir, OFFLINE, None);
            assert_eq!(a.read_save("progress").as_deref(), Some(r#"{"level":1}"#));
            a.write_save("progress", r#"{"level":2}"#);
            until("on the disk", || on_disk(&a.st, Duration::ZERO));
            assert_eq!((a.files_of("p_ada"), a.files_of("p_guest1")), (1, 0));
            drop(a);
            w.lock().unwrap().device = Some(next.into());
            drop(play(&dir, &edge, None, None));
            let level = if next == "ada" { 2 } else { 1 };
            assert_eq!(cloud_of(&w, "p_ada/progress"), Some(json!({"level":level})));
            assert_eq!(keys_of(&w, "bob"), Vec::<String>::new());
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    /// What a game keeps itself under a guest's id has to find its way too.
    #[test]
    fn a_game_can_ask_which_account_a_guest_became() {
        let w = Shared::default();
        let (edge, _) = world(&w);
        let dir = new_dir("became");
        let a = play(&dir, &edge, None, None);
        assert_eq!(a.player_id().as_deref(), Some("p_guest1"));
        assert_eq!(a.became("p_guest1"), None);
        sign_in(&a, "ada");
        until("it says so", || a.became("p_guest1").is_some());
        assert_eq!(a.became("p_guest1").as_deref(), Some("p_ada"));
        assert_eq!((a.became("p_ada"), a.became("p_nobody")), (None, None));
        // Somebody else signs in: the guest is still part of the first account, who isn't part of theirs.
        sign_in(&a, "bob");
        assert_eq!(a.became("p_guest1").as_deref(), Some("p_ada"));
        assert_eq!(a.became("p_ada"), None);
        drop(a);
        // At a later start too, without a connection.
        let a = launch_with(&dir, OFFLINE, None);
        assert_eq!(a.became("p_guest1").as_deref(), Some("p_ada"));
        let _ = std::fs::remove_dir_all(dir);
    }

    /// The power goes when the files say who the guest became, and not yet whose the device is.
    #[test]
    fn an_offline_start_after_the_power_went_at_a_sign_in_is_the_accounts() {
        let w = Shared::default();
        let (edge, _) = world(&w);
        let dir = new_dir("gf-power");
        let a = play(&dir, &edge, None, None);
        until("on the disk", || on_disk(&a.st, Duration::ZERO));
        let between = std::cell::Cell::new(0);
        let sign = || {
            sign_in(&a, "ada");
            until("on the disk", || on_disk(&a.st, Duration::ZERO));
        };
        power_goes(&dir, &w, sign, |dir, w, n| {
            let store = Store::new(dir.join("partii-saves-g"), dir.join("none"));
            let guest = store.guest().unwrap();
            if store.became(guest.clone()) == guest {
                return;
            }
            between.set(between.get() + 1);
            let a = launch_with(dir, OFFLINE, None);
            a.write_save("progress", r#"{"level":2}"#);
            a.unlock_achievement("first");
            until("on the disk", || on_disk(&a.st, Duration::ZERO));
            assert_eq!((a.files_of("p_ada"), a.files_of("p_guest1")), (1, 0), "{n}");
            drop(a);
            w.lock().unwrap().device = Some("bob".into());
            let (edge, _) = world(w);
            drop(play(dir, &edge, None, None));
            assert_eq!(keys_of(w, "bob"), Vec::<String>::new(), "{n}");
            w.lock().unwrap().device = None;
            sign_in(&play(dir, &edge, None, None), "ada");
            assert_eq!(cloud_of(w, "p_ada/progress"), Some(json!({"level":2})));
            assert!(cloud_of(w, "p_ada/unlock/first").is_some());
        });
        assert!(between.get() > 0);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Ada was signed out here, and Bob signs in: to an account he has, to a new one, or a second time
    /// because the first answer got lost. This device is his: without a connection the next start is
    /// his too, and what he does then is never hers.
    #[test]
    fn an_offline_start_after_a_sign_out_is_whoevers_signed_in_since() {
        let mut wrong = vec![];
        let ways = ["joins", "new", "again"];
        for (how, next) in ways
            .iter()
            .flat_map(|h| ["", "online", "token", "token online"].map(|n| (*h, n)))
        {
            let (a, dir, edge, _, w) = ada_signed_out("gf-since", None);
            a.write_save("progress", r#"{"level":2}"#);
            until("noticed", || a.signed_out());
            if how == "again" {
                w.lock().unwrap().lose = true;
                a.login("email", json!({ "who": "bob" }));
                until("lost", || matches!(a.take_login(), Some(Err(_))));
            }
            sign_in(&a, if how == "new" { "new" } else { "bob" });
            let bob = a.player_id().unwrap();
            assert_eq!(a.read_save("progress"), None);
            a.write_save("progress", r#"{"level":50}"#);
            until("saved", || a.pending_writes() == 0);
            drop(a);
            let token = stored(bob.trim_start_matches("p_"));
            let token = next.starts_with("token").then_some(token);
            if next.ends_with("online") {
                let a = play(&dir, &edge, token.as_deref(), None);
                assert_eq!(a.player_id().as_ref(), Some(&bob));
            }
            let a = launch(&dir, OFFLINE, token.clone());
            let sees = a.read_save("progress");
            a.write_save("progress", r#"{"level":51}"#);
            until("on the disk", || on_disk(&a.st, Duration::ZERO));
            drop(a);
            let a = play(&dir, &edge, token.as_deref(), None);
            assert_eq!(a.player_id().as_ref(), Some(&bob));
            let his = cloud_of(&w, &format!("{bob}/progress"));
            sign_in(&a, "ada");
            let hers = cloud_of(&w, "p_ada/progress");
            let got = (sees, his, hers);
            let want = (
                Some(r#"{"level":50}"#.to_string()),
                Some(json!({"level":51})),
                Some(json!({"level":2})),
            );
            if got != want {
                wrong.push(format!("{how} {next}: {got:?}"));
            }
            let _ = std::fs::remove_dir_all(dir);
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// A guest signed in to Bob's account and the answer got lost, so their token is refused. What they
    /// saved since goes along, however the game goes on. `other`: the game had another guest's token
    /// than this device's, and Partii has to say that it's them.
    #[test]
    fn a_guest_whose_sign_ins_answer_got_lost_goes_along() {
        let ways = ["again", "page", "start", "token", "other", "older"];
        let mut wrong = vec![];
        for how in ways {
            let w = Shared::default();
            let (edge, _) = world(&w);
            let dir = new_dir("gf-lost");
            let other = how == "other" || how == "older";
            let guest = if other { "guest9" } else { "guest1" };
            let mut a = play(&dir, &edge, None, None);
            if other {
                drop(a);
                a = play(&dir, &edge, Some(&stored(guest)), None);
            }
            {
                let mut w = w.lock().unwrap();
                w.lose = true;
                w.steam = Some("bob");
                w.names = how != "older";
            }
            a.login("email", json!({ "who": "bob" }));
            until("lost", || matches!(a.take_login(), Some(Err(_))));
            w.lock().unwrap().device = Some("bob".into());
            a.write_save("progress", r#"{"level":2}"#);
            until("noticed", || a.signed_out());
            assert_eq!(a.take_player_change(), Some(PlayerChange::PlayerGone));
            assert_eq!(a.files_of(&format!("p_{guest}")), 1);
            match how {
                "again" => sign_in(&a, "bob"),
                "page" => steam_in(&a),
                _ => {
                    drop(a);
                    let token = (how != "start").then(|| stored(guest));
                    a = play(&dir, &edge, token.as_deref(), None);
                }
            }
            assert_eq!(a.player_id().as_deref(), Some("p_bob"));
            let his = cloud_of(&w, "p_bob/progress") == Some(json!({"level":2}));
            // (An edge that doesn't name them: it waits, and is nobody else's.)
            if his != (how != "older") || (a.files_of(&format!("p_{guest}")) == 0) != his {
                wrong.push(how);
            }
            let _ = std::fs::remove_dir_all(dir);
        }
        assert!(wrong.is_empty(), "{wrong:?}");
    }

    /// Then Bob's sign-in ends in the middle of a game too, and there's no connection at the next start.
    /// What he does is never Ada's, whether the game still has his token or not.
    #[test]
    fn an_offline_start_after_two_sign_outs_is_the_last_ones() {
        let mut wrong = vec![];
        for (how, keeps) in [("bob", true), ("new", true), ("bob", false), ("new", false)] {
            let (a, dir, edge, _, w) = ada_signed_out("gf-two", None);
            a.write_save("progress", r#"{"level":2}"#);
            until("noticed", || a.signed_out());
            sign_in(&a, how);
            let bob = a.player_id().unwrap();
            let name = bob.trim_start_matches("p_").to_string();
            assert_eq!(a.take_player_change(), Some(PlayerChange::SignedIn));
            sign_out(&w, &name);
            a.write_save("progress", r#"{"level":50}"#);
            until("noticed", || a.signed_out());
            assert_eq!(a.take_player_change(), Some(PlayerChange::SignInEnded));
            drop(a);
            let token = keeps.then(|| stored(&name));
            let a = launch(&dir, OFFLINE, token.clone());
            let sees = a.read_save("progress");
            a.write_save("progress", r#"{"level":51}"#);
            until("on the disk", || on_disk(&a.st, Duration::ZERO));
            drop(a);
            // Nobody's sign-in is good any more: a guest, whom nothing is handed to.
            let a = play(&dir, &edge, token.as_deref(), None);
            assert_eq!(a.is_guest(), Some(true));
            assert!(a.player_token().is_some());
            assert_eq!(
                keys_of(&w, a.player_id().unwrap().trim_start_matches("p_")).len(),
                0
            );
            sign_in(&a, "ada");
            let hers = cloud_of(&w, "p_ada/progress");
            if sees.as_deref() != Some(r#"{"level":50}"#) || hers != Some(json!({"level":2})) {
                wrong.push(format!("{how}, token kept: {keeps}: {sees:?} {hers:?}"));
            }
            let _ = std::fs::remove_dir_all(dir);
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// Offline, then online, with this token. Offline: who is it, and what do they save as whom.
    fn next_starts(dir: &Path, edge: &str, token: &str) -> (Option<String>, Account) {
        let a = launch(dir, OFFLINE, Some(stored(token)));
        a.write_save("progress", r#"{"level":60}"#);
        until("on the disk", || on_disk(&a.st, Duration::ZERO));
        let whose = lock(&a.st).me().to_string();
        drop(a);
        (Some(whose), play(dir, edge, Some(&stored(token)), None))
    }

    /// The kept token isn't good any more, or isn't of who signed in last.
    #[test]
    fn a_kept_token_that_is_old_or_somebody_elses() {
        // Whose token, whose device, is it over: who plays offline, who online.
        for (kept, device, over, online) in [
            // Bob's is over. The device is his, Ada's, nobody's.
            ("bob", Some("bob"), true, "p_bob"),
            ("bob", Some("ada"), true, "p_ada"),
            ("bob", None, true, "p_guest1"),
            // Ada's was kept, and Bob signed in after.
            ("ada", Some("bob"), true, "p_bob"),
            ("ada", Some("bob"), false, "p_ada"),
        ] {
            let w = Shared::default();
            let (edge, _) = world(&w);
            let dir = new_dir("kt-old");
            w.lock().unwrap().device = Some("ada".into());
            drop(play(&dir, &edge, None, None));
            sign_in(&play(&dir, &edge, None, None), "bob");
            {
                let mut w = w.lock().unwrap();
                w.device = device.map(str::to_string);
                if over {
                    w.end(kept, expired());
                }
            }
            let (offline, a) = next_starts(&dir, &edge, kept);
            let kept = format!("p_{kept}");
            let what = format!("{kept} {device:?} {over}");
            assert_eq!(offline.as_ref(), Some(&kept), "{what}");
            assert_eq!(a.player_id().as_deref(), Some(online), "{what}");
            // What was saved is the kept token's player's, and only theirs.
            for who in ["p_ada", "p_bob", "p_guest1"] {
                let got = cloud_of(&w, &format!("{who}/progress")).is_some();
                assert_eq!(got, who == kept && who == online, "{what} {who}");
            }
            assert_eq!(a.files_of(&kept), (kept != online) as usize, "{what}");
            let told = (kept != online).then_some(if online == "p_guest1" {
                PlayerChange::PlayerGone
            } else {
                PlayerChange::SignedIn
            });
            println!("{what}: told {:?}, {told:?}", a.take_player_change());
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    /// A start with the launcher's token, for somebody else, and then one without the launcher.
    #[test]
    fn a_launchers_token_changes_nothing_for_the_next_start() {
        let w = Shared::default();
        let (edge, _) = world(&w);
        let dir = new_dir("kt-both");
        sign_in(&play(&dir, &edge, None, None), "bob");
        let a = play(&dir, &edge, Some(&stored("cara")), None);
        assert_eq!(a.player_id().as_deref(), Some("p_cara"));
        a.write_save("progress", r#"{"level":7}"#);
        until("saved", || a.pending_writes() == 0);
        drop(a);
        let (offline, a) = next_starts(&dir, &edge, "bob");
        assert_eq!(offline.as_deref(), Some("p_bob"));
        assert_eq!(a.player_id().as_deref(), Some("p_bob"));
        assert_eq!(cloud_of(&w, "p_cara/progress"), Some(json!({"level":7})));
        assert_eq!(cloud_of(&w, "p_bob/progress"), Some(json!({"level":60})));
        let _ = std::fs::remove_dir_all(dir);
    }

    /// The file with the device's id is for the player's own user.
    #[cfg(unix)]
    #[test]
    fn only_the_player_reads_the_devices_id() {
        use std::os::unix::fs::PermissionsExt;
        let dir = new_dir("dev-mode");
        let file = dir.join("partii-device");
        let mode = || std::fs::metadata(&file).unwrap().permissions().mode() & 0o777;
        let id = device_id(&dir);
        assert_eq!(mode(), 0o600);
        // An older version's.
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!((device_id(&dir), mode()), (id, 0o600));
        let _ = std::fs::remove_dir_all(dir);
    }

    /// The player quits right after a save, signed out or without a connection, the disk takes a second
    /// for each step, and the game is killed the moment it let go of the account.
    #[test]
    fn a_save_right_before_the_end_is_kept_on_a_slow_disk() {
        for out in [true, false] {
            let (mut a, dir, ..) = ada_signed_out("slow-end", None);
            a.write_save("progress", r#"{"level":2}"#);
            until("noticed", || a.signed_out());
            until("on the disk", || on_disk(&a.st, Duration::ZERO));
            if !out {
                drop(a);
                a = launch(&dir, OFFLINE, None);
            }
            assert!(a.read_save("progress").is_some());
            SLOW.lock()
                .unwrap()
                .push((dir.clone(), Duration::from_secs(1)));
            a.write_save("progress", r#"{"level":3}"#);
            assert!(!a.wait_until_kept(Duration::ZERO));
            drop(a);
            // Whatever was still to be done isn't: the game is over.
            let there = dir.with_extension("then");
            copy_dir(&dir, &there);
            SLOW.lock().unwrap().retain(|(d, _)| *d != dir);
            let a = launch(&there, OFFLINE, None);
            assert_eq!(
                a.read_save("progress").as_deref(),
                Some(r#"{"level":3}"#),
                "signed out: {out}"
            );
            let _ = std::fs::remove_dir_all(dir);
            let _ = std::fs::remove_dir_all(there);
        }
    }

    /// A phone puts the game away: the save is there before the game says it's done.
    #[test]
    fn a_game_can_wait_until_its_save_is_kept() {
        let dir = new_dir("slow-away");
        let a = launch(&dir, OFFLINE, None);
        SLOW.lock()
            .unwrap()
            .push((dir.clone(), Duration::from_millis(400)));
        a.write_save("progress", r#"{"level":3}"#);
        assert!(!a.wait_until_kept(Duration::from_millis(50)));
        assert!(a.wait_until_kept(Duration::from_secs(20)));
        assert_eq!(kept_on_disk(&dir).len(), 1);
        SLOW.lock().unwrap().retain(|(d, _)| *d != dir);
        a.write_save("progress", r#"{"level":4}"#);
        assert!(a.wait_until_kept(Duration::MAX));
        drop(a);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Partii, as `unlocks` is, and what came in events and reports: `<name> <token's player>`.
    fn told(merged: bool) -> (String, Arc<Mutex<Vec<String>>>) {
        let got = Arc::new(Mutex::new(Vec::new()));
        let (log, rest) = (got.clone(), unlocks(Default::default(), None, merged));
        let (edge, _) = fake(move |call, token, body| {
            let Some(list) = body["events"].as_array().or(body["errors"].as_array()) else {
                return rest(call, token, body);
            };
            for e in list {
                assert!(e.get("player").is_none(), "{e}");
                let name = e["name"].as_str().or(e["message"].as_str()).unwrap();
                let who = token_player(token).unwrap_or_else(|| "-".into());
                log.lock().unwrap().push(format!("{name} {who}"));
            }
            (200, json!({ "ok": true }))
        });
        (edge, got)
    }

    fn tells(dir: &Path, edge: &str, token: Option<String>) -> Account {
        Account::start(AccountConfig {
            edge: edge.into(),
            key: Some("pk_x".into()),
            player_token: token,
            game: "g".into(),
            data_dir: dir.into(),
            ..AccountConfig::default()
        })
    }

    #[test]
    fn events_and_reports_go_out_as_who_played() {
        let _hook = HOOK.lock().unwrap_or_else(|p| p.into_inner());
        let dir = new_dir("events-whose");
        let secs = Duration::from_secs;
        let a = tells(&dir, OFFLINE, Some(token_for("p_ada")));
        a.track("ada_offline", json!({}));
        a.report_error("error", "ada_error", None, json!({}));
        assert!(!a.end_session(secs(5)));
        drop(a);
        // Somebody else plays: what's Ada's is nobody's now.
        let (edge, got) = told(false);
        let a = tells(&dir, &edge, Some(token_for("p_sam")));
        until("ready", || a.ready());
        a.track("sam_online", json!({}));
        assert!(a.end_session(secs(5)));
        let has = |got: &Mutex<Vec<String>>, what: &str| {
            let got = got.lock().unwrap();
            assert!(got.iter().any(|g| g == what), "{what}: {got:?}");
        };
        has(&got, "ada_offline -");
        has(&got, "ada_error -");
        has(&got, "sam_online p_sam");
        // And with Ada back, it's Ada's.
        drop(a);
        let a = tells(&dir, OFFLINE, Some(token_for("p_ada")));
        a.track("ada_again", json!({}));
        assert!(!a.end_session(secs(5)));
        drop(a);
        let a = tells(&dir, &edge, Some(token_for("p_ada")));
        until("ready", || a.ready());
        assert!(a.end_session(secs(5)));
        has(&got, "ada_again p_ada");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_guests_events_go_along_only_with_the_guest() {
        let _hook = HOOK.lock().unwrap_or_else(|p| p.into_inner());
        for (merged, whose) in [(true, "p_ada"), (false, "-")] {
            let dir = new_dir("events-along");
            let a = tells(&dir, OFFLINE, None);
            a.track("guest_offline", json!({}));
            assert!(!a.end_session(Duration::from_secs(5)));
            drop(a);
            let (edge, got) = told(merged);
            let a = tells(&dir, &edge, None);
            until("ready", || a.ready());
            a.track("guest_online", json!({}));
            a.login("email", json!({}));
            until("ada", || a.player_id().as_deref() == Some("p_ada"));
            until("known", || lock(&a.st).moving.is_none());
            a.track("ada_online", json!({}));
            assert!(a.end_session(Duration::from_secs(5)));
            let got = got.lock().unwrap().clone();
            for what in ["guest_offline", "guest_online"] {
                assert!(got.contains(&format!("{what} {whose}")), "{got:?}");
            }
            assert!(got.contains(&"ada_online p_ada".into()), "{got:?}");
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn a_crash_is_its_players_and_forgotten_with_them() {
        let _hook = HOOK.lock().unwrap_or_else(|p| p.into_inner());
        let dir = new_dir("crash-whose");
        let token = || Some(token_for("p_ada"));
        let crash = |a: &Account, held: bool| {
            analytics::install_hook(dir.clone(), None);
            // (Other tests start accounts meanwhile.)
            analytics::plays(&a.st);
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let _held = held.then(|| lock(&a.st));
                panic!("whose crash")
            }));
            let _ = std::panic::take_hook();
        };
        let read = || std::fs::read_to_string(dir.join("partii-panic.json")).unwrap_or_default();
        let a = tells(&dir, OFFLINE, token());
        crash(&a, false);
        assert!(read().contains("p_ada"), "{}", read());
        a.forget_player();
        assert!(!read().contains("p_ada"), "{}", read());
        a.end_session(Duration::from_secs(5));
        let kept = std::fs::read_to_string(dir.join("partii-analytics-g.json")).unwrap();
        assert!(!kept.contains("p_ada"), "{kept}");
        drop(a);
        // One that has the state in its hands is still written down.
        let a = tells(&dir, OFFLINE, token());
        crash(&a, true);
        let list: Vec<Value> = serde_json::from_str(&read()).unwrap();
        assert!(list.iter().any(|p| p.get("player").is_none()), "{list:?}");
        drop(a);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Signed out in the game and started again at once: the files keep the next account's save, whenever
    /// the last one's answers come.
    #[test]
    fn the_files_are_the_next_accounts() {
        let dir = new_dir("let-go");
        // (Partii's answers take a while.)
        let edge = || {
            let (edge, _) = fake(|_, _, _| {
                settle(700);
                no(503, "unavailable")
            });
            edge
        };
        let a = launch(&dir, &edge(), Some(token_for("p_ada")));
        a.write_save("progress", r#"{"level":1}"#);
        drop(a);
        let b = launch(&dir, OFFLINE, Some(token_for("p_ada")));
        assert_eq!(b.read_save("progress").as_deref(), Some(r#"{"level":1}"#));
        for path in waiting_files(&dir) {
            std::fs::remove_file(path).unwrap();
        }
        settle(2000);
        assert!(waiting_files(&dir).is_empty(), "written after the end");
        drop(b);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// The sign-in is faster than the first look at the folder: a file from the last start is still this
    /// game's own, and goes once Partii has the save.
    #[test]
    fn a_save_sent_before_the_disk_is_ready_leaves_no_file() {
        let dir = new_dir("early-sent");
        let w = Shared::default();
        let (edge, _) = world(&w);
        drop(play(&dir, &edge, None, None));
        let a = launch_with(&dir, OFFLINE, None);
        a.write_save("progress", r#"{"level":1}"#);
        drop(a);
        let waits = || !files_of(&dir).load().0.is_empty();
        assert!(waits());
        let one = files_of(&dir)
            .locked(Duration::from_secs(2))
            .expect("the lock");
        let a = play(&dir, &edge, None, None);
        until("sent", || a.pending_writes() == 0);
        drop(one);
        until("on the disk", || on_disk(&a.st, Duration::ZERO));
        assert!(!waits(), "it would be sent again");
        drop(a);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Another process of the game has the folder for longer than one waits, and writes its own.
    #[test]
    fn two_that_queue_achievements_on_a_slow_disk_keep_both() {
        let dir = new_dir("queue-two");
        let a = launch(&dir, OFFLINE, None);
        until("nothing to write", || on_disk(&a.st, Duration::ZERO));
        let file = dir.join("partii-achievements-g.json");
        let one = files_of(&dir)
            .locked(Duration::from_secs(2))
            .expect("the lock");
        a.unlock_achievement("ours");
        // (Twice as long as one waits: the first look at the folder waits too.)
        settle(6000);
        assert!(!file.exists(), "written while another has the folder");
        let theirs = json!([{ "id": "theirs", "progress": null, "at": 1, "player": "p_sam" }]);
        std::fs::write(&file, theirs.to_string()).unwrap();
        drop(one);
        until("both", || {
            let ids: Vec<String> = read_queue(&file).into_iter().map(|a| a.id).collect();
            ids == ["theirs", "ours"]
        });
        drop(a);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// `end_session` and letting go of the account wait 2 seconds in all, and again after the disk was
    /// done.
    #[test]
    fn a_disk_that_hangs_holds_the_end_up_once() {
        let dir = new_dir("slow-hangs");
        let a = launch(&dir, OFFLINE, None);
        let slow = |takes| SLOW.lock().unwrap().push((dir.clone(), takes));
        let fast = || SLOW.lock().unwrap().retain(|(d, _)| *d != dir);
        slow(Duration::from_secs(4));
        a.write_save("progress", r#"{"level":1}"#);
        let since = Instant::now();
        a.end_session(Duration::ZERO);
        assert!(since.elapsed() >= saves::QUIT_WAIT);
        a.files_done();
        assert!(
            since.elapsed() < saves::QUIT_WAIT * 3 / 2,
            "{:?}",
            since.elapsed()
        );
        // The game went on after all.
        fast();
        until("on the disk", || on_disk(&a.st, Duration::ZERO));
        slow(Duration::from_millis(500));
        a.write_save("progress", r#"{"level":2}"#);
        drop(a);
        fast();
        let a = launch(&dir, OFFLINE, None);
        assert_eq!(a.read_save("progress").as_deref(), Some(r#"{"level":2}"#));
        drop(a);
        let _ = std::fs::remove_dir_all(dir);
    }

    fn copy_dir(from: &Path, to: &Path) {
        std::fs::create_dir_all(to).unwrap();
        for e in std::fs::read_dir(from).unwrap().flatten() {
            let to = to.join(e.file_name());
            match e.path().is_dir() {
                true => copy_dir(&e.path(), &to),
                // (One that's just being moved into place is gone by now.)
                false => drop(std::fs::copy(e.path(), to)),
            }
        }
    }

    /// The files as 0.4.3 writes them: nothing in them says that it was certain who played.
    fn as_043(folder: &Path) {
        let _ = std::fs::remove_file(folder.join("named"));
        for e in std::fs::read_dir(folder).unwrap().flatten() {
            let (path, end) = (
                e.path(),
                e.path().extension().unwrap_or_default().to_owned(),
            );
            if end == "held" {
                std::fs::remove_file(&path).unwrap();
            } else if end == "wait" || end == "conflict" {
                let text = std::fs::read_to_string(&path).unwrap();
                let mut k: Value = serde_json::from_str(text.split_once('\n').unwrap().1).unwrap();
                k.as_object_mut().unwrap().remove("sure");
                std::fs::write(&path, saves::with_sum(&k.to_string())).unwrap();
            }
        }
    }

    /// Ada left level 2 here when she was signed out, and Bob signed in: `now` is on Partii as his. The
    /// files still name her, as 0.4.3 left them. `first`: he had played here before she did.
    fn wrong_files(name: &str, first: bool) -> (PathBuf, String, Shared) {
        let w = Shared::default();
        let (edge, _) = world(&w);
        let dir = new_dir(name);
        let folder = dir.join("partii-saves-g");
        let a = play(&dir, &edge, None, None);
        if first {
            sign_in(&a, "bob");
            settle(20);
        }
        sign_in(&a, "ada");
        a.write_save("progress", r#"{"level":1}"#);
        until("saved", || a.pending_writes() == 0);
        sign_out(&w, "ada");
        a.write_save("progress", r#"{"level":2}"#);
        until("noticed", || a.signed_out());
        until("on the disk", || on_disk(&a.st, Duration::ZERO));
        let read = |f: &str| {
            let at = folder.join(f).metadata().unwrap().modified().unwrap();
            (folder.join(f), std::fs::read(folder.join(f)).unwrap(), at)
        };
        let hers = ["guest", "account"].map(read);
        settle(20);
        sign_in(&a, "bob");
        a.write_save("progress", r#"{"level":50}"#);
        until("saved", || a.pending_writes() == 0);
        drop(a);
        for (path, text, at) in &hers {
            std::fs::write(path, text).unwrap();
            let f = std::fs::OpenOptions::new().append(true).open(path);
            f.unwrap().set_modified(*at).unwrap();
        }
        as_043(&folder);
        settle(20);
        (dir, edge, w)
    }

    /// Bob plays without a connection, under her name.
    fn plays_offline(dir: &Path, level: u32) {
        let a = launch_with(dir, OFFLINE, None);
        assert!(a.read_save("progress").is_some());
        a.write_save("progress", &json!({ "level": level }).to_string());
        until("on the disk", || on_disk(&a.st, Duration::ZERO));
    }

    /// Everything that's put aside for who plays, answered one start after the other.
    fn aside(dir: &Path, edge: &str) -> Vec<String> {
        let mut all = vec![];
        loop {
            let a = play(dir, edge, None, None);
            let Some(k) = a.take_save_conflict() else {
                return all;
            };
            all.push(k.contents);
            assert!(all.len() < 5, "the same again: {all:?}");
            a.save_conflict_done(&k.slot);
            until("on the disk", || on_disk(&a.st, Duration::ZERO));
        }
    }

    /// Ada signs in again: what she had goes up, and the levels in `offered` she's asked about.
    fn ada_is_back(dir: &Path, edge: &str, w: &Shared, level: u32, offered: &[u32], what: &str) {
        let a = play(dir, edge, None, None);
        assert_eq!(keys_of(w, "guest"), Vec::<String>::new(), "{what}");
        sign_in(&a, "ada");
        w.lock().unwrap().device = Some("ada".into());
        until("sent", || a.pending_writes() == 0);
        assert_eq!(
            cloud_of(w, "p_ada/progress"),
            Some(json!({ "level": level })),
            "{what}"
        );
        drop(a);
        let want = Vec::from_iter(offered.iter().map(|l| json!({ "level": l }).to_string()));
        assert_eq!(aside(dir, edge), want, "{what}");
        assert_eq!(
            cloud_of(w, "p_ada/progress"),
            Some(json!({ "level": level })),
            "{what}"
        );
    }

    /// Whoever Partii names at the next start, it isn't Ada: Bob, a new guest since he signed out
    /// everywhere, or a third account.
    #[test]
    fn saves_with_the_wrong_name_are_never_sent_whoever_plays_next() {
        for next in ["bob", "guest", "cara"] {
            let (dir, edge, w) = wrong_files("rp-next", false);
            plays_offline(&dir, 51);
            plays_offline(&dir, 52);
            match next {
                "guest" => sign_out(&w, "bob"),
                next => w.lock().unwrap().device = Some(next.into()),
            }
            let a = play(&dir, &edge, None, None);
            assert_eq!(a.take_save_conflict(), None, "{next}");
            assert_eq!(cloud_of(&w, "p_bob/progress"), Some(json!({"level":50})));
            assert_eq!(cloud_of(&w, "p_ada/progress"), Some(json!({"level":1})));
            drop(a);
            ada_is_back(&dir, &edge, &w, 2, &[52], next);
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    /// 0.4.3 started with a connection in between, and wrote the right player into the files. Or this
    /// version did, and stopped before it was done with the saves.
    #[test]
    fn saves_with_the_wrong_name_are_found_also_later() {
        for how in ["0.4.3", "stopped"] {
            let (dir, edge, w) = wrong_files("rp-later", false);
            plays_offline(&dir, 52);
            let folder = dir.join("partii-saves-g");
            for f in ["guest", "account"] {
                std::fs::write(folder.join(f), saves::with_sum("p_bob")).unwrap();
            }
            if how == "0.4.3" {
                as_043(&folder);
            }
            // Hers from before was written over by 0.4.3, or is still held.
            let level = if how == "0.4.3" { 1 } else { 2 };
            drop(play(&dir, &edge, None, None));
            ada_is_back(&dir, &edge, &w, level, &[52], how);
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    /// Ada hasn't answered yet about another save: both are offered, one after the other.
    #[test]
    fn a_save_put_aside_before_stays() {
        for merge in [None, Some(higher as Merge)] {
            let (dir, edge, w) = wrong_files("rp-both", false);
            plays_offline(&dir, 52);
            let folder = dir.join("partii-saves-g");
            let files = std::fs::read_dir(&folder)
                .unwrap()
                .flatten()
                .map(|e| e.path());
            let wait = files
                .into_iter()
                .find(|p| p.extension().is_some_and(|x| x == "wait"));
            let wait = wait.unwrap();
            let text = std::fs::read_to_string(&wait).unwrap();
            let mut k: Value = serde_json::from_str(text.split_once('\n').unwrap().1).unwrap();
            (k["data"], k["id"], k["conflict"]) = (json!(r#"{"level":7}"#), json!(7), json!(true));
            k["knows"] = json!([]);
            let old = saves::with_sum(&k.to_string());
            std::fs::write(wait.with_extension("conflict"), old).unwrap();
            drop(play(&dir, &edge, None, merge));
            ada_is_back(&dir, &edge, &w, 2, &[7, 52], "both");
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    /// The game is closed before anything was tried: what Bob saved has only the words of Ada's refused
    /// save, and that isn't Partii's word that it's hers.
    #[test]
    fn a_save_over_a_refused_one_isnt_certain_for_its_words() {
        let (dir, edge, w) = wrong_files("rp-words", false);
        plays_offline(&dir, 52);
        settle(300);
        let mut waits = files_of(&dir).load().0;
        let k = waits.iter_mut().find(|k| !k.conflict).unwrap();
        assert_eq!(k.data, r#"{"level":52}"#);
        k.why = "Not saved yet: you're signed out. Sign in again and it will be saved.".into();
        (k.again, k.sure) = (false, false);
        let path = files_of(&dir).path(&(k.player.clone(), k.slot.clone(), saves::Kind::Wait));
        std::fs::write(
            path,
            saves::with_sum(&serde_json::to_string(&json!(k)).unwrap()),
        )
        .unwrap();
        let again = files_of(&dir).load().0;
        assert!(again.iter().any(|k| !k.conflict && !k.sure), "certain");
        drop(play(&dir, &edge, None, None));
        ada_is_back(&dir, &edge, &w, 2, &[52], "words");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// This version knew who plays, and then an older one started here, with which Bob signed in while
    /// the files went on naming Ada.
    #[test]
    fn after_a_start_of_an_older_version_nothing_is_certain() {
        for older in [true, false] {
            let (dir, edge, w) = wrong_files("rp-mixed", false);
            let folder = dir.join("partii-saves-g");
            Store::new(folder.clone(), dir.join("q")).trust("p_ada");
            if older {
                // (What it does at each start with a file it doesn't know.)
                let f = std::fs::OpenOptions::new()
                    .append(true)
                    .open(folder.join("named"))
                    .unwrap();
                f.set_modified(std::time::SystemTime::now()).unwrap();
            }
            plays_offline(&dir, 52);
            let a = play(&dir, &edge, None, None);
            drop(a);
            let (level, offered) = if older { (2, vec![52]) } else { (52, vec![]) };
            ada_is_back(&dir, &edge, &w, level, &offered, &format!("older: {older}"));
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    /// Bob played here before Ada did: nothing in the list of who played says that he came again.
    #[test]
    fn saves_with_the_wrong_name_are_found_when_he_was_here_first() {
        let (dir, edge, w) = wrong_files("rp-first", true);
        plays_offline(&dir, 51);
        plays_offline(&dir, 52);
        drop(play(&dir, &edge, None, None));
        assert_eq!(cloud_of(&w, "p_bob/progress"), Some(json!({"level":50})));
        ada_is_back(&dir, &edge, &w, 2, &[52], "first");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// 0.4.3 let Bob write over hers: nobody can bring it back, and his still isn't sent as hers.
    #[test]
    fn what_the_older_version_wrote_over_is_gone_and_nothing_else() {
        let (dir, edge, w) = wrong_files("rp-over", false);
        plays_offline(&dir, 52);
        as_043(&dir.join("partii-saves-g"));
        drop(play(&dir, &edge, None, None));
        ada_is_back(&dir, &edge, &w, 1, &[52], "over");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Partii says that the device is hers, or nobody else ever played here: older saves are sent as
    /// ever, and nobody is asked.
    #[test]
    fn older_saves_that_are_right_are_sent() {
        for (others, held) in [(true, false), (true, true), (false, false)] {
            let w = Shared::default();
            let (edge, _) = world(&w);
            let dir = new_dir("rp-right");
            let a = play(&dir, &edge, None, None);
            if others {
                sign_in(&a, "bob");
            }
            sign_in(&a, "ada");
            w.lock().unwrap().device = Some("ada".into());
            until("on the disk", || on_disk(&a.st, Duration::ZERO));
            drop(a);
            plays_offline_fresh(&dir, 2);
            as_043(&dir.join("partii-saves-g"));
            if held {
                plays_offline(&dir, 3);
            }
            if !others {
                // Also when the device isn't hers any more: then it waits for her.
                sign_out(&w, "ada");
            }
            let a = play(&dir, &edge, None, None);
            if !others {
                sign_in(&a, "ada");
            }
            until("sent", || a.pending_writes() == 0);
            let level = if held { 3 } else { 2 };
            assert_eq!(
                cloud_of(&w, "p_ada/progress"),
                Some(json!({ "level": level }))
            );
            drop(a);
            assert_eq!(aside(&dir, &edge), Vec::<String>::new());
            let left = std::fs::read_dir(dir.join("partii-saves-g"))
                .unwrap()
                .flatten();
            let left = left.map(|e| e.file_name().to_string_lossy().into_owned());
            assert!(left.into_iter().all(|f| !f.ends_with(".held")));
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    fn plays_offline_fresh(dir: &Path, level: u32) {
        let a = launch_with(dir, OFFLINE, None);
        let _ = a.read_save("progress");
        a.write_save("progress", &json!({ "level": level }).to_string());
        until("on the disk", || on_disk(&a.st, Duration::ZERO));
    }

    /// Saved, let go at once (a sign-out in the game), and Partii's yes comes a moment later: with it
    /// the save is done here, and what she saves elsewhere stays the newest. `next`: another account
    /// starts before the yes, hers or somebody else's.
    #[test]
    fn a_yes_after_letting_go_still_counts() {
        for last in [true, false] {
            for next in [None, Some("ada"), Some("bob")] {
                let (w, dir) = (Shared::default(), new_dir("let-go-yes"));
                let answers = answers_of(&w);
                let (edge, _) = fake(move |c, t, b| {
                    let is = answers(c, t, b);
                    if c.starts_with("PUT") {
                        settle(400);
                    }
                    is
                });
                let start = |who: &str| {
                    Account::start(AccountConfig {
                        edge: edge.clone(),
                        key: Some("pk_x".into()),
                        player_token: Some(stored(who)),
                        game: "g".into(),
                        data_dir: dir.clone(),
                        slots: vec!["progress".into()],
                        last_write_wins: last.then(|| "progress".into()).into_iter().collect(),
                        analytics: false,
                        ..AccountConfig::default()
                    })
                };
                let a = start("ada");
                until("ready", || a.ready());
                a.write_save("progress", r#"{"level":1}"#);
                settle(100);
                drop(a);
                if let Some(who) = next {
                    let a = start(who);
                    until("ready", || a.ready());
                    until("sent", || a.pending_writes() == 0);
                    drop(a);
                }
                until("removed", || waiting_files(&dir).is_empty());
                {
                    let cloud = w.lock().unwrap().cloud.clone();
                    let rev = cloud.lock().unwrap()["p_ada/progress"].0;
                    put(&cloud, "p_ada/progress", rev + 1, json!({"level":30}));
                }
                let a = start("ada");
                until("ready", || a.ready());
                until("sent", || a.pending_writes() == 0);
                assert_eq!(cloud_of(&w, "p_ada/progress"), Some(json!({"level":30})));
                assert!(a.take_save_conflict().is_none(), "{last} {next:?}");
                drop(a);
                let _ = std::fs::remove_dir_all(dir);
            }
        }
    }

    /// Also while the last one waits for its next try.
    #[test]
    fn the_next_account_signs_in_at_once() {
        let _quiet = QUIET.lock().unwrap_or_else(|p| p.into_inner());
        let dir = new_dir("next-at-once");
        let a = launch(&dir, OFFLINE, None);
        // Its tries are seconds apart by now.
        settle(7000);
        assert!(!a.ready());
        drop(a);
        let (edge, _) = fake(partii(Cloud::default(), false));
        let since = Instant::now();
        let a = play(&dir, &edge, None, None);
        assert!(
            since.elapsed() < Duration::from_millis(1500),
            "{:?}",
            since.elapsed()
        );
        drop(a);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// The game runs twice, and one of them has got the save to Partii: that's enough, also for the
    /// other one, whose connection comes back later.
    #[test]
    fn a_save_is_sent_by_one_of_two_games() {
        // `more`: and it has saved again since, which waits.
        for (last, more) in [(true, false), (false, false), (true, true), (false, true)] {
            let (w, dir) = (Shared::default(), new_dir("two-sent"));
            let down = Arc::new(std::sync::atomic::AtomicBool::new(true));
            let (answers, is) = (answers_of(&w), down.clone());
            let (late, _) =
                fake(
                    move |c, t, b| match is.load(std::sync::atomic::Ordering::SeqCst) {
                        true => no(503, "down"),
                        false => answers(c, t, b),
                    },
                );
            let out = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let (answers, is) = (answers_of(&w), out.clone());
            let (edge, _) =
                fake(
                    move |c, t, b| match is.load(std::sync::atomic::Ordering::SeqCst) {
                        true => no(503, "down"),
                        false => answers(c, t, b),
                    },
                );
            let start = |edge: &str| {
                Account::start(AccountConfig {
                    edge: edge.into(),
                    key: Some("pk_x".into()),
                    player_token: Some(stored("ada")),
                    game: "g".into(),
                    data_dir: dir.clone(),
                    slots: vec!["progress".into()],
                    last_write_wins: last.then(|| "progress".into()).into_iter().collect(),
                    analytics: false,
                    ..AccountConfig::default()
                })
            };
            let a = start(&late);
            a.write_save("progress", r#"{"level":1}"#);
            until("on the disk", || on_disk(&a.st, Duration::ZERO));
            let b = start(&edge);
            until("ready", || b.ready());
            until("sent", || b.pending_writes() == 0);
            until("removed", || waiting_files(&dir).is_empty());
            if more {
                out.store(true, std::sync::atomic::Ordering::SeqCst);
                b.write_save("progress", r#"{"level":2}"#);
                until("on the disk", || on_disk(&b.st, Duration::ZERO));
            }
            let cloud = w.lock().unwrap().cloud.clone();
            put(&cloud, "p_ada/progress", 2, json!({"level":30}));
            down.store(false, std::sync::atomic::Ordering::SeqCst);
            until("ready again", || a.ready());
            until("done", || a.pending_writes() == 0);
            assert_eq!(cloud_of(&w, "p_ada/progress"), Some(json!({"level":30})));
            assert!(a.take_save_conflict().is_none(), "last write wins: {last}");
            assert_eq!(a.read_save("progress").as_deref(), Some(r#"{"level":30}"#));
            drop((a, b));
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    /// The game runs twice without a connection, and both write again and again.
    #[test]
    fn two_games_that_wait_keep_what_both_saved() {
        let dir = new_dir("two-wait");
        let two = [(); 2].map(|()| launch_with(&dir, OFFLINE, Some(merge_objects)));
        for n in 0..4 {
            for (i, a) in two.iter().enumerate() {
                let mine: serde_json::Map<String, Value> =
                    (0..=n).map(|n| (format!("{i}-{n}"), json!(1))).collect();
                a.write_save("progress", &json!(mine).to_string());
                until("on the disk", || on_disk(&a.st, Duration::ZERO));
            }
        }
        drop(two);
        let w = Shared::default();
        let (edge, _) = world(&w);
        let a = play(&dir, &edge, None, Some(merge_objects));
        until("sent", || a.pending_writes() == 0);
        let there = cloud_of(&w, "p_guest1/progress").unwrap();
        assert_eq!(there.as_object().unwrap().len(), 8, "{there}");
        drop(a);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// The player is forgotten while a batch is on its way: all that's queued after it still goes,
    /// and nothing of the guest they were before.
    #[test]
    fn after_forgetting_a_player_all_the_rest_is_sent() {
        let got = Arc::new(Mutex::new(Vec::<String>::new()));
        let log = got.clone();
        let rest = unlocks(Default::default(), None, true);
        let (edge, _) = fake_with(
            move |c, t, b| {
                let Some(list) = b["events"].as_array() else {
                    return rest(c, t, b);
                };
                for e in list {
                    assert!(e.get("queued").is_none(), "{e}");
                    log.lock().unwrap().push(e["name"].as_str().unwrap().into());
                }
                (200, json!({ "ok": true }))
            },
            Some(Box::new(|| (Duration::ZERO, Duration::from_millis(600)))),
        );
        let dir = new_dir("forget-flight");
        let a = tells(&dir, &edge, Some(token_for("p_guest")));
        until("ready", || a.ready());
        std::thread::scope(|s| {
            s.spawn(|| a.end_session(Duration::from_secs(3)));
            settle(200);
            a.track("guests", json!({}));
            a.login("email", json!({}));
            until("login", || a.take_login() == Some(Ok(())));
        });
        for i in 0..5 {
            a.track(&format!("ada{i}"), json!({}));
        }
        std::thread::scope(|s| {
            s.spawn(|| a.end_session(Duration::from_secs(3)));
            settle(250);
            a.track("guests", json!({}));
            a.forget_player();
            for i in 0..9 {
                a.track(&format!("after{i}"), json!({}));
            }
        });
        assert!(a.end_session(Duration::from_secs(5)));
        let got = got.lock().unwrap().clone();
        for i in 0..9 {
            let name = format!("after{i}");
            assert_eq!(got.iter().filter(|n| **n == name).count(), 1, "{got:?}");
        }
        drop(a);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Who was a guest before is forgotten with the player.
    #[test]
    fn forgetting_a_player_forgets_the_guest_they_were() {
        let dir = new_dir("forget-guest");
        let rest = unlocks(Default::default(), None, true);
        let (edge, _) = fake(move |c, t, b| match b["events"].is_array() {
            true => no(503, "down"),
            false => rest(c, t, b),
        });
        let a = tells(&dir, &edge, Some(token_for("p_guest")));
        until("ready", || a.ready());
        a.track("as_guest", json!({}));
        a.login("email", json!({}));
        until("login", || a.take_login() == Some(Ok(())));
        a.track("as_ada", json!({}));
        assert!(!a.end_session(Duration::from_secs(3)));
        let file = dir.join("partii-analytics-g.json");
        let there = std::fs::read_to_string(&file).unwrap();
        assert!(there.contains("as_guest") && there.contains("p_guest"));
        a.forget_player();
        let there = std::fs::read_to_string(&file).unwrap_or_default();
        assert!(!there.contains("p_guest") && !there.contains("p_ada"));
        drop(a);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// That includes what an account that was let go still has of them.
    #[test]
    fn a_forgotten_player_stays_forgotten() {
        let dir = new_dir("forget-last");
        let (down, _) = fake_with(
            |_, _, _| no(503, "down"),
            Some(Box::new(|| (Duration::ZERO, Duration::from_millis(800)))),
        );
        let a = tells(&dir, &down, Some(token_for("p_ada")));
        a.track("first", json!({}));
        let st = Arc::downgrade(&a.st);
        drop(a);
        settle(50);
        let b = tells(&dir, OFFLINE, Some(token_for("p_ada")));
        b.forget_player();
        until("ends", || st.strong_count() == 0);
        settle(1200);
        let file = dir.join("partii-analytics-g.json");
        let there = std::fs::read_to_string(&file).unwrap_or_default();
        assert!(!there.contains("p_ada"), "{there}");
        drop(b);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// An account that was let go ends, and leaves the next one's events in the file.
    #[test]
    fn each_accounts_events_wait_for_themselves() {
        let _hook = HOOK.lock().unwrap_or_else(|p| p.into_inner());
        let dir = new_dir("events-next");
        let (up, _) = told(false);
        // (Its answer comes when the next account has written its own.)
        let (edge, _) = fake_with(
            |_, _, _| (200, json!({ "ok": true })),
            Some(Box::new(|| (Duration::ZERO, Duration::from_millis(900)))),
        );
        let a = tells(&dir, &edge, Some(token_for("p_ada")));
        a.track("adas", json!({}));
        let st = Arc::downgrade(&a.st);
        drop(a);
        settle(100);
        let b = tells(&dir, OFFLINE, Some(token_for("p_sam")));
        b.track("sams", json!({}));
        assert!(!b.end_session(Duration::from_secs(5)));
        until("ends", || st.strong_count() == 0);
        let there = std::fs::read_to_string(dir.join("partii-analytics-g.json")).unwrap();
        assert!(there.contains("sams") && !there.contains("adas"), "{there}");
        drop(b);
        // One that can't send leaves its own next to them.
        let c = tells(&dir, OFFLINE, Some(token_for("p_ada")));
        c.track("adas_again", json!({}));
        drop(c);
        let file = dir.join("partii-analytics-g.json");
        let both = |t: String| t.contains("sams") && t.contains("adas_again");
        until("kept", || std::fs::read_to_string(&file).is_ok_and(both));
        drop(up);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// An answer about what somebody owns belongs to the player who asked, however late it comes, and
    /// an offline start unlocks for that player.
    #[test]
    fn what_somebody_owns_is_theirs_alone() {
        let dir = new_dir("owns-late");
        let start = |edge: &str, who: &str| {
            let a = tells(&dir, edge, Some(token_for(who)));
            a.set_analytics(false);
            a
        };
        let owned = |late: u64| {
            fake_with(
                move |c, t, _| {
                    let hers = token_player(t).as_deref() == Some("p_ada");
                    let owns = json!([{ "game": "g", "sku": "full" }]);
                    let id = token_player(t).unwrap_or_default();
                    let owns = if hers { owns } else { json!([]) };
                    if c.contains("entitlements") && hers {
                        settle(late);
                    }
                    (
                        200,
                        json!({ "ok": true, "player": { "id": id, "providers": ["email"] },
                        "entitlements": owns, "achievements": [], "items": [], "signed": "" }),
                    )
                },
                Some(Box::new(|| (Duration::ZERO, Duration::ZERO))),
            )
            .0
        };
        let a = start(&owned(700), "p_ada");
        settle(400);
        drop(a);
        let b = start(&owned(0), "p_sam");
        until("ready", || b.ready());
        assert_eq!(b.owns("full"), Some(false));
        drop(b);
        settle(1000);
        let b = start(OFFLINE, "p_sam");
        assert_ne!(b.owns("full"), Some(true));
        drop(b);
        // Hers is hers, also offline.
        let a = start(&owned(0), "p_ada");
        until("ready", || a.ready());
        drop(a);
        let b = start(OFFLINE, "p_sam");
        assert_eq!(b.owns("full"), None);
        drop(b);
        let a = start(OFFLINE, "p_ada");
        assert_eq!(a.owns("full"), Some(true));
        drop(a);
        let _ = std::fs::remove_dir_all(dir);
    }

    mod orders;
}
