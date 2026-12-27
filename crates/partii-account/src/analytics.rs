//! Analytics: events and error reports, sent in batches on their own thread.
//!
//! `track` queues an event; the queue goes out every 30 s, at once for an
//! error, and at `end_session`. While offline the queue waits (and is kept
//! on disk at `end_session`, up to `MAX_QUEUED` events), so nothing is lost
//! to a flight or a dead Wi-Fi. A session is one launch: `session_start` is
//! queued when the account starts, `session_end {secs}` by `end_session`.
//! `install_panic_hook` writes a panic to the data folder; the next flush
//! (this launch, if it survived, or the next) reports it, with its raw frames
//! (crash_addrs.rs) for symbolizing a stripped build offline.
//!
//! What's queued carries who played then, and goes out with that player's token only. When somebody else
//! plays by then, it goes out with nobody's.
//!
//! With analytics off (`AccountConfig::analytics`, `set_analytics`), nothing
//! is queued or sent, and what was queued is dropped.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, TryLockError, Weak};
use std::time::{Duration, Instant};

use partii_client::Client;
use serde_json::{json, Value};

use crate::{lock, now_ms, State};

/// Events kept while they can't be sent; the oldest go first.
pub const MAX_QUEUED: usize = 5_000;
const MAX_ERRORS_QUEUED: usize = 50;
const BATCH: usize = 100;
const ERRORS_BATCH: usize = 20;
const EVERY: Duration = Duration::from_secs(30);
const PANIC_FILE: &str = "partii-panic.json";
const PANICS_KEPT: usize = 5;

pub(crate) struct Analytics {
    q: Arc<(Mutex<Queue>, Condvar)>,
    started: Instant,
    /// Where the queue waits between launches.
    file: PathBuf,
}

#[derive(Default)]
struct Queue {
    enabled: bool,
    events: Vec<Value>,
    errors: Vec<Value>,
    owned: Option<bool>,
    /// This queue's name, and how many entries it has named (`KEY`).
    run: String,
    named: u64,
    /// The game let go of the account: once more, and the thread ends.
    let_go: bool,
    /// `end_session` has sent, or kept, all there is.
    ended: bool,
    /// Sends asked for (errors, end_session) and sends done: the thread sends
    /// now while `flush_req > flush_done`; end_session waits for its own.
    flush_req: u64,
    flush_done: u64,
}

pub(crate) struct Setup {
    pub client: Client,
    pub game: String,
    pub data_dir: PathBuf,
    pub device: String,
    pub platform: String,
    pub version: String,
    pub build: String,
    pub enabled: bool,
}

/// Whose an entry is, in the queue and its file; taken out before it's sent.
const WHOSE: &str = "player";

/// Which entry it is, `<queue>.<number>`; taken out before it's sent.
const KEY: &str = "queued";

impl Queue {
    fn name(&mut self, e: &mut Value) {
        self.named += 1;
        e[KEY] = json!(format!("{}.{}", self.run, self.named));
    }

    fn add_event(&mut self, mut e: Value) {
        self.name(&mut e);
        self.events.push(e);
        self.ended = false;
        let over = self.events.len().saturating_sub(MAX_QUEUED);
        self.events.drain(..over);
    }

    fn add_error(&mut self, mut e: Value) {
        self.name(&mut e);
        self.errors.push(e);
        self.ended = false;
    }

    /// Put what waits into the file, next to what an account before or after this one of the same
    /// process has there.
    fn keep(&self, file: &Path) {
        let forgotten = FILES.lock().unwrap_or_else(|p| p.into_inner());
        self.keep_locked(file, &forgotten);
    }

    fn keep_locked(&self, file: &Path, forgotten: &[Forgotten]) {
        let there = std::fs::read_to_string(file)
            .ok()
            .and_then(|t| serde_json::from_str::<Value>(&t).ok())
            .unwrap_or_default();
        let mine = format!("{}.", self.run);
        // Switched off, it's off for all that's there; but one that was let go has no say any more.
        let all_go = !self.enabled && !self.let_go;
        let stays = |e: &Value| {
            let of = |f: &&Forgotten| f.file == file && e[WHOSE] == f.player.as_str();
            let mut before = forgotten.iter().filter(of).map(|f| f.at);
            !before.any(|at| e["at"].as_u64().is_none_or(|e| e <= at))
        };
        let list = |name: &str, own: &[Value], most: usize| {
            let there = there[name].as_array().cloned().unwrap_or_default();
            let others = there.into_iter().filter(|e| {
                let theirs = e[KEY].as_str().is_some_and(|k| k.starts_with(&mine));
                !theirs && !all_go
            });
            let all = others.chain(own.iter().cloned());
            let mut list: Vec<Value> = all.filter(&stays).collect();
            let over = list.len().saturating_sub(most);
            list.drain(..over);
            list
        };
        let events = list("events", &self.events, MAX_QUEUED);
        let errors = list("errors", &self.errors, MAX_ERRORS_QUEUED);
        let _ = if events.is_empty() && errors.is_empty() {
            std::fs::remove_file(file)
        } else {
            let all = json!({ "events": events, "errors": errors });
            std::fs::write(file, all.to_string())
        };
    }
}

/// `forget_player`: nothing of theirs from before comes into the file any more, also from an account
/// of this process that was let go and still has some.
struct Forgotten {
    file: PathBuf,
    player: String,
    at: u64,
}

/// One at a time reads or changes the queues' files.
static FILES: Mutex<Vec<Forgotten>> = Mutex::new(Vec::new());

/// Who plays, for the panic hook.
static PLAYS: Mutex<Weak<Mutex<State>>> = Mutex::new(Weak::new());

pub(crate) fn plays(st: &Arc<Mutex<State>>) {
    *PLAYS.lock().unwrap_or_else(|p| p.into_inner()) = Arc::downgrade(st);
}

/// None: nobody, or it can't be told now (the thread that panicked may hold the state itself).
fn plays_now() -> Option<String> {
    let st = PLAYS.try_lock().ok()?.upgrade()?;
    let who = match st.try_lock() {
        Ok(s) => s.whose_event(),
        Err(TryLockError::Poisoned(s)) => s.into_inner().whose_event(),
        Err(TryLockError::WouldBlock) => None,
    };
    who
}

fn queue_file(dir: &Path, game: &str) -> PathBuf {
    dir.join(format!("partii-analytics-{}.json", crate::slot_for(game)))
}

/// The id of this launch (also in the panic hook's reports).
static SESSION: Mutex<Option<(String, String)>> = Mutex::new(None);

fn new_session() -> String {
    let mut b = [0u8; 12];
    let _ = getrandom::fill(&mut b);
    b.iter()
        .map(|x| {
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_"[(*x & 63) as usize]
                as char
        })
        .collect()
}

/// The platform name partii uses for this build's OS.
pub fn this_platform() -> &'static str {
    match std::env::consts::OS {
        "macos" => "macos",
        "windows" => "windows",
        "ios" => "ios",
        "android" => "android",
        "linux" => "linux",
        _ => "",
    }
}

impl Analytics {
    /// `now`: who that player is today (`Store::became`).
    pub(crate) fn start(
        s: Setup,
        st: Arc<Mutex<State>>,
        now: impl Fn(String) -> String + Send + 'static,
    ) -> (Analytics, String) {
        plays(&st);
        let whose = lock(&st).whose_event();
        let session = new_session();
        *SESSION.lock().unwrap_or_else(|p| p.into_inner()) =
            Some((session.clone(), s.version.clone()));
        let mut q = Queue {
            enabled: s.enabled,
            run: session.clone(),
            ..Default::default()
        };
        // What an earlier launch couldn't send.
        let file = queue_file(&s.data_dir, &s.game);
        let one = FILES.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(v) = std::fs::read_to_string(&file)
            .ok()
            .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        {
            if s.enabled {
                q.events = v["events"].as_array().cloned().unwrap_or_default();
                q.errors = v["errors"].as_array().cloned().unwrap_or_default();
                let run = q.run.clone();
                for e in q.events.iter_mut().chain(&mut q.errors) {
                    if let Some(id) = e[WHOSE].as_str() {
                        e[WHOSE] = json!(now(id.to_string()));
                    }
                    q.named += 1;
                    e[KEY] = json!(format!("{run}.{}", q.named));
                }
            }
            let _ = std::fs::remove_file(&file);
        }
        drop(one);
        if s.enabled {
            q.add_event(json!({ "name": "session_start", WHOSE: whose, "at": now_ms(), "session": session, "props": { "platform": s.platform, "version": s.version, "build": s.build } }));
        }
        let q = Arc::new((Mutex::new(q), Condvar::new()));
        let shared = q.clone();
        let sess = session.clone();
        let file = queue_file(&s.data_dir, &s.game);
        std::thread::Builder::new()
            .name("partii-analytics".into())
            .spawn(move || run(s, shared, st, sess, now))
            .expect("partii-analytics thread");
        (
            Analytics {
                q,
                started: Instant::now(),
                file,
            },
            session,
        )
    }

    fn with<R>(&self, f: impl FnOnce(&mut Queue) -> R) -> R {
        let mut g = self.q.0.lock().unwrap_or_else(|p| p.into_inner());
        f(&mut g)
    }

    pub(crate) fn track(&self, whose: Option<String>, session: &str, name: &str, props: Value) {
        self.with(|q| {
            if !q.enabled {
                return;
            }
            q.add_event(json!({ "name": name, WHOSE: whose, "at": now_ms(), "session": session, "props": if props.is_object() { props } else { json!({}) } }));
        });
    }

    pub(crate) fn report_error(
        &self,
        whose: Option<String>,
        session: &str,
        kind: &str,
        message: &str,
        backtrace: Option<&str>,
        context: Value,
    ) {
        self.with(|q| {
            if !q.enabled {
                return;
            }
            let mut e = error_json(kind, message, backtrace, context, session, now_ms());
            e[WHOSE] = json!(whose);
            q.add_error(e);
            if q.errors.len() > MAX_ERRORS_QUEUED {
                q.errors.remove(0);
            }
            q.flush_req += 1;
        });
        self.q.1.notify_all();
    }

    pub(crate) fn set_enabled(&self, on: bool) {
        self.with(|q| {
            q.enabled = on;
            if !on {
                q.events.clear();
                q.errors.clear();
            }
        });
    }

    /// Nothing of this player stays, here and in the files.
    pub(crate) fn forget(&self, players: &[String]) {
        let others = |e: &Value| {
            let whose = e[WHOSE].as_str();
            !whose.is_some_and(|w| players.iter().any(|p| p == w))
        };
        self.with(|q| {
            q.events.retain(others);
            q.errors.retain(others);
            let mut forgotten = FILES.lock().unwrap_or_else(|p| p.into_inner());
            forgotten.extend(players.iter().map(|player| Forgotten {
                file: self.file.clone(),
                player: player.clone(),
                at: now_ms(),
            }));
            q.keep_locked(&self.file, &forgotten);
        });
        let panics = self.file.with_file_name(PANIC_FILE);
        let read = std::fs::read_to_string(&panics).ok();
        if let Some(mut list) = read.and_then(|t| serde_json::from_str::<Vec<Value>>(&t).ok()) {
            list.retain(others);
            let _ = std::fs::write(&panics, Value::Array(list).to_string());
        }
    }

    /// The thread sends what's queued once more, and ends. What it can't send waits in the file.
    pub(crate) fn let_go(&self) {
        self.with(|q| q.let_go = true);
        self.q.1.notify_all();
    }

    pub(crate) fn set_owned(&self, owned: bool) {
        self.with(|q| q.owned = Some(owned));
    }

    /// Queue session_end, send everything, and wait up to `wait` for it.
    /// True when all of it was sent; what wasn't is kept on disk for the
    /// next launch.
    pub(crate) fn end_session(&self, whose: Option<String>, session: &str, wait: Duration) -> bool {
        let secs = (self.started.elapsed().as_secs_f64() * 10.0).round() / 10.0;
        self.track(whose, session, "session_end", json!({ "secs": secs }));
        let (m, cv) = &*self.q;
        let mut g = m.lock().unwrap_or_else(|p| p.into_inner());
        g.flush_req += 1;
        let mine = g.flush_req;
        cv.notify_all();
        let until = Instant::now() + wait;
        while g.flush_done < mine {
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            g = cv
                .wait_timeout(g, left)
                .unwrap_or_else(|p| p.into_inner())
                .0;
        }
        let all_sent = g.events.is_empty() && g.errors.is_empty();
        if !all_sent && g.enabled {
            g.keep(&self.file);
        }
        g.ended = true;
        all_sent
    }
}

fn error_json(
    kind: &str,
    message: &str,
    backtrace: Option<&str>,
    context: Value,
    session: &str,
    at: u64,
) -> Value {
    let mut e = json!({ "kind": kind, "message": message, "session": session, "at": at, "context": if context.is_object() { context } else { json!({}) } });
    if let Some(b) = backtrace {
        e["backtrace"] = json!(b);
    }
    e
}

/// The raw crash fields of a panic entry (crash_addrs.rs), copied onto its
/// report. partii checks each and drops what it can't use.
const NATIVE_FIELDS: [&str; 5] = ["frames", "modules", "build_id", "main", "arch"];

fn with_native(e: &mut Value, entry: &Value) {
    for k in NATIVE_FIELDS {
        if let Some(v) = entry.get(k).filter(|v| !v.is_null()) {
            e[k] = v.clone();
        }
    }
}

/// What happened to one send.
enum Sent {
    Ok,
    /// Offline or the platform is busy: keep it and try later.
    Later,
    /// Refused as malformed: drop it (sending it again won't help).
    Drop,
}

/// One batch out; logs "analytics: sent N events, HTTP <status>" (counts and
/// the status only: never the device, session or key).
fn post(c: &Client, op: &str, game: &str, body: Value) -> Sent {
    let n = ["events", "errors"]
        .iter()
        .find_map(|k| body[*k].as_array().map(|a| (a.len(), *k)));
    let Some(def) = partii_client::op(op) else {
        return Sent::Later;
    };
    let args = [("game".to_string(), game.to_string())]
        .into_iter()
        .collect();
    let reply = c.call(def, &args, Some(&body), None, false);
    let (n, what) = n.unwrap_or((0, "events"));
    let v = match reply {
        Ok(partii_client::Reply::Json { status, body }) => {
            log::info!("analytics: sent {n} {what}, HTTP {status}");
            body
        }
        Ok(partii_client::Reply::Bytes { status, .. }) => {
            log::info!("analytics: sent {n} {what}, HTTP {status}");
            Value::Null
        }
        Err(e) => {
            log::info!("analytics: sent {n} {what}, no answer ({})", e.code);
            return Sent::Later;
        }
    };
    if v["ok"] == true {
        return Sent::Ok;
    }
    match v["error"]["code"].as_str() {
        Some("bad_request") | Some("not_found") | Some("unauthorized") => Sent::Drop,
        _ => Sent::Later,
    }
}

fn run(
    s: Setup,
    q: Arc<(Mutex<Queue>, Condvar)>,
    st: Arc<Mutex<State>>,
    session: String,
    now: impl Fn(String) -> String,
) {
    let (m, cv) = &*q;
    let mut wait = EVERY;
    let file = queue_file(&s.data_dir, &s.game);
    loop {
        // Sleep until the next tick or a flush.
        let (asked, last) = {
            let mut g = m.lock().unwrap_or_else(|p| p.into_inner());
            let until = Instant::now() + wait;
            while g.flush_req == g.flush_done && !g.let_go {
                let left = until.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    break;
                }
                g = cv
                    .wait_timeout(g, left)
                    .unwrap_or_else(|p| p.into_inner())
                    .0;
            }
            if g.let_go && g.ended {
                g.keep(&file);
                return;
            }
            (g.flush_req, g.let_go)
        };
        // A panic written by the hook (an earlier launch, or a thread of this one).
        let panic_path = s.data_dir.join(PANIC_FILE);
        if let Some(list) = std::fs::read_to_string(&panic_path)
            .ok()
            .and_then(|t| serde_json::from_str::<Vec<Value>>(&t).ok())
        {
            let _ = std::fs::remove_file(&panic_path);
            let mut g = m.lock().unwrap_or_else(|p| p.into_inner());
            if g.enabled {
                for p in list {
                    let mut ctx = json!({ "thread": p["thread"], "location": p["location"], "version_at_crash": p["version"], "previous_launch": p["session"] != json!(session) });
                    // The track at crash time; absent (never null: the edge
                    // drops a context with a null) for a production build.
                    if let Some(t) = p["track"].as_str() {
                        ctx["track"] = json!(t);
                    }
                    let mut e = error_json(
                        "panic",
                        p["message"].as_str().unwrap_or("panic"),
                        p["backtrace"].as_str(),
                        ctx,
                        p["session"].as_str().unwrap_or(""),
                        p["at"].as_u64().unwrap_or_else(now_ms),
                    );
                    with_native(&mut e, &p);
                    e[WHOSE] = p[WHOSE]
                        .as_str()
                        .map_or(Value::Null, |id| json!(now(id.into())));
                    g.add_error(e);
                }
            }
        }
        let mut c = s.client.clone();
        let mut ok = true;
        // Errors first, then events, a batch at a time.
        loop {
            let (batch, sent, owned, is_errors) = {
                // One batch is one player's: `theirs` of who plays now, the rest nobody's.
                let (token, plays) = {
                    let s = lock(&st);
                    (s.player_token.clone(), s.token_whose())
                };
                let theirs = |e: &Value| {
                    let id = e[WHOSE].as_str();
                    id.is_some_and(|id| plays.iter().any(|p| p == id))
                };
                let mut take = |list: &[Value], most: usize| {
                    let first = theirs(&list[0]);
                    c.player_token = token.clone().filter(|_| first);
                    let same = list.iter().take(most).take_while(|e| theirs(e) == first);
                    let mut batch: Vec<Value> = same.cloned().collect();
                    let sent: Vec<Value> = batch.iter().map(|e| e[KEY].clone()).collect();
                    for e in batch.iter_mut().filter_map(Value::as_object_mut) {
                        e.remove(WHOSE);
                        e.remove(KEY);
                    }
                    (batch, sent)
                };
                let g = m.lock().unwrap_or_else(|p| p.into_inner());
                if !g.enabled {
                    break;
                }
                if !g.errors.is_empty() {
                    let (batch, sent) = take(&g.errors, ERRORS_BATCH);
                    (batch, sent, g.owned, true)
                } else if !g.events.is_empty() {
                    let (batch, sent) = take(&g.events, BATCH);
                    (batch, sent, g.owned, false)
                } else {
                    break;
                }
            };
            let mut body = json!({ "device": s.device, "platform": s.platform, "version": s.version, "build": s.build });
            if let Some(o) = owned {
                body["owned"] = json!(o);
            }
            body[if is_errors { "errors" } else { "events" }] = Value::Array(batch);
            match post(
                &c,
                if is_errors {
                    "errorsIngest"
                } else {
                    "analyticsIngest"
                },
                &s.game,
                body,
            ) {
                Sent::Ok | Sent::Drop => {
                    let mut g = m.lock().unwrap_or_else(|p| p.into_inner());
                    let list = if is_errors {
                        &mut g.errors
                    } else {
                        &mut g.events
                    };
                    // (Exactly these: the queue may be another one by now.)
                    list.retain(|e| !sent.contains(&e[KEY]));
                }
                Sent::Later => {
                    ok = false;
                    break;
                }
            }
        }
        let mut g = m.lock().unwrap_or_else(|p| p.into_inner());
        g.flush_done = g.flush_done.max(asked);
        // Offline: keep what's queued on disk (a crash or kill loses nothing sent before).
        g.keep(&file);
        wait = if ok {
            EVERY
        } else {
            (wait * 2).min(Duration::from_secs(300))
        };
        // (Only a round that began after it was let go is the last.)
        let over = last && (g.flush_req == g.flush_done || !ok);
        drop(g);
        cv.notify_all();
        if over {
            return;
        }
    }
}

/// Write panics to `data_dir` so the account reports them (at once if the
/// game survives, else at the next launch). Call it first thing in main;
/// the existing hook (the usual stderr message) still runs. Each panic also
/// carries its raw frames (module + offset, ≤96) and modules' build ids
/// (≤24), so a stripped build's crash can be symbolized offline.
///
/// A track build (partii's docs/TRACKS.md) starts with `PARTII_TRACK=<name>`;
/// it's read once here and stamped into each panic as `track`, so the report
/// names the build that crashed even if the next launch is another one.
/// Unset, empty or not a track name (1-32 of `a-z`, `0-9`, `-`): no `track`.
pub fn install_panic_hook(data_dir: impl Into<PathBuf>) {
    install_hook(
        data_dir.into(),
        track_of(std::env::var("PARTII_TRACK").ok()),
    );
}

/// The track a build was launched from, when it's a valid track name (the
/// edge's rule; anything else would make it drop the report's context).
pub(crate) fn track_of(v: Option<String>) -> Option<String> {
    v.filter(|t| {
        (1..=32).contains(&t.len())
            && t.bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    })
}

pub(crate) fn install_hook(dir: PathBuf, track: Option<String>) {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let whose = plays_now();
        let message = if let Some(s) = info.payload().downcast_ref::<&str>() {
            s.to_string()
        } else if let Some(s) = info.payload().downcast_ref::<String>() {
            s.clone()
        } else {
            "panic".to_string()
        };
        let location = info
            .location()
            .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()))
            .unwrap_or_default();
        // The raw frames first, while the stack is the panic's.
        let native = crate::crash_addrs::capture().to_json();
        let backtrace = std::backtrace::Backtrace::force_capture().to_string();
        let (session, version) = SESSION
            .lock()
            .ok()
            .and_then(|g| g.clone())
            .unwrap_or_default();
        let path = dir.join(PANIC_FILE);
        let mut list: Vec<Value> = std::fs::read_to_string(&path)
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_default();
        let mut entry = json!({ "message": message, "location": location, "backtrace": backtrace, "thread": std::thread::current().name().unwrap_or(""), "session": session, "version": version, "at": now_ms() });
        if let Some(id) = whose {
            entry[WHOSE] = json!(id);
        }
        if let Some(t) = &track {
            entry["track"] = json!(t);
        }
        with_native(&mut entry, &native);
        list.push(entry);
        let over = list.len().saturating_sub(PANICS_KEPT);
        list.drain(..over);
        let _ = std::fs::create_dir_all(&dir);
        let _ = std::fs::write(&path, Value::Array(list).to_string());
        previous(info);
    }));
}
