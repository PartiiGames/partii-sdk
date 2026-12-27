//! A sign-in that ends in the middle of a game.
//!
//! Every call made as the player goes through `ask` or `json`. The first answer that says the
//! session is over retires its token: nothing is sent with it any more, by any thread. If it may
//! only have run out, this device asks once whether it's still that player's (`playersGuest`), and
//! only the same player goes on. Else the game is told, once, and it's quiet until someone signs in.
//! What the player saves and earns until then waits for them (`saves.rs`).

use std::sync::Mutex;
use std::time::{Duration, Instant};

use partii_client::Client;
use serde_json::{json, Value};

use crate::saves::Store;
use crate::{call, lock, why_ended, Reply, State};

pub(crate) const SIGNED_OUT: &str = "You've been signed out. Sign in again to keep your progress.";

/// A renewed token that's refused again sooner than this isn't renewed again.
const RENEW_AGAIN: Duration = Duration::from_secs(3600);

/// A token that's over.
pub(crate) struct Retired {
    /// The answer that said so, for whoever still asks with it.
    answer: Value,
    /// The same player's new one.
    renewed: Option<String>,
    /// Whether this device is still theirs wasn't answered.
    unasked: bool,
}

/// Does this answer say that the player's session is over? A 401 without a word on why may be the
/// game's key.
pub(crate) fn is_over(answer: &Value) -> bool {
    let error = &answer["error"];
    let known = |word: &str| {
        matches!(
            word,
            "session_expired" | "player_gone" | "signed_out" | "switched_player" | "tv_signed_out"
        )
    };
    answer["ok"] == false
        && (matches!(
            error["code"].as_str(),
            Some("signed_out" | "switched_player")
        ) || (error["code"] == "unauthorized" && error["reason"].as_str().is_some_and(known)))
}

/// `c` with the token to use now. Err: its session is over, and this was the answer.
pub(crate) fn live(c: &Client, st: &Mutex<State>) -> Result<Client, Value> {
    let mut c = c.clone();
    let s = lock(st);
    while let Some(old) = c.player_token.as_ref().and_then(|t| s.retired.get(t)) {
        match &old.renewed {
            Some(new) => c.player_token = Some(new.clone()),
            None => return Err(old.answer.clone()),
        }
    }
    Ok(c)
}

/// Make a call as the player. `body`: the JSON of its answer; `over`: the answer when nothing is
/// sent, because the session is over.
fn with_session<R>(
    c: &Client,
    st: &Mutex<State>,
    send: impl Fn(&Client) -> R,
    body: impl Fn(&R) -> Option<&Value>,
    over: impl Fn(Value) -> R,
) -> R {
    // Again only with a renewed token, and that happens once.
    for _ in 0..2 {
        let now = match live(c, st) {
            Ok(now) => now,
            Err(answer) => return over(answer),
        };
        let got = send(&now);
        let ended = body(&got).filter(|b| is_over(b)).cloned();
        match (ended, &now.player_token) {
            (Some(answer), Some(token)) if retire(&now, st, token, answer.clone()) => {}
            _ => return got,
        }
    }
    match live(c, st) {
        Ok(now) => send(&now),
        Err(answer) => over(answer),
    }
}

/// `call`, as the player.
pub(crate) fn ask(
    c: &Client,
    st: &Mutex<State>,
    id: &str,
    args: &[(&str, &str)],
    body: Option<Value>,
) -> Reply {
    with_session(
        c,
        st,
        |c| call(c, id, args, body.clone()),
        |r| Some(&r.body),
        |answer| Reply {
            status: 401,
            body: answer,
            wait: None,
        },
    )
}

/// `Client::json`, as the player.
pub(crate) fn json(
    c: &Client,
    st: &Mutex<State>,
    id: &str,
    args: &[(&str, &str)],
    body: Option<Value>,
) -> Result<Value, partii_client::CallError> {
    with_session(
        c,
        st,
        |c| c.json(id, args, body.clone()),
        |r| r.as_ref().ok(),
        Ok,
    )
}

/// `answer` says that the session of `c` is over.
pub(crate) fn note(c: &Client, st: &Mutex<State>, answer: Value) {
    if let Some(token) = &c.player_token {
        retire(c, st, token, answer);
    }
}

/// This token is over. True: the same player has a new one.
fn retire(c: &Client, st: &Mutex<State>, token: &str, answer: Value) -> bool {
    // One thread at a time: the others get what it found out.
    let turn = lock(st).retiring.clone();
    let _turn = turn.lock().unwrap_or_else(|p| p.into_inner());
    let (guest, me) = {
        let s = lock(st);
        if let Some(old) = s.retired.get(token) {
            return old.renewed.is_some();
        }
        let theirs = s.player_token.as_deref() == Some(token);
        // Any other reason is somebody's decision, and not to be got around.
        let ran_out = answer["error"]["reason"] == "session_expired";
        let lately = s.renewed_at.is_some_and(|t| t.elapsed() < RENEW_AGAIN);
        let renew = theirs && ran_out && !lately;
        (
            s.device_guest.clone().filter(|_| renew),
            s.player_id.clone(),
        )
    };
    let mut unasked = false;
    let mut renewed = None;
    let mut spare = None;
    if let Some(body) = guest {
        let nobody = Client {
            player_token: None,
            ..c.clone()
        };
        let reply = call(&nobody, "playersGuest", &[], Some(body));
        unasked = reply.unsure();
        let new = crate::token_of(&reply.body);
        if me.is_some() && reply.body["player"]["id"].as_str() == me.as_deref() {
            renewed = new;
        } else if reply.body["created"] == true {
            spare = new;
        }
    }
    let mut s = lock(st);
    let why = why_ended(token, &answer);
    let old = Retired {
        answer,
        renewed: renewed.clone(),
        unasked,
    };
    s.retired.insert(token.to_string(), old);
    // Someone else may have signed in meanwhile: it isn't about them.
    if s.player_token.as_deref() == Some(token) {
        s.player_token = renewed.clone();
        if renewed.is_some() {
            s.renewed_at = Some(Instant::now());
        } else {
            s.signed_out = true;
            s.player_change = Some(why);
            s.spare_guest = spare;
        }
    }
    renewed.is_some()
}

/// The game asks again: if nobody answered whether this device is still theirs, that too.
pub(crate) fn ask_again(c: &Client, st: &Mutex<State>) {
    let mut s = lock(st);
    let Some(token) = &c.player_token else { return };
    if s.signed_out && s.retired.get(token).is_some_and(|old| old.unasked) {
        s.retired.remove(token);
        s.player_token = Some(token.clone());
        s.signed_out = false;
    }
}

/// Who signs in: the player of the game until then, and what's known of them.
#[derive(Default)]
pub(crate) struct Before {
    player: Option<String>,
    /// Their session wasn't over when the sign-in began.
    live: bool,
    /// Partii has said already that they are who signs in now (the buy sheet).
    sure: bool,
    /// They are gone, and this device, which was theirs, is this account's.
    joined: Option<String>,
    /// This device was theirs.
    device: bool,
    /// A guest made for this device goes along, whom nobody played as.
    fresh: bool,
}

impl Before {
    /// The game's player, whose session is live.
    pub(crate) fn live(player: Option<String>, store: &Store) -> Before {
        Before {
            device: player.is_some() && store.guest() == player,
            player,
            live: true,
            ..Before::default()
        }
    }

    pub(crate) fn sure(player: Option<String>, store: &Store) -> Before {
        Before {
            sure: true,
            ..Before::live(player, store)
        }
    }

    /// Has the player who plays until now become the one `v` signs in? Partii names them; an older
    /// one only says that somebody merged.
    pub(crate) fn along(&self, v: &Value, st: &Mutex<State>) -> bool {
        // Someone else may play by now: then it isn't they who merged.
        if self.player.is_none() || self.player != lock(st).player_id {
            return false;
        }
        let named = match v.get("merged_from") {
            Some(from) => from.as_str() == self.player.as_deref(),
            None => self.live && v["merged"] == true,
        };
        let joined = self.joined.as_deref();
        self.sure || named || joined.is_some_and(|account| v["player"]["id"] == account)
    }

    /// Is this device alone the player's from here on? `was`: it was the last one's.
    pub(crate) fn devices(&self, v: &Value, along: bool, was: bool) -> bool {
        if self.fresh {
            return v["merged"] == true;
        }
        if self.live {
            let same = v["player"]["id"].as_str() == self.player.as_deref();
            return was && (along || same) || along && self.device;
        }
        along && self.device
    }

    /// Nobody else plays by now.
    pub(crate) fn still_plays(&self, s: &State) -> bool {
        self.player == s.player_id
    }

    pub(crate) fn is_live(&self) -> bool {
        self.live
    }
}

/// The client to sign in with. A live session goes along, so a guest joins the account. So does a
/// guest's that is over: Partii says whether they joined this account elsewhere meanwhile. After a
/// sign-out it's a guest made for this device whom nobody played as, if there is one, so the device
/// goes along to the account. `page`: signing in on a web page, whose answer doesn't name a guest who
/// is gone; then this device says which account they joined.
pub(crate) fn to_sign_in(
    c: &Client,
    st: &Mutex<State>,
    store: &Store,
    page: bool,
) -> (Client, Before) {
    let player = lock(st).player_id.clone();
    let answer = match live(c, st) {
        Ok(now) => return (now, Before::live(player, store)),
        Err(answer) => answer,
    };
    let (guest, asks, spare) = {
        let s = lock(st);
        let guest = s.is_guest() == Some(true);
        (guest, s.device_guest.clone(), s.spare_guest.clone())
    };
    let gone = guest && is_gone(&answer);
    if let (Some(id), false) = (&player, gone) {
        // Signed out: whoever signs in is them again or somebody else, unless Partii says so.
        store.set_apart(&[id], &[]);
    }
    let device = player.is_some() && store.guest() == player;
    let mut before = Before {
        device,
        player,
        ..Before::default()
    };
    if gone && !page {
        return (c.clone(), before);
    }
    let mut c = c.clone();
    let mut fresh = spare;
    if fresh.is_none() {
        let nobody = Client {
            player_token: None,
            ..c.clone()
        };
        let v = call(&nobody, "playersGuest", &[], asks).body;
        if v["created"] == true {
            fresh = crate::token_of(&v);
        } else if gone && device && crate::has_account(&v) {
            let apart = before.player.as_deref().is_none_or(|id| store.is_apart(id));
            let account = v["player"]["id"].as_str().filter(|_| !apart);
            before.joined = account.map(str::to_string);
        }
    }
    lock(st).spare_guest = fresh.clone();
    before.fresh = fresh.is_some();
    if fresh.is_some() || !guest {
        c.player_token = fresh;
    }
    (c, before)
}

/// The player is gone: deleted, swept, or part of an account now.
pub(crate) fn is_gone(answer: &Value) -> bool {
    answer["error"]["reason"] == "player_gone"
}

/// What playersGuest is asked with.
pub(crate) fn device_guest(device: &str, name: &str) -> Value {
    json!({ "device_id": device, "display_name": name })
}
