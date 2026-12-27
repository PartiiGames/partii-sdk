//! The saves on this device: what waits for Partii, and the last copy Partii had.
//!
//! * In memory: `State::kept` (a write the platform doesn't have yet, one per player and slot; and
//!   the ones another device's save won over) and `State::saves` (the platform's copy).
//! * On disk, in `partii-saves-<game>/`: one file for each, written by a thread of its own (`disk`),
//!   so neither the game's frame nor a hanging request holds it up.
//! * To the platform: `send_kept`, from the account's worker only.
//!
//! A write names the revision it was made from. That's only ever one whose content the game was
//! given (`State::given`): else the platform answers with a conflict, and nothing is written over
//! progress the game never saw.

use std::cell::Cell;
use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime};

use partii_client::Client;
use serde_json::{json, Value};

use crate::{ask, lock, log_once, pause, refusal, waiting_words, waits, AccountConfig, Merge};
use crate::{QueuedAchievement, Reply, State, NO_ANSWER, TRYING_AGAIN};

/// A write the platform doesn't have.
#[derive(serde::Serialize, serde::Deserialize, Clone, Debug)]
pub(crate) struct KeptSave {
    pub slot: String,
    /// The JSON text as the game wrote it.
    pub data: String,
    /// The platform's revision this was made from (0: none, or not known). Partii only takes it
    /// while that's still the newest.
    pub base: i64,
    /// Whose it is. Never sent as anyone else. "": a token that doesn't say, not signed in yet.
    pub player: String,
    /// Why it waits, in words. Empty: not answered yet.
    pub why: String,
    /// No answer, or Partii was down or busy: it's sent again by itself. Else it waits for a sign-in.
    #[serde(default)]
    pub again: bool,
    /// When the game wrote it, by this device's clock (ms). None: an older version did.
    #[serde(default)]
    pub at: Option<u64>,
    /// Another device's save stayed; this one is for `take_save_conflict`, never sent.
    #[serde(default)]
    pub conflict: bool,
    /// What was sent without an answer (`print_of`): Partii may have stored it after all.
    #[serde(default)]
    pub sent: Vec<u64>,
    /// The game wrote it without having read the slot (`unread_words`).
    #[serde(default)]
    pub unread: bool,
    /// One write of the game: a newer one has another number.
    #[serde(default)]
    pub id: u64,
    /// The ones before it that it was made from: it takes their place, whoever still has them.
    #[serde(default)]
    pub knows: Vec<u64>,
    /// An older one of this player that the game didn't know of when it wrote this: merged in
    /// before it's sent.
    #[serde(default)]
    pub unseen: Option<Box<KeptSave>>,
    /// It was certain who played when it was written. Until 0.4.4 nobody wrote that down, and it
    /// wasn't always (`Store::may_be_anothers`). Without it, it's never sent (`mend`).
    #[serde(default)]
    pub sure: bool,
    /// `take_save_conflict` gave it in this run. It stays until the game wrote it back, or said it's
    /// done with it.
    #[serde(skip)]
    pub taken: bool,
    /// The game knows of it: it wrote it in this run, or read it.
    #[serde(skip)]
    pub fresh: bool,
    /// Not the game's latest word: it couldn't be sent when it was written.
    #[serde(skip)]
    pub waited: bool,
    /// Refused or unanswered this many times in a row, and not to be sent before `next`.
    #[serde(skip)]
    pub tries: u32,
    #[serde(skip)]
    pub next: Option<Instant>,
    /// Tries that ran out of time (`too_slow`).
    #[serde(skip)]
    pub slow: u32,
    /// `data` and `unseen` as one, once the merge has run.
    #[serde(skip)]
    pub both: Option<String>,
}

impl KeptSave {
    fn due(&self) -> bool {
        self.next.is_none_or(|t| t <= Instant::now())
    }
}

/// What a file holds.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub(crate) enum Kind {
    Wait,
    Conflict,
    Seen,
}

impl Kind {
    fn ext(self) -> &'static str {
        match self {
            Kind::Wait => "wait",
            Kind::Conflict => "conflict",
            Kind::Seen => "seen",
        }
    }
}

/// player, slot, kind: one file.
pub(crate) type Key = (String, String, Kind);

/// The platform's copy of a slot, on disk (`Kind::Seen`).
#[derive(serde::Serialize, serde::Deserialize)]
struct Seen {
    slot: String,
    rev: i64,
    data: String,
}

fn new_id() -> u64 {
    let mut b = [0u8; 8];
    let _ = getrandom::fill(&mut b);
    u64::from_le_bytes(b)
}

fn hash(h: &mut u64, bytes: &[u8]) {
    for b in bytes {
        *h = (*h ^ *b as u64).wrapping_mul(0x100_0000_01b3);
    }
    // A mark that is in no UTF-8 text, so "a","b" isn't "ab".
    *h = (*h ^ 0xff).wrapping_mul(0x100_0000_01b3);
}

const HASH: u64 = 0xcbf2_9ce4_8422_2325;

fn hash_of(bytes: &[u8]) -> u64 {
    let mut h = HASH;
    hash(&mut h, bytes);
    h
}

/// A short print of some JSON, the same after the platform stored it: the order of keys and how a
/// number is written (2.0, 2) don't count.
pub(crate) fn print_of(v: &Value) -> u64 {
    fn walk(h: &mut u64, v: &Value) {
        match v {
            Value::Number(n) => {
                let n = n.as_f64().unwrap_or(0.0) + 0.0;
                hash(h, format!("{n:.12e}").as_bytes());
            }
            Value::String(s) => {
                hash(h, b"\"");
                hash(h, s.as_bytes());
            }
            Value::Array(a) => {
                hash(h, b"[");
                a.iter().for_each(|v| walk(h, v));
                hash(h, b"]");
            }
            Value::Object(o) => {
                hash(h, b"{");
                let mut keys: Vec<_> = o.iter().collect();
                keys.sort_by_key(|(k, _)| *k);
                for (k, v) in keys {
                    hash(h, k.as_bytes());
                    walk(h, v);
                }
                hash(h, b"}");
            }
            other => hash(h, other.to_string().as_bytes()),
        }
    }
    let mut h = HASH;
    walk(&mut h, v);
    h
}

thread_local! {
    /// A save that waited is being merged: `merge_objects` lets the other copy win.
    static WAITED: Cell<bool> = const { Cell::new(false) };
}

pub(crate) fn merging_a_waited_save() -> bool {
    WAITED.get()
}

/// The game's merge, never under the state lock: it may ask the account something. A panic in it
/// is no answer.
fn merged(merge: Merge, slot: &str, mine: &str, theirs: &str, waited: bool) -> Option<String> {
    WAITED.set(waited);
    let both = std::panic::catch_unwind(|| merge(slot, mine, theirs));
    WAITED.set(false);
    let both = both.ok()??;
    serde_json::from_str::<serde::de::IgnoredAny>(&both).ok()?;
    Some(both)
}

/// Put `old` into `k`: a save that knew nothing of it.
fn join(merge: Merge, k: &mut KeptSave, old: KeptSave) {
    let old = one(merge, old);
    if let Some(both) = merged(merge, &k.slot, &k.data, &old.data, true) {
        k.data = both;
    }
    // (Made from both: Partii says what it doesn't know of.)
    k.base = old.base;
    k.knows.push(old.id);
    k.knows.extend(old.knows);
    k.sent.extend(old.sent);
}

/// `k` with what it had to take in (`unseen`) in it.
fn one(merge: Merge, mut k: KeptSave) -> KeptSave {
    if let Some(old) = k.unseen.take() {
        join(merge, &mut k, *old);
    }
    k.both = None;
    k
}

// ---- in memory

impl State {
    /// Who plays now; "" while a stored token hasn't said.
    pub(crate) fn me(&self) -> &str {
        self.earner.as_deref().unwrap_or("")
    }

    /// The writes that wait for the player who plays now, or are being sent.
    pub(crate) fn kept_now(&self) -> impl Iterator<Item = &KeptSave> {
        let me = self.me();
        self.kept
            .iter()
            .filter(move |k| !k.conflict && k.player == me && (k.sure || self.undecided))
    }

    /// This player's write of the slot that Partii doesn't have yet.
    pub(crate) fn unsent(&mut self, slot: &str) -> Option<&mut KeptSave> {
        let me = self.me().to_string();
        let all = self.undecided;
        self.kept
            .iter_mut()
            .find(|k| !k.conflict && k.slot == slot && k.player == me && (k.sure || all))
    }

    /// This file is to be written, or removed when there's nothing for it.
    fn mark(&mut self, player: &str, slot: &str, kind: Kind) {
        if player.is_empty() || self.forgotten.is_some() {
            return;
        }
        self.dirty.insert((player.into(), slot.into(), kind));
        if let Some(disk) = &self.disk {
            let _ = disk.send(());
        }
    }

    /// The slot as the platform has it now.
    pub(crate) fn saw(&mut self, slot: &str, rev: i64, text: String) {
        if self.forgotten.is_some() {
            return;
        }
        if self.asked.get(slot).is_some_and(|knows| *knows != rev) {
            self.unread(slot);
        }
        self.saves.insert(slot.to_string(), (rev, text));
        let me = self.me().to_string();
        self.mark(&me, slot, Kind::Seen);
    }

    /// There's something in the slot that the game hasn't read (`take_save_changed`).
    fn unread(&mut self, slot: &str) {
        if !self.changed.iter().any(|s| s == slot) {
            self.changed.push(slot.to_string());
        }
    }

    /// What `read_save` gives: the save that waits, else the platform's. And whether the platform is
    /// to be asked for it.
    pub(crate) fn read(&mut self, slot: &str) -> (Option<String>, bool) {
        self.changed.retain(|s| s != slot);
        if let Some(k) = self.unsent(slot) {
            // The game knows of it now: what it writes next takes its place.
            k.fresh = true;
            if let (Some(both), Some(old)) = (&k.both, &k.unseen) {
                (k.data, k.base) = (both.clone(), old.base);
                k.sent.extend(&old.sent);
                (k.both, k.unseen) = (None, None);
            }
            let (text, base) = (k.data.clone(), k.base);
            self.asked.insert(slot.to_string(), base);
            return (Some(text).filter(|t| t != "null"), false);
        }
        let there = self.saves.get(slot).cloned();
        let rev = there.as_ref().map_or(0, |(rev, _)| *rev);
        self.asked.insert(slot.to_string(), rev);
        let Some((rev, text)) = there else {
            let ask = match self.fetching.get(slot) {
                None => true,
                Some(None) => false,
                Some(Some(at)) => at.elapsed() > Duration::from_secs(10),
            };
            if ask {
                self.fetching.insert(slot.to_string(), None);
            }
            return (None, ask);
        };
        self.given.insert(slot.to_string(), rev);
        (Some(text).filter(|t| t != "null"), false)
    }

    /// The game wrote a slot (`text` is JSON).
    pub(crate) fn write(&mut self, merge: bool, slot: &str, text: &str) {
        // Someone else signed in and the game doesn't know yet: it's the last player's.
        let moving = self.moving.clone();
        // Taken from `take_save_conflict` and written again: over what's there.
        let chosen = moving.is_none() && {
            let me = self.me();
            // A game that read the JSON and wrote it anew has the same save.
            let print = |text: &str| serde_json::from_str(text).ok().map(|v| print_of(&v));
            self.kept
                .iter()
                .filter(|k| k.taken && k.player == me && k.slot == slot)
                .any(|k| k.data == text || print(&k.data) == print(text))
        };
        if chosen {
            let rev = self.saves.get(slot).map_or(0, |(rev, _)| *rev);
            self.given.insert(slot.to_string(), rev);
        }
        let me = moving.clone().unwrap_or_else(|| self.me().to_string());
        let last_wins = self.last_wins.contains(slot);
        let mut new = KeptSave {
            slot: slot.to_string(),
            data: text.to_string(),
            base: self.given.get(slot).copied().unwrap_or(0),
            player: me.clone(),
            why: String::new(),
            again: false,
            at: Some(crate::now_ms()),
            conflict: false,
            sent: Vec::new(),
            unread: !self.given.contains_key(slot),
            id: new_id(),
            knows: Vec::new(),
            taken: false,
            unseen: None,
            sure: !self.doubt,
            fresh: true,
            waited: self.offline,
            tries: 0,
            next: None,
            slow: 0,
            both: None,
        };
        let at = |k: &KeptSave| !k.conflict && k.player == me && k.slot == slot;
        if let (Some(i), false) = (self.kept.iter().position(at), self.undecided) {
            if !self.kept[i].sure {
                // It couldn't be put aside (`mend`): the game never saw it.
                let old = self.kept.remove(i);
                self.lost(old);
            }
        }
        if let Some(i) = self.kept.iter().position(at) {
            if !self.kept[i].fresh && !merge && !last_wins {
                // An older one waits that the game never saw: it stays, as the platform's would.
                new.conflict = true;
                self.lost(new);
                let why = unread_words(slot, "the older one that waits on this device");
                crate::say(self, slot, Some(("conflict".into(), why)));
                self.unread(slot);
                return;
            }
            let old = self.kept.remove(i);
            new.sure &= old.sure;
            // It takes over the older one's wait.
            new.waited |= old.waited;
            (new.again, new.tries, new.next) = (old.again, old.tries, old.next);
            new.slow = old.slow;
            new.why = old.why.clone();
            if old.fresh || last_wins {
                // Made from it, so from the same revision.
                new.base = old.base;
                new.unread = old.unread;
                new.sent = old.sent;
                new.knows = old.knows;
                new.knows.push(old.id);
                let extra = new.knows.len().saturating_sub(32);
                new.knows.drain(..extra);
                new.unseen = old.unseen;
            } else {
                new.unseen = Some(Box::new(old));
            }
        }
        if chosen {
            new.base = self.given[slot];
        }
        if moving.is_some() {
            new.base = 0;
            self.changed_hands(&mut new);
            if me.is_empty() {
                return;
            }
        } else if self.offline && new.why.is_empty() {
            (new.again, new.why) = (true, TRYING_AGAIN.into());
        }
        self.kept.push(new);
        self.mark(&me, slot, Kind::Wait);
        if chosen {
            // Anything else the game saves meanwhile is no answer: the player may still be asked.
            self.conflict_done(slot);
        }
    }

    /// The game is done with what `take_save_conflict` gave it.
    pub(crate) fn conflict_done(&mut self, slot: &str) {
        let me = self.me().to_string();
        let at = |k: &KeptSave| k.taken && k.player == me && k.slot == slot;
        if let Some(i) = self.kept.iter().position(at) {
            self.kept.remove(i);
            self.mark(&me, slot, Kind::Conflict);
        }
    }

    /// Written, and someone else plays now: it waits for its own player.
    fn changed_hands(&mut self, k: &mut KeptSave) {
        let why = "another player signed in before this was saved";
        (k.why, k.again, k.waited) = (waiting_words(403, why), false, true);
        crate::say(self, &k.slot, Some(("player_changed".into(), why.into())));
    }

    /// What this player wrote waits, for this reason.
    pub(crate) fn park(&mut self, why: &str, again: bool) {
        let me = self.me().to_string();
        let mut changed = Vec::new();
        for k in &mut self.kept {
            if k.player == me && !k.conflict && (k.why.is_empty() || k.again != again) {
                (k.why, k.again, k.waited) = (why.to_string(), again, true);
                changed.push(k.slot.clone());
            }
        }
        for slot in changed {
            self.mark(&me, &slot, Kind::Wait);
        }
    }

    /// Keep it for `take_save_conflict`, the newest per slot.
    fn lost(&mut self, mut k: KeptSave) {
        (k.conflict, k.taken) = (true, false);
        (k.unseen, k.both, k.sent) = (None, None, Vec::new());
        self.kept
            .retain(|x| !x.conflict || x.player != k.player || x.slot != k.slot);
        self.mark(&k.player.clone(), &k.slot.clone(), Kind::Conflict);
        self.kept.push(k);
    }

    pub(crate) fn take_conflict(&mut self) -> Option<KeptSave> {
        let me = self.me().to_string();
        let at = |k: &&mut KeptSave| k.conflict && !k.taken && k.player == me;
        let k = self.kept.iter_mut().find(at)?;
        k.taken = true;
        Some(k.clone())
    }

    /// Someone else than `before` plays now. `along`: they are the same person (a guest who got an
    /// id or joined an account), so what waits goes along; else it stays for when they are back.
    pub(crate) fn hand_over(&mut self, before: &str, along: bool, merge: bool) {
        let me = self.me().to_string();
        self.given.clear();
        let (theirs, others) = std::mem::take(&mut self.kept)
            .into_iter()
            .partition(|k: &KeptSave| k.player == before);
        self.kept = others;
        for mut k in Vec::<KeptSave>::from_iter(theirs) {
            if !along {
                if k.why.is_empty() {
                    // Written, and not answered before the other one signed in.
                    self.changed_hands(&mut k);
                    self.mark(before, &k.slot, Kind::Wait);
                }
                if !before.is_empty() {
                    self.kept.push(k);
                }
                continue;
            }
            let kind = if k.conflict {
                Kind::Conflict
            } else {
                Kind::Wait
            };
            self.mark(before, &k.slot, kind);
            // The game stopped halfway through this last time: it's here twice.
            let twice = |x: &KeptSave| k.id != 0 && (x.id == k.id || x.knows.contains(&k.id));
            if self
                .kept
                .iter()
                .any(|x| x.player == me && x.slot == k.slot && twice(x))
            {
                continue;
            }
            k.player = me.clone();
            // The revision was the last player's.
            k.base = 0;
            if k.conflict {
                self.lost(k);
                continue;
            }
            if let Some(i) = self
                .kept
                .iter()
                .position(|x| !x.conflict && x.player == me && x.slot == k.slot)
            {
                // The account's own waits here too, and neither has seen the other.
                if self.last_wins.contains(&k.slot) {
                    self.kept.remove(i);
                } else if !merge {
                    self.lost(k);
                    continue;
                } else {
                    let mut old = self.kept.remove(i);
                    old.unseen = None;
                    k.unseen = Some(Box::new(old));
                    k.both = None;
                }
            }
            self.mark(&me, &k.slot, Kind::Wait);
            self.kept.push(k);
        }
    }

    /// Whoever plays: a file of theirs couldn't be read (`Store::load`).
    pub(crate) fn say_damaged(&mut self) {
        let me = hash_of(self.me().as_bytes());
        let mine: Vec<String> = {
            let all = std::mem::take(&mut self.damaged);
            let (mine, others) = all.into_iter().partition(|(player, _)| *player == me);
            self.damaged = others;
            Vec::<(u64, String)>::from_iter(mine)
        }
        .into_iter()
        .map(|(_, slot)| slot)
        .collect();
        for slot in mine {
            let why = "a save that waited on this device was damaged and can't be read";
            crate::say(self, &slot, Some(("damaged".into(), why.into())));
        }
    }

    /// The device couldn't keep a save that waits: the game hears it once.
    pub(crate) fn say_not_kept(&mut self) {
        let me = self.me().to_string();
        let mut say = Vec::new();
        for k in &self.kept {
            let key = (k.player.clone(), k.slot.clone(), Kind::Wait);
            if k.player == me && !k.conflict && !k.why.is_empty() {
                if let Some((why, told)) = self.not_kept.get_mut(&key) {
                    if !std::mem::replace(told, true) {
                        say.push((k.slot.clone(), why.clone()));
                    }
                }
            }
        }
        for (slot, why) in say {
            let why =
                format!("this device can't keep the save, and Partii doesn't have it yet: {why}");
            crate::say(self, &slot, Some(("not_kept".into(), why)));
        }
    }
}

/// Merge in what the game didn't know of. The merge runs outside the lock; a newer write meanwhile
/// starts it over.
fn settle(merge: Option<Merge>, st: &Mutex<State>, player: &str, slot: &str) {
    let Some(merge) = merge else { return };
    loop {
        let (id, mine, old) = {
            let s = lock(st);
            let k = s
                .kept
                .iter()
                .find(|k| !k.conflict && k.player == player && k.slot == slot);
            match k {
                Some(KeptSave {
                    id,
                    data,
                    both: None,
                    unseen: Some(old),
                    ..
                }) => (*id, data.clone(), old.data.clone()),
                _ => return,
            }
        };
        let both = merged(merge, slot, &mine, &old, true).unwrap_or(mine);
        let mut s = lock(st);
        let k = s
            .kept
            .iter_mut()
            .find(|k| !k.conflict && k.player == player && k.slot == slot);
        if let Some(k) = k.filter(|k| k.id == id) {
            k.both = Some(both);
            return;
        }
    }
}

// ---- to the platform

/// For the maker of a game that wrote a slot without having read what's there: in
/// `take_save_error`, and in the log once per run and slot. `there`: which one that is.
fn unread_words(slot: &str, there: &str) -> String {
    let why = format!(
        "the save \"{slot}\" wasn't stored: the game wrote it without having read {there}. Call \
         read_save(\"{slot}\") once ready() is true, and again when take_save_changed() names it. \
         A slot the game only writes, like settings, goes into AccountConfig::last_write_wins"
    );
    crate::log_once(&format!("partii: {why}"));
    why
}

/// How sending a write went.
enum Put {
    /// `changed`: it isn't what the game wrote: something is in it that it hasn't seen.
    Stored {
        rev: i64,
        text: String,
        changed: bool,
    },
    /// Another device's save stays; it's in the mirror now.
    Conflict(String),
    No(Reply),
}

/// Codes Partii refuses a save with for good. Anything else it, or something on the way, may say
/// is no reason to drop a player's progress.
const NEVER: [&str; 3] = ["bad_request", "server_writes", "not_found"];

/// Is it Partii that says no, with a code of its own?
pub(crate) fn code_of(reply: &Reply) -> Option<&str> {
    let ours = reply.body["ok"] == false;
    reply.body["error"]["code"].as_str().filter(|_| ours)
}

/// Write `k`; on a conflict, merge with the newer copy and write again. Without a merge, a write
/// that waited leaves the newer copy as it is.
fn put_save(c: &Client, cfg: &AccountConfig, st: &Mutex<State>, k: &KeptSave) -> Put {
    let game = cfg.game.as_str();
    let last_wins = lock(st).last_wins.contains(&k.slot);
    let wrote = serde_json::from_str(&k.data).map_or(0, |v| print_of(&v));
    let mut base = match &k.unseen {
        Some(old) if k.both.is_some() => old.base,
        _ => k.base,
    };
    let mut text = k.both.clone().unwrap_or_else(|| k.data.clone());
    // Not the game's latest word, or it never saw what's there: the other copy goes first.
    let blind = k.waited || k.base == 0;
    let mut sent = k.sent.clone();
    sent.extend(k.unseen.iter().flat_map(|old| &old.sent));
    for _ in 0..3 {
        let data: Value = match serde_json::from_str(&text) {
            Ok(data) => data,
            Err(e) => return Put::No(Reply::error(400, "bad_request", e.to_string())),
        };
        let reply = ask(
            c,
            st,
            "savesPut",
            &[("game", game), ("slot", k.slot.as_str())],
            Some(json!({ "base_rev": base, "data": data })),
        );
        let v = &reply.body;
        if v["ok"] == true {
            let rev = v["save"]["rev"].as_i64();
            let rev = rev.unwrap_or(base.saturating_add(1));
            let changed = print_of(&data) != wrote;
            return Put::Stored { rev, text, changed };
        }
        if reply.unsure() || code_of(&reply) != Some("conflict") {
            return Put::No(reply);
        }
        let theirs = &v["theirs"];
        let rev = theirs["rev"].as_i64().unwrap_or(0);
        let their_text = theirs["data"].to_string();
        {
            let mut s = lock(st);
            if s.me() == k.player {
                s.saw(&k.slot, rev, their_text.clone());
            }
        }
        base = rev;
        let print = print_of(&theirs["data"]);
        if rev > 0 && print == print_of(&data) {
            let changed = print != wrote;
            return Put::Stored { rev, text, changed };
        }
        if rev == 0 || sent.contains(&print) {
            // Nothing there, or this device's own earlier write, whose answer never came.
            continue;
        }
        if last_wins {
            continue;
        }
        match cfg.merge {
            Some(merge) => {
                if let Some(both) = merged(merge, &k.slot, &text, &their_text, blind) {
                    text = both;
                }
            }
            None if k.unread => {
                return Put::Conflict(unread_words(&k.slot, "what Partii has"));
            }
            None if blind => {
                return Put::Conflict("another device saved meanwhile, and its save stayed".into())
            }
            None => {}
        }
    }
    if last_wins {
        // Again a little later.
        return Put::No(Reply::error(
            409,
            "conflict",
            "the save kept changing".into(),
        ));
    }
    Put::Conflict("the save kept changing on another device".into())
}

/// What was taken in (`Store::put`) while `sent` was on its way without it: it goes next.
fn late(unseen: Option<Box<KeptSave>>, sent: &KeptSave) -> Option<KeptSave> {
    let had = sent.unseen.as_ref().map(|old| old.id);
    let mut k = *unseen.filter(|old| Some(old.id) != had)?;
    (k.again, k.waited, k.next) = (true, true, None);
    k.why = TRYING_AGAIN.into();
    Some(k)
}

struct Sent {
    result: Result<(), (String, String)>,
    /// Nobody is served now: no answer, or too many requests.
    stop: bool,
}

/// After this many tries that ran out of time in a row, it isn't sent by itself any more: too much
/// for this connection.
const TOO_SLOW: u32 = if cfg!(test) { 2 } else { 6 };

/// Send this player's write of the slot. It leaves the queue once Partii has it or can never have
/// it. The game may write the slot again meanwhile: then that one stays, and goes next.
fn send_one(c: &Client, cfg: &AccountConfig, st: &Mutex<State>, slot: &str) -> Sent {
    let me = lock(st).me().to_string();
    settle(cfg.merge, st, &me, slot);
    let Some(k) = lock(st).unsent(slot).cloned() else {
        return Sent {
            result: Ok(()),
            stop: false,
        };
    };
    let files = lock(st).files.clone();
    if files.is_some_and(|files| files.gone(st, &k)) {
        // It's at Partii already, or part of a newer one.
        lock(st).kept.retain(|x| x.id != k.id || x.conflict);
        crate::fetch(c, &cfg.game, st, slot);
        return Sent {
            result: Ok(()),
            stop: false,
        };
    }
    let start = Instant::now();
    let done = put_save(c, cfg, st, &k);
    let slow = start.elapsed() >= crate::call_limit().mul_f64(0.9);
    let mut s = lock(st);
    // Only this thread changes who plays, so it's still the same player's.
    let at = |x: &KeptSave| !x.conflict && x.player == k.player && x.slot == k.slot;
    let i = s.kept.iter().position(at);
    let same = i.is_some_and(|i| s.kept[i].id == k.id);
    s.mark(&k.player, &k.slot, Kind::Wait);
    let answer = match done {
        Put::Stored { rev, text, changed } => {
            s.saw(&k.slot, rev, text);
            if s.forgotten.is_some() {
                // Nothing of it stays.
            } else if changed {
                s.unread(&k.slot);
            } else {
                s.given.insert(k.slot.clone(), rev);
                s.asked.insert(k.slot.clone(), rev);
                // Whatever was there, this is what's there now.
                s.changed.retain(|slot| *slot != k.slot);
            }
            if let Some(i) = i {
                if same {
                    let now = s.kept.remove(i);
                    s.kept.extend(late(now.unseen, &k));
                } else {
                    let given = s.given.get(&k.slot).copied().unwrap_or(0);
                    let newer = &mut s.kept[i];
                    let on_unseen = newer.unseen.as_ref().is_some_and(|old| old.id == k.id);
                    if on_unseen {
                        // What it didn't know of is on the platform now.
                        (newer.unseen, newer.both) = (None, None);
                        newer.base = 0;
                    } else if !changed {
                        // The game made it from the one that's stored.
                        newer.base = given;
                    }
                    (newer.again, newer.tries, newer.next) = (false, 0, None);
                    (newer.waited, newer.slow) = (false, 0);
                    newer.why.clear();
                }
            }
            Sent {
                result: Ok(()),
                stop: false,
            }
        }
        Put::Conflict(message) => {
            if let (Some(i), true) = (i, same) {
                let mut now = s.kept.remove(i);
                s.kept.extend(late(now.unseen.take(), &k));
                s.lost(now);
            }
            s.unread(&k.slot);
            Sent {
                result: Err(("conflict".into(), message)),
                stop: false,
            }
        }
        Put::No(reply) => {
            let (code, message) = refusal(&reply.body);
            let known = code_of(&reply).is_some();
            let sign_in = known && waits(reply.status, &code);
            let never = known && !reply.unsure() && NEVER.contains(&code.as_str());
            let stop = matches!(reply.status, NO_ANSWER | 429);
            let mut result = Err((code, message.clone()));
            if let Some(i) = i {
                if never || k.player.is_empty() {
                    // Nothing to wait for; or a token that doesn't say whose it is, and Partii
                    // won't either: nobody to keep it for.
                    if same {
                        s.kept.remove(i);
                    }
                } else {
                    let x = &mut s.kept[i];
                    x.again = !sign_in;
                    x.waited = true;
                    x.why = if sign_in {
                        waiting_words(reply.status, &message)
                    } else {
                        TRYING_AGAIN.into()
                    };
                    if !sign_in {
                        let what = k.both.as_ref().unwrap_or(&k.data);
                        let print = serde_json::from_str(what).map_or(0, |v| print_of(&v));
                        x.sent.retain(|p| *p != print);
                        x.sent.push(print);
                        // The oldest are the least likely to be the one that landed.
                        let extra = x.sent.len().saturating_sub(32);
                        x.sent.drain(..extra);
                    }
                    x.slow = if slow && reply.status == NO_ANSWER {
                        k.slow + 1
                    } else {
                        0
                    };
                    x.tries = k.tries + 1;
                    x.next = Some(Instant::now() + pause(x.tries, 120, reply.wait));
                    // (413: something on the way never lets this much through.)
                    if x.slow >= TOO_SLOW || reply.status == 413 {
                        let why = "it's too much for this connection";
                        (x.again, x.why) = (false, format!("Not saved yet: {why}"));
                        // One more try each time, not another round of them.
                        x.slow = TOO_SLOW - 1;
                        x.next = Some(Instant::now() + Duration::from_secs(3600));
                        result = Err(("too_slow".into(), why.into()));
                    }
                }
            }
            Sent { result, stop }
        }
    };
    s.say_not_kept();
    answer
}

/// What sets off a round of `send_kept`.
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Round {
    /// A sign-in, or the game asked (`refresh`): what waits for the player goes at once.
    SignedIn,
    /// Another write was stored.
    Stored,
    /// The next try of one that couldn't be sent.
    Timer,
}

/// Send the writes that wait for the player who plays now, each at most once.
pub(crate) fn send_kept(c: &Client, cfg: &AccountConfig, st: &Mutex<State>, round: Round) {
    let goes = |k: &KeptSave| match round {
        Round::SignedIn => !k.again || k.due(),
        Round::Stored => k.due() && !k.why.is_empty(),
        Round::Timer => k.again && k.due(),
    };
    let waiting: Vec<(String, bool, bool)> = {
        let s = lock(st);
        let waiting = s.kept_now().filter(|k| goes(k));
        waiting
            .map(|k| (k.slot.clone(), k.again, k.why.is_empty()))
            .collect()
    };
    for (i, (slot, again, first)) in waiting.iter().enumerate() {
        let Sent { result, stop } = send_one(c, cfg, st, slot);
        let mut s = lock(st);
        // The same as before isn't said again.
        let same = s.unsent(slot).is_some_and(|k| k.again == *again) && !first;
        if !same || result.as_ref().is_err_and(|(code, _)| code == "too_slow") {
            crate::say(&mut s, slot, result.err());
            s.say_not_kept();
        }
        if stop {
            // The others would get the same answer.
            let until = s.unsent(slot).and_then(|k| k.next);
            for (slot, ..) in &waiting[i + 1..] {
                if let Some(k) = s.unsent(slot) {
                    k.next = until;
                    if k.why.is_empty() {
                        (k.again, k.waited, k.why) = (true, true, TRYING_AGAIN.into());
                    }
                }
            }
            return;
        }
    }
}

/// The game wrote this slot: send it, unless the slot waits for its next try.
pub(crate) fn send_new(c: &Client, cfg: &AccountConfig, st: &Mutex<State>, slot: &str) {
    match lock(st).unsent(slot) {
        // Sent with one before it.
        None => return,
        Some(k) if k.again && !k.due() => return,
        Some(_) => {}
    }
    let done = send_one(c, cfg, st, slot).result;
    let stored = done.is_ok();
    {
        let mut s = lock(st);
        crate::say(&mut s, slot, done.err());
        s.say_not_kept();
    }
    if stored {
        // Partii takes this player's saves: the ones that wait may work too.
        send_kept(c, cfg, st, Round::Stored);
    }
}

// ---- on disk

/// Longest wait for another process of the game, on the disk's own thread.
pub(crate) const DISK_WAIT: Duration = Duration::from_secs(2);

/// And on the game's.
pub(crate) const GAME_WAIT: Duration = Duration::from_millis(200);
/// How long the end of a game waits for its last save to be on the disk.
pub(crate) const QUIT_WAIT: Duration = Duration::from_secs(2);

/// How long the saves of someone who doesn't play here any more stay on the device.
const KEEP_OTHERS: Duration = Duration::from_secs(90 * 86_400);

/// And how long after the first look that found one too old there has to be another.
const SECOND_LOOK: Duration = Duration::from_secs(7 * 86_400);

/// No file here is older than the version that first wrote them (2026-12-25), whatever a clock says.
const RELEASED: Duration = Duration::from_secs(1_798_156_800);

/// The ending of a copy `Store::hold` made, and how those of `Store::put_later` begin.
const HELD: &str = "held";
/// Who `guest` named when this version wrote it (`Store::trust`).
const NAMED: &str = "named";
/// The time that file gets (the year 2000). An older version sets each file it doesn't know to today
/// when it starts (`tidy`): without this time, one of them played here since.
const NAMED_AT: Duration = Duration::from_secs(946_684_800);
const LATER: &str = "later";

/// `partii-saves-<game>/`: `<player>-<player and slot>-<slot>.<kind>`, the first two as hashes.
#[derive(Clone)]
pub(crate) struct Store {
    pub(crate) dir: PathBuf,
    /// The achievements that wait, a file from before this folder.
    queue: PathBuf,
}

/// A file's text: a line with the hash of the rest, then the JSON. None: damaged.
fn checked(text: &str) -> Option<&str> {
    let (sum, body) = text.split_once('\n')?;
    (sum == format!("{:016x}", hash_of(body.as_bytes()))).then_some(body)
}

#[cfg(unix)]
pub(crate) fn private(o: &mut std::fs::OpenOptions) -> &mut std::fs::OpenOptions {
    use std::os::unix::fs::OpenOptionsExt;
    o.mode(0o600)
}
#[cfg(not(unix))]
pub(crate) fn private(o: &mut std::fs::OpenOptions) -> &mut std::fs::OpenOptions {
    o
}

/// Take a file's permissions from everybody but its owner. (On Windows a player's own folders are
/// theirs already.)
pub(crate) fn only_mine(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = path.metadata().map_or(0, |m| m.permissions().mode());
        if mode & 0o077 != 0 {
            let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
        }
    }
    #[cfg(not(unix))]
    let _ = path;
}

/// The device may lose power right here: before and after each change of a file.
#[cfg(not(test))]
fn power(_: &Path) {}
#[cfg(test)]
use crate::tests::power;

/// Whole or not at all, also when the power goes: written beside it, on the disk, then moved.
fn replace(path: &Path, text: &str) -> std::io::Result<()> {
    let new = path.with_extension(format!("tmp{:x}", new_id()));
    let write = || {
        let mut o = std::fs::OpenOptions::new();
        let mut f = private(o.write(true).create(true).truncate(true)).open(&new)?;
        f.write_all(text.as_bytes())?;
        f.sync_all()?;
        power(path);
        std::fs::rename(&new, path)?;
        power(path);
        #[cfg(unix)]
        if let Some(dir) = path.parent().and_then(|d| std::fs::File::open(d).ok()) {
            let _ = dir.sync_all();
        }
        Ok(())
    };
    let done: std::io::Result<()> = write();
    if done.is_err() {
        let _ = std::fs::remove_file(&new);
    }
    done
}

/// `replace`, and if that can't be done, the older file goes: it must never pass for the newer one.
pub(crate) fn write_whole(path: &Path, text: &str) -> std::io::Result<()> {
    let done = replace(path, text);
    if done.is_err() {
        remove(path);
    }
    done
}

/// In a file that couldn't be removed: there's nothing in it.
const GONE: &str = "gone\n";

/// The same, where a save couldn't be written over another one: Partii may not have that.
const NOT_KEPT: &str = "gone\nnot kept\n";

/// Remove a file, or at least what's in it, also on a full disk (it needs no new space).
fn remove(path: &Path) {
    power(path);
    if std::fs::remove_file(path).is_err() && path.exists() {
        let _ = empty(path, GONE);
    }
    power(path);
}

fn empty(path: &Path, why: &str) -> std::io::Result<()> {
    let mut f = std::fs::OpenOptions::new().write(true).open(path)?;
    f.write_all(why.as_bytes())?;
    f.sync_all()
}

impl Store {
    pub(crate) fn new(dir: PathBuf, queue: PathBuf) -> Store {
        #[cfg(unix)]
        let made = {
            use std::os::unix::fs::DirBuilderExt;
            let mut b = std::fs::DirBuilder::new();
            b.recursive(true).mode(0o700).create(&dir)
        };
        #[cfg(not(unix))]
        let made = std::fs::create_dir_all(&dir);
        if let Err(e) = made {
            log::warn!("partii: no folder for saves on this device: {e}");
        }
        Store { dir, queue }
    }

    pub(crate) fn path(&self, (player, slot, kind): &Key) -> PathBuf {
        let slot_name: String = slot
            .chars()
            .take(64)
            .filter(|c| c.is_ascii_alphanumeric() || "._-".contains(*c))
            .collect();
        self.dir.join(format!(
            "{:016x}-{:016x}-{slot_name}.{}",
            hash_of(player.as_bytes()),
            hash_of(format!("{player}\0{slot}").as_bytes()),
            kind.ext()
        ))
    }

    /// One process of the game at a time, for as long as the answer lives. After `wait`, or where a
    /// folder can't be locked at all, it goes on without: better than no saves, and every file is
    /// whole anyway.
    pub(crate) fn locked(&self, wait: Duration) -> Option<std::fs::File> {
        self.lock_it(wait).unwrap_or(None)
    }

    /// Err: another process still has it after `wait`. Ok(None): the folder can't be locked at all.
    fn lock_it(&self, wait: Duration) -> std::io::Result<Option<std::fs::File>> {
        let cant = |e: std::io::Error| {
            log_once(&format!(
                "partii: the folder for saves can't be locked: {e}"
            ));
        };
        let mut o = std::fs::OpenOptions::new();
        let f = private(o.write(true).create(true).truncate(false)).open(self.dir.join("lock"));
        let Ok(f) = f.map_err(cant) else {
            return Ok(None);
        };
        let until = Instant::now() + wait;
        loop {
            match fs4::FileExt::try_lock(&f) {
                Ok(()) => return Ok(Some(f)),
                Err(fs4::TryLockError::Error(e)) => {
                    cant(e);
                    return Ok(None);
                }
                Err(fs4::TryLockError::WouldBlock) => {}
            }
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(std::io::ErrorKind::WouldBlock.into());
            }
            std::thread::sleep(left.min(Duration::from_millis(5)));
        }
    }

    fn read(path: &Path) -> std::io::Result<String> {
        let mut bytes = Vec::new();
        std::fs::File::open(path)?.read_to_end(&mut bytes)?;
        // Bytes that aren't text are damage too, not an error.
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    }

    /// The files with this ending: path, the player's hash, the slot.
    fn files(&self, ext: &str) -> Vec<(PathBuf, u64, String)> {
        let mut found = Vec::new();
        for e in std::fs::read_dir(&self.dir).into_iter().flatten().flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            let Some(name) = name.strip_suffix(&format!(".{ext}")) else {
                continue;
            };
            let mut parts = name.splitn(3, '-');
            let player = parts.next().and_then(|h| u64::from_str_radix(h, 16).ok());
            if let (Some(player), Some(_), Some(slot)) = (player, parts.next(), parts.next()) {
                found.push((e.path(), player, slot.to_string()));
            }
        }
        found.sort();
        found
    }

    /// Everything that waits, whoever's. A damaged file is put aside, and named.
    pub(crate) fn load(&self) -> (Vec<KeptSave>, Vec<(u64, String)>) {
        self.bring_later();
        let (mut kept, mut damaged) = (Vec::new(), Vec::new());
        for kind in [Kind::Wait, Kind::Conflict] {
            for (path, player, slot) in self.files(kind.ext()) {
                let text = match Store::read(&path) {
                    Ok(text) => text,
                    Err(e) => {
                        log::warn!("partii: a save on this device can't be read: {e}");
                        damaged.push((player, slot));
                        continue;
                    }
                };
                if text.starts_with(GONE) {
                    if !text.starts_with(NOT_KEPT) {
                        let _ = std::fs::remove_file(&path);
                    }
                    continue;
                }
                let Some(mut k) = checked(&text)
                    .and_then(|body| serde_json::from_str::<KeptSave>(body).ok())
                    .filter(|k| {
                        path == self.path(&(k.player.clone(), k.slot.clone(), kind))
                            && serde_json::from_str::<serde::de::IgnoredAny>(&k.data).is_ok()
                    })
                else {
                    let mut aside = path.clone().into_os_string();
                    aside.push(".bad");
                    let _ = std::fs::rename(&path, aside);
                    damaged.push((player, slot));
                    continue;
                };
                k.conflict = kind == Kind::Conflict;
                k.waited = true;
                if k.why.is_empty() {
                    // The game was closed while this one was being sent.
                    (k.why, k.again) = (TRYING_AGAIN.into(), true);
                }
                if kind == Kind::Wait {
                    // (Partii refused it as theirs: they were signed in. One that took another's place
                    // has the words from that one, so they say nothing about it.)
                    let first = k.knows.is_empty() && k.unseen.is_none();
                    let as_them = first && !k.again && k.why == waiting_words(401, "");
                    k.sure |= as_them || !self.may_be_anothers(&k.player);
                    // The last run may have sent it, or still be sending it.
                    let print = serde_json::from_str(&k.data).map_or(0, |v| print_of(&v));
                    if !k.sent.contains(&print) {
                        k.sent.push(print);
                    }
                }
                kept.push(k);
            }
        }
        (kept, damaged)
    }

    /// The platform's copies this device saw last, for a start without a connection.
    pub(crate) fn seen(&self, player: &str) -> HashMap<String, (i64, String)> {
        let me = hash_of(player.as_bytes());
        let mut all = HashMap::new();
        for (path, whose, _) in self.files(Kind::Seen.ext()) {
            if whose != me {
                continue;
            }
            let text = Store::read(&path).unwrap_or_default();
            match checked(&text).and_then(|body| serde_json::from_str::<Seen>(body).ok()) {
                Some(s) => {
                    all.insert(s.slot, (s.rev, s.data));
                }
                // Only a copy: the platform has it.
                None => remove(&path),
            }
        }
        all
    }

    /// This device's guest as the platform last named them, so what's theirs is found offline too.
    pub(crate) fn guest(&self) -> Option<String> {
        let text = Store::read(&self.dir.join("guest")).ok()?;
        checked(&text).map(str::to_string)
    }

    pub(crate) fn set_guest(&self, id: &str) {
        let text = format!("{:016x}\n{id}", hash_of(id.as_bytes()));
        let _ = write_whole(&self.dir.join("guest"), &text);
    }

    /// The account this device alone signs in as, if it isn't a guest.
    pub(crate) fn account(&self) -> Option<String> {
        self.names("account").pop()
    }

    pub(crate) fn set_account(&self, id: Option<&str>) {
        if self.account().as_deref() != id {
            self.set_names("account", id.as_slice());
        }
    }

    /// Who this player is by now: a guest who joined an account here, or whose place another took.
    pub(crate) fn became(&self, id: String) -> String {
        let all = self.names("became");
        let next = |id: &str| {
            all.iter()
                .filter_map(|line| line.split_once(' '))
                .find_map(|(from, to)| (from == id).then(|| to.to_string()))
        };
        let mut id = id;
        // (No longer than the list is: never round and round.)
        for _ in 0..all.len() {
            match next(&id) {
                Some(to) => id = to,
                None => break,
            }
        }
        id
    }

    pub(crate) fn set_became(&self, before: &str, now: &str) {
        let line = format!("{before} {now}");
        let _one = self.locked(GAME_WAIT);
        let mut all = self.names("became");
        if !all.contains(&line) {
            all.retain(|l| l.split(' ').next() != Some(before));
            all.push(line);
            self.set_names("became", &all);
        }
    }

    /// This version named the device's player (`guest`): it's right.
    pub(crate) fn trust(&self, id: &str) {
        if !self.trusted(id) {
            self.set_names(NAMED, &[id]);
            let f = std::fs::OpenOptions::new()
                .append(true)
                .open(self.dir.join(NAMED));
            let _ = f.and_then(|f| f.set_modified(SystemTime::UNIX_EPOCH + NAMED_AT));
        }
    }

    fn trusted(&self, id: &str) -> bool {
        let at = self.dir.join(NAMED).metadata().and_then(|m| m.modified());
        let ours = at.is_ok_and(|at| at < SystemTime::UNIX_EPOCH + RELEASED);
        ours && self.names(NAMED) == [id]
    }

    /// Until 0.4.3 the files could go on naming the last account after somebody else signed in, and an
    /// offline start played as the wrong one. May they be wrong about this player?
    pub(crate) fn doubt(&self, player: &str) -> bool {
        !self.guest().is_some_and(|id| self.trusted(&id)) && self.may_be_anothers(player)
    }

    /// Did an account play here that isn't this player? (A list that can't be read may have had one.)
    pub(crate) fn may_be_anothers(&self, player: &str) -> bool {
        if player.is_empty() || player == crate::DEVICE {
            return false;
        }
        let other = |id: &str| !id.is_empty() && self.became(id.to_string()) != player;
        match Store::read(&self.dir.join("apart")) {
            Ok(text) => checked(&text).is_none_or(|all| all.lines().any(other)),
            Err(e) => e.kind() != std::io::ErrorKind::NotFound,
        }
    }

    fn kept_in(path: &Path) -> Option<KeptSave> {
        let text = Store::read(path).ok()?;
        serde_json::from_str(checked(&text)?).ok()
    }

    /// In doubt, what's surely this player's is copied: what's played now may be somebody else's, and
    /// takes its place.
    pub(crate) fn hold(&self, player: &str, kept: &[KeptSave]) {
        let theirs = kept.iter().filter(|k| k.player == player);
        for k in theirs.filter(|k| !k.conflict && k.sure) {
            let path = self.path(&(k.player.clone(), k.slot.clone(), Kind::Wait));
            let copy = path.with_extension(HELD);
            if !copy.exists() {
                if let Ok(body) = serde_json::to_string(k) {
                    let _ = replace(&copy, &with_sum(&body));
                }
            }
        }
    }

    /// Beside the one that's put aside already: it's its turn once that one is answered.
    fn put_later(&self, k: &KeptSave) -> std::io::Result<()> {
        let path = self.path(&(k.player.clone(), k.slot.clone(), Kind::Conflict));
        let names = (1..).map(|n| path.with_extension(format!("{LATER}{n:04}")));
        for path in names {
            match Store::kept_in(&path) {
                Some(there) if there.id == k.id => return Ok(()),
                None if !path.exists() => {
                    return replace(&path, &with_sum(&serde_json::to_string(k)?))
                }
                _ => {}
            }
        }
        Ok(())
    }

    fn bring_later(&self) {
        let all = std::fs::read_dir(&self.dir).into_iter().flatten().flatten();
        let late = |p: &PathBuf| {
            let end = p.extension().unwrap_or_default().to_string_lossy();
            end.starts_with(LATER)
        };
        let mut all = Vec::from_iter(all.map(|e| e.path()).filter(late));
        all.sort();
        for path in all {
            let to = path.with_extension(Kind::Conflict.ext());
            if !to.exists() {
                let _ = std::fs::rename(&path, to);
            }
        }
    }

    /// Partii said who plays. `theirs`: them, and who they were. A save of theirs that waits is sent. Of
    /// anybody else's nobody can tell who made it, unless it's `sure`: it's never sent but put aside
    /// for `take_save_conflict`, and what was surely the player's is back in its place (`hold`).
    /// Whatever can't be done now stays as it is, unsent, for the next start.
    pub(crate) fn mend(&self, st: &Mutex<State>, theirs: &[&str]) {
        {
            let mut s = lock(st);
            if theirs.contains(&s.me()) {
                (s.doubt, s.undecided) = (false, false);
            }
            let unsure = |k: &KeptSave| !k.conflict && !k.sure;
            let (unsure, rest) = std::mem::take(&mut s.kept).into_iter().partition(unsure);
            s.kept = rest;
            for mut k in Vec::<KeptSave>::from_iter(unsure) {
                let (player, slot) = (k.player.clone(), k.slot.clone());
                if theirs.contains(&player.as_str()) {
                    k.sure = true;
                    s.kept.push(k);
                    s.mark(&player, &slot, Kind::Wait);
                    continue;
                }
                let mut all = vec![k];
                while let Some(old) = all.last_mut().and_then(|k| k.unseen.take()) {
                    all.push(*old);
                }
                let there = |k: &KeptSave| k.conflict && k.player == player && k.slot == slot;
                for k in all {
                    if !s.kept.iter().any(there) {
                        s.lost(k);
                    } else if self.put_later(&k).is_err() {
                        s.kept.push(k);
                    }
                }
                s.mark(&player, &slot, Kind::Wait);
            }
        }
        let held = self.files(HELD);
        if held.is_empty() || !crate::on_disk(st, DISK_WAIT * 3) {
            return;
        }
        let mut back = Vec::new();
        for (path, ..) in held {
            let Some(mut k) = Store::kept_in(&path) else {
                let _ = std::fs::remove_file(&path);
                continue;
            };
            let mut s = lock(st);
            let there = |x: &&KeptSave| !x.conflict && x.player == k.player && x.slot == k.slot;
            let there = s.kept.iter().find(there).map(|x| x.id);
            if !theirs.contains(&k.player.as_str()) && there != Some(k.id) {
                if there.is_some() {
                    if self.put_later(&k).is_err() {
                        continue;
                    }
                } else {
                    (k.waited, k.sure) = (true, true);
                    let (player, slot) = (k.player.clone(), k.slot.clone());
                    s.kept.push(k);
                    s.mark(&player, &slot, Kind::Wait);
                }
            }
            back.push(path);
        }
        if crate::on_disk(st, DISK_WAIT * 3) {
            for path in back {
                let _ = std::fs::remove_file(path);
            }
        }
    }

    /// Players whose progress is only their own: every account that played here, and guests who were
    /// signed out. What waits for them is never handed on to whoever this device plays as next.
    /// (A list that can't be read may have had them on it.)
    pub(crate) fn is_apart(&self, id: &str) -> bool {
        match Store::read(&self.dir.join("apart")) {
            Ok(text) => checked(&text).is_none_or(|all| all.lines().any(|a| a == id)),
            Err(e) => e.kind() != std::io::ErrorKind::NotFound,
        }
    }

    /// Is there a list of who is apart? Older versions made none.
    pub(crate) fn lists_apart(&self) -> bool {
        let text = Store::read(&self.dir.join("apart")).unwrap_or_default();
        checked(&text).is_some()
    }

    /// These are apart from here on, and these aren't. Without a list, or with a damaged one,
    /// everyone who left something here is.
    pub(crate) fn set_apart(&self, apart: &[&str], fine: &[&str]) {
        let _one = self.locked(GAME_WAIT);
        self.change_apart(apart, fine);
    }

    fn change_apart(&self, apart: &[&str], fine: &[&str]) {
        let path = self.dir.join("apart");
        let text = Store::read(&path).unwrap_or_default();
        let there: Option<Vec<String>> =
            checked(&text).map(|all| all.lines().map(str::to_string).collect());
        let mut all = there.clone().unwrap_or_else(|| self.everyone(&text));
        all.extend(apart.iter().map(|id| id.to_string()));
        let mut seen = std::collections::HashSet::new();
        all.retain(|id| !fine.contains(&id.as_str()) && seen.insert(id.clone()));
        if there.as_ref() != Some(&all) {
            // (On a full disk the older list stays: better than none.)
            let _ = replace(&path, &with_sum(&all.join("\n")));
        }
    }

    /// Everyone the files here name, and what's left of a damaged list.
    fn everyone(&self, damaged: &str) -> Vec<String> {
        let mut all: Vec<String> = self.guest().into_iter().chain(self.account()).collect();
        for kind in [Kind::Wait, Kind::Conflict] {
            for (path, ..) in self.files(kind.ext()) {
                let text = Store::read(&path).unwrap_or_default();
                let k = checked(&text).and_then(|t| serde_json::from_str::<KeptSave>(t).ok());
                all.extend(k.map(|k| k.player));
            }
        }
        all.extend(self.queue().into_iter().filter_map(|a| a.player));
        let left = damaged.lines().filter(|l| l.starts_with("p_"));
        all.extend(left.map(str::to_string));
        all
    }

    fn names(&self, file: &str) -> Vec<String> {
        let text = Store::read(&self.dir.join(file)).unwrap_or_default();
        let names = checked(&text).unwrap_or_default().lines();
        names.map(str::to_string).collect()
    }

    fn set_names<T: AsRef<str>>(&self, file: &str, names: &[T]) {
        let path = self.dir.join(file);
        if names.is_empty() {
            return remove(&path);
        }
        let names: Vec<&str> = names.iter().map(AsRef::as_ref).collect();
        // (On a full disk the older list stays: better than none.)
        let _ = replace(&path, &with_sum(&names.join("\n")));
    }

    /// The achievements that wait, everyone's.
    pub(crate) fn queue(&self) -> Vec<QueuedAchievement> {
        crate::read_queue(&self.queue)
    }

    /// Bring the achievements' file up to date. What another process of this game put there stays.
    /// `last`: the game ends, there's no later. Otherwise, while another process has the folder, it
    /// waits for the next try: both write everyone's, and one would take the other's out.
    fn put_queue(&self, st: &Mutex<State>, last: bool) -> std::io::Result<()> {
        let _one = match self.lock_it(DISK_WAIT) {
            Err(e) if !last => return Err(e),
            one => one.unwrap_or(None),
        };
        let there = crate::read_queue(&self.queue);
        let q = {
            let mut s = lock(st);
            s.unlocks_dirty = false;
            if s.forgotten.is_some() {
                return Ok(());
            }
            let known = |a: &QueuedAchievement| s.unlocks_known.contains(&a.key());
            let mut q: Vec<_> = there.into_iter().filter(|a| !known(a)).collect();
            q.extend(s.unlocks.iter().cloned());
            q
        };
        self.write_queue(&q)
    }

    fn write_queue(&self, q: &[QueuedAchievement]) -> std::io::Result<()> {
        if !q.is_empty() {
            return replace(&self.queue, &serde_json::to_string(q)?);
        }
        power(&self.queue);
        match std::fs::remove_file(&self.queue) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        }
    }

    /// Files of someone who hasn't played here for 90 days, and what was left over. Clocks can be
    /// wrong: a time that can't be is no time, and what may be a player's only copy goes when two
    /// looks, a week or more apart, say the same (`<file>.due` is the first one).
    pub(crate) fn tidy(&self, me: &str, now: SystemTime) {
        let _one = self.locked(DISK_WAIT);
        let me = format!("{:016x}-", hash_of(me.as_bytes()));
        let touch = |path: &Path| {
            let f = std::fs::OpenOptions::new().append(true).open(path);
            let _ = f.and_then(|f| f.set_modified(now));
        };
        // None: not a time a file of this version can have.
        let age = |path: &Path| {
            let at = path.metadata().and_then(|m| m.modified()).ok()?;
            let since = at.duration_since(SystemTime::UNIX_EPOCH).ok()?;
            now.duration_since(at).ok().filter(|_| since >= RELEASED)
        };
        for e in std::fs::read_dir(&self.dir).into_iter().flatten().flatten() {
            let (path, name) = (e.path(), e.file_name().to_string_lossy().into_owned());
            let end = name.rsplit('.').next().unwrap_or("");
            if ["lock", "guest", "account", "apart", "became", NAMED].contains(&name.as_str()) {
                continue;
            }
            if end == "due" {
                if !path.with_extension("").exists() {
                    let _ = std::fs::remove_file(path);
                }
                continue;
            }
            let mut due = path.clone().into_os_string();
            due.push(".due");
            let due = PathBuf::from(due);
            let left_over = end == "bad" || end.starts_with("tmp");
            // Played today: the 90 days start when they don't any more.
            let today = name.starts_with(&me) && !left_over;
            let Some(age_now) = age(&path).filter(|_| !today) else {
                touch(&path);
                let _ = std::fs::remove_file(&due);
                continue;
            };
            let old = age_now > KEEP_OTHERS;
            let only_copy = !end.starts_with("tmp") && end != Kind::Seen.ext();
            if old && only_copy {
                match age(&due) {
                    Some(first) if first >= SECOND_LOOK => {}
                    Some(_) => continue,
                    None => {
                        // The first look, or one whose time can't be.
                        if std::fs::write(&due, "").is_ok() {
                            touch(&due);
                        }
                        continue;
                    }
                }
            }
            if old {
                let _ = std::fs::remove_file(&path);
            }
            let _ = std::fs::remove_file(&due);
        }
    }

    /// Nothing of this player stays.
    pub(crate) fn forget(&self, player: &str, others: &[QueuedAchievement]) {
        let _one = self.locked(GAME_WAIT);
        let _ = self.write_queue(others);
        if self.guest().as_deref() == Some(player) {
            remove(&self.dir.join("guest"));
            remove(&self.dir.join(NAMED));
        }
        if self.account().as_deref() == Some(player) {
            remove(&self.dir.join("account"));
        }
        let theirs = format!("{:016x}-", hash_of(player.as_bytes()));
        for e in std::fs::read_dir(&self.dir).into_iter().flatten().flatten() {
            if e.file_name().to_string_lossy().starts_with(&theirs) {
                remove(&e.path());
            }
        }
        let mut became = self.names("became");
        if became.iter().any(|l| l.split(' ').any(|id| id == player)) {
            became.retain(|l| l.split(' ').all(|id| id != player));
            self.set_names("became", &became);
        }
        if self.dir.join("apart").exists() {
            self.change_apart(&[], &[player]);
        }
    }

    /// Bring one file up to date. `ours`: what this process last put there or found there.
    fn put(
        &self,
        merge: Option<Merge>,
        st: &Mutex<State>,
        key: &Key,
        ours: &mut HashMap<Key, u64>,
    ) -> std::io::Result<()> {
        let (player, slot, kind) = key;
        let path = self.path(key);
        if *kind == Kind::Seen {
            let seen = {
                let s = lock(st);
                let mine = s.me() == player;
                let copy = s.saves.get(slot).filter(|_| mine).cloned();
                copy.map(|(rev, data)| Seen {
                    slot: slot.clone(),
                    rev,
                    data,
                })
            };
            let Some(seen) = seen else { return Ok(()) };
            let body = serde_json::to_string(&seen)?;
            let _one = self.locked(DISK_WAIT);
            if lock(st).forgotten.is_some() || self.gave_files(st) {
                return Ok(());
            }
            let done = write_whole(&path, &with_sum(&body));
            self.not_forgotten(st, player, &path);
            return done;
        }
        let conflict = *kind == Kind::Conflict;
        let find = |s: &State| {
            let k = s
                .kept
                .iter()
                .find(|k| k.conflict == conflict && k.player == *player && k.slot == *slot);
            k.cloned()
        };
        let _one = self.locked(DISK_WAIT);
        if lock(st).forgotten.is_some() {
            return Ok(());
        }
        if self.gave_files(st) {
            // Partii has it (or never will): nobody shall send it again. One that waits stays, and so
            // does one that lost and isn't put aside: the next account finds out by itself.
            let mine = ours.get(key).copied();
            let done = !lock(st).kept.iter().any(|k| Some(k.id) == mine);
            if done && mine.is_some() && Store::kept_in(&path).map(|k| k.id) == mine {
                remove(&path);
                ours.remove(key);
            }
            return Ok(());
        }
        if let (true, Some(now)) = (conflict, find(&lock(st))) {
            // One that may be somebody else's waits for its answer too.
            let there = Store::kept_in(&path);
            if let Some(there) = there.filter(|k| !k.sure && k.id != now.id) {
                self.put_later(&there)?;
            }
        }
        // Another process of this game may have put its own there since.
        let there = Store::read(&path).ok();
        let there = there
            .as_deref()
            .and_then(checked)
            .and_then(|body| serde_json::from_str::<KeptSave>(body).ok())
            .filter(|k| ours.get(key) != Some(&k.id));
        let mut now = find(&lock(st));
        if let (Some(k), Some(other)) = (&now, &there) {
            if other.knows.contains(&k.id) {
                // The game started again and went on from this one: that's the save now.
                let id = k.id;
                lock(st).kept.retain(|k| k.id != id);
                now = None;
            }
        }
        let Some(now) = now else {
            let mut s = lock(st);
            if !s.dirty.is_empty() {
                // What takes its place may be among what changed just now: that goes first.
                s.dirty.insert(key.clone());
                return Ok(());
            }
            drop(s);
            if there.is_none() {
                remove(&path);
                ours.remove(key);
            }
            return Ok(());
        };
        if !conflict && ours.get(key) == Some(&now.id) && self.taken(&path, &now) {
            // Not back into the file: `send_one` finds out.
            return Ok(());
        }
        let last_wins = lock(st).last_wins.contains(slot);
        let other = there.filter(|k| k.id != now.id && !now.knows.contains(&k.id));
        if let Some(mut other) = other.filter(|_| !last_wins) {
            other.waited = true;
            let id = other.id;
            match merge.filter(|_| !conflict) {
                Some(merge) => {
                    let other = one(merge, other);
                    let mut there = now.unseen;
                    loop {
                        // One such at a time: with one there already, both of them in one. The merge
                        // runs outside the lock.
                        let mut both = other.clone();
                        let old = there
                            .map(|old| *old)
                            .filter(|old| !both.knows.contains(&old.id));
                        let had = old.as_ref().map(|old| old.id);
                        if let Some(old) = old {
                            join(merge, &mut both, old);
                        }
                        let mut s = lock(st);
                        let k = s
                            .kept
                            .iter_mut()
                            .find(|k| !k.conflict && k.player == *player && k.slot == *slot);
                        // Partii has it by now: the other one stays where it is.
                        let Some(k) = k else { return Ok(()) };
                        let new = k.unseen.as_ref().map(|old| old.id);
                        if new.is_none()
                            || new == had
                            || new.is_some_and(|id| both.knows.contains(&id))
                        {
                            (k.unseen, k.both) = (Some(Box::new(both)), None);
                            break;
                        }
                        there = k.unseen.clone();
                    }
                }
                None if !conflict => lock(st).lost(other),
                // (Of two that lost, the newest is kept.)
                None => {}
            }
            ours.insert(key.clone(), id);
            let now = find(&lock(st));
            let done = self.write(&path, key, now, ours);
            self.not_forgotten(st, player, &path);
            return done;
        }
        let done = self.write(&path, key, Some(now), ours);
        self.not_forgotten(st, player, &path);
        done
    }

    /// The game let go of this account, and the next one has the files (`runs.rs`). Asked with the
    /// folder locked: the next one reads them with the lock too.
    fn gave_files(&self, st: &Mutex<State>) -> bool {
        crate::runs::of(st).gave_files()
    }

    /// This process put the save there, or found it there, and it isn't there any more. Then another
    /// account of this game, in this process or another, got it to Partii, or has taken it in: nobody
    /// writes over a save that he doesn't know.
    fn gone(&self, st: &Mutex<State>, k: &KeptSave) -> bool {
        let key = (k.player.clone(), k.slot.clone(), Kind::Wait);
        let there = lock(st).ours.get(&key) == Some(&k.id);
        there && self.taken(&self.path(&key), k)
    }

    fn taken(&self, path: &Path, k: &KeptSave) -> bool {
        // (With another save in it, they had to get that one there too.)
        if k.unseen.is_some() {
            return false;
        }
        match Store::read(path) {
            Ok(text) if text.starts_with(NOT_KEPT) => false,
            Ok(text) if text.starts_with(GONE) => true,
            Ok(text) => {
                let there = checked(&text).and_then(|b| serde_json::from_str::<KeptSave>(b).ok());
                there.is_some_and(|there| there.id != k.id)
            }
            // (Not when the whole folder is gone.)
            Err(e) => e.kind() == std::io::ErrorKind::NotFound && self.dir.join("lock").exists(),
        }
    }

    /// `forget_player` doesn't wait for long: a file written meanwhile goes again.
    fn not_forgotten(&self, st: &Mutex<State>, player: &str, path: &Path) {
        if lock(st).forgotten.as_deref() == Some(player) {
            remove(path);
        }
    }

    fn write(
        &self,
        path: &Path,
        key: &Key,
        k: Option<KeptSave>,
        ours: &mut HashMap<Key, u64>,
    ) -> std::io::Result<()> {
        let Some(k) = k else { return Ok(()) };
        // (Only a file that's written says which save is there.)
        ours.remove(key);
        let done = replace(path, &with_sum(&serde_json::to_string(&k)?));
        if done.is_err() && path.exists() {
            let _ = empty(path, NOT_KEPT);
        }
        done?;
        ours.insert(key.clone(), k.id);
        Ok(())
    }
}

pub(crate) fn with_sum(body: &str) -> String {
    format!("{:016x}\n{body}", hash_of(body.as_bytes()))
}

/// Which files are this process's own: what it found there when it started. Taken before anything
/// changes, or `put` takes one of these for another process's.
pub(crate) fn found(kept: &[KeptSave]) -> HashMap<Key, u64> {
    kept.iter()
        .map(|k| {
            let kind = if k.conflict {
                Kind::Conflict
            } else {
                Kind::Wait
            };
            ((k.player.clone(), k.slot.clone(), kind), k.id)
        })
        .collect()
}

/// The thread that keeps the files as the state is. Ends, with everything written, once nobody can
/// change the state any more (`State::disk` is gone).
pub(crate) fn disk(
    store: Store,
    merge: Option<Merge>,
    st: &Mutex<State>,
    wake: Receiver<()>,
    mut ours: HashMap<Key, u64>,
) {
    let mut failed: Vec<Key> = Vec::new();
    let mut unlocks = false;
    let mut tries = 0;
    loop {
        let mut over = false;
        let got = if failed.is_empty() && !unlocks {
            wake.recv().map_err(|_| RecvTimeoutError::Disconnected)
        } else {
            wake.recv_timeout(pause(tries, 60, None))
        };
        if got == Err(RecvTimeoutError::Disconnected) {
            over = true;
        }
        while wake.try_recv().is_ok() {}
        let mut todo = {
            let mut s = lock(st);
            s.writing = true;
            std::mem::take(&mut s.dirty)
        };
        todo.extend(std::mem::take(&mut failed));
        // What's written goes first, what's removed last: the one that lost stays until the save
        // that takes its place is there, and so does what goes to another player.
        let mut todo = Vec::from_iter(todo);
        {
            let s = lock(st);
            let there = |(player, slot, kind): &Key| {
                let conflict = *kind == Kind::Conflict;
                let is =
                    |k: &KeptSave| k.conflict == conflict && k.player == *player && k.slot == *slot;
                *kind == Kind::Seen || s.kept.iter().any(is)
            };
            // And what only this device has goes before the copies of what Partii has.
            let turn = |key: &Key| match key.2 {
                _ if !there(key) => 2,
                Kind::Seen => 1,
                _ => 0,
            };
            todo.sort_by_cached_key(|key| (turn(key), key.2 == Kind::Conflict));
        }
        for key in todo {
            let waits = failed.iter().any(|f| {
                f.1 == key.1
                    && f.2 != Kind::Seen
                    && (f.0 != key.0 || key.2 == Kind::Conflict && f.2 == Kind::Wait)
            });
            if waits && key.2 != Kind::Seen {
                failed.push(key);
                continue;
            }
            let done = store.put(merge, st, &key, &mut ours);
            let mut s = lock(st);
            match done {
                Ok(()) => {
                    s.not_kept.remove(&key);
                }
                Err(e) => {
                    log_once(&format!("partii: a save can't be kept on this device: {e}"));
                    let told = s.not_kept.get(&key).is_some_and(|(_, told)| *told);
                    s.not_kept.insert(key.clone(), (e.to_string(), told));
                    s.say_not_kept();
                    ours.remove(&key);
                    failed.push(key);
                }
            }
        }
        if lock(st).unlocks_dirty {
            unlocks = true;
        }
        if unlocks {
            match store.put_queue(st, over) {
                Ok(()) => unlocks = false,
                Err(e) => {
                    lock(st).unlocks_dirty = true;
                    log_once(&format!(
                        "partii: the achievements that wait can't be kept on this device: {e}"
                    ))
                }
            }
        }
        {
            let mut s = lock(st);
            s.writing = false;
            s.ours.clone_from(&ours);
            if s.dirty.is_empty() {
                s.quit_waited = Duration::ZERO;
                if failed.is_empty() {
                    let run = s.run.clone();
                    drop(s);
                    run.written();
                }
            }
        }
        tries = if failed.is_empty() && !unlocks {
            0
        } else {
            tries + 1
        };
        if over {
            return;
        }
    }
}
