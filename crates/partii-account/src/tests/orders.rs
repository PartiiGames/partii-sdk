//! Random orders of what can happen to a save: written, answered, answered late or not at all, the
//! account let go, the next one started, a second process of the game, a slow disk, another device.
//! Whatever the order:
//!
//! 1. no save of one player lands at another's;
//! 2. a save that Partii has, and said so, is never sent again;
//! 3. newer progress is never replaced by older;
//! 4. and none is lost.
//!
//! Fixed seeds; `PARTII_ORDERS=1000..1400 cargo test -p partii-account random_orders` runs others.

use super::*;

struct Dice(u64);

impl Dice {
    fn roll(&mut self, sides: u64) -> u64 {
        // splitmix64
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        (z ^ (z >> 31)) % sides
    }
    fn one_in(&mut self, n: u64) -> bool {
        self.roll(n) == 0
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Slot {
    /// The game's merge takes the higher level.
    Merged,
    Plain,
    LastWins,
}

/// After Partii's yes has arrived, how long until the device can know everywhere.
const KNOWN: Duration = Duration::from_millis(1500);

#[derive(Default)]
struct Net {
    down: bool,
    /// Saves whose yes arrived, and when.
    yes: HashMap<u64, Instant>,
    /// Saves that Partii stored, but its answer was lost: they may come again.
    unsure: Vec<u64>,
    /// When each was written.
    written: HashMap<u64, Instant>,
    log: Vec<String>,
    wrong: Vec<String>,
}

struct Run {
    since: Instant,
    slot: Slot,
    w: Shared,
    net: Arc<Mutex<Net>>,
    edge: String,
    /// The folder, and the same one as the second process names it.
    dirs: [PathBuf; 2],
    n: u64,
    /// What each player saved: level, number.
    saved: HashMap<String, Vec<(u64, u64)>>,
}

/// The game's merge: the higher level, and what's `in` both.
fn both(slot: &str, mine: &str, theirs: &str) -> Option<String> {
    let mut higher: Value = serde_json::from_str(&higher(slot, mine, theirs)?).ok()?;
    let all = [mine, theirs].map(|s| within(&serde_json::from_str(s).unwrap()));
    higher["in"] = json!(all.concat());
    Some(higher.to_string())
}

/// The saves that are in this one.
fn within(v: &Value) -> Vec<u64> {
    let all = v["in"].as_array().into_iter().flatten();
    all.filter_map(Value::as_u64).collect()
}

fn field(v: &Value, name: &str) -> u64 {
    v[name].as_u64().unwrap_or(0)
}

/// Partii on a bad connection, looking at each save that comes in.
fn bad_partii(seed: u64, slot: Slot, w: &Shared, net: &Arc<Mutex<Net>>, since: Instant) -> String {
    let dice = Mutex::new(Dice(seed ^ 0xa11));
    let mut ways = Dice(seed ^ 0x3a7);
    let (answers, w, net) = (answers_of(w), w.clone(), net.clone());
    fake_with(
        move |call, token, body| {
            let lost = dice.lock().unwrap().one_in(12);
            let mut net = net.lock().unwrap();
            if net.down {
                return no(503, "down");
            }
            let before = w.lock().unwrap().cloud.lock().unwrap().clone();
            let (status, reply) = answers(call, token, body);
            if !call.starts_with("PUT") {
                return (status, reply);
            }
            let data = &body["data"];
            let after = w.lock().unwrap().cloud.lock().unwrap().clone();
            let changed = after.iter().find(|(k, v)| before.get(*k) != Some(*v));
            let at = since.elapsed().as_millis();
            net.log
                .push(format!("{at} PUT {token} {data} -> {status} lost {lost}"));
            let who = token_player(token).unwrap_or_else(|| {
                let name = token.trim_start_matches("pt_").split('.').next().unwrap();
                format!("p_{name}")
            });
            let there = before.get(&format!("{who}/progress"));
            let ns = within(data);
            let there = there.map(|t| within(&t.1)).unwrap_or_default();
            let same = ns.iter().all(|n| there.contains(n));
            // (With one in it that Partii doesn't have, it's a new one.)
            let known = |n: &u64| {
                let yes = net.yes.get(n).filter(|_| !net.unsure.contains(n));
                yes.is_some_and(|yes| yes.elapsed() > KNOWN)
            };
            if !same && ns.iter().all(known) {
                net.wrong.push(format!("{at}: {data} sent again"));
            }
            if let Some((key, (_, now))) = changed {
                let owner = key.split('/').next().unwrap();
                let by = now["by"].as_str().unwrap();
                let joined = {
                    let w = w.lock().unwrap();
                    let who = w.joined.get(by.trim_start_matches("p_"));
                    who.is_some_and(|who| owner == format!("p_{who}"))
                };
                if owner != by && !joined {
                    net.wrong.push(format!("{at}: {now} is at {owner}"));
                }
                let was = before.get(key).map_or(Value::Null, |s| s.1.clone());
                let older = match slot {
                    Slot::Merged => field(now, "level") < field(&was, "level"),
                    // The one that's written later stays. Two at the same time: any of them.
                    Slot::Plain => {
                        let when = |v: &Value| net.written.get(&field(v, "n"));
                        let (now, was) = (when(now), when(&was));
                        now.zip(was).is_some_and(|(now, was)| *now + SAME < *was)
                    }
                    // Of two that Partii didn't have, any may be the last.
                    Slot::LastWins => false,
                };
                if older {
                    net.wrong.push(format!("{at}: {now} replaced {was}"));
                }
            }
            if lost {
                net.unsure.extend(ns);
                return no(503, "down");
            }
            if status == 200 {
                let when = Instant::now() + LONGEST;
                net.yes.extend(ns.into_iter().map(|n| (n, when)));
            }
            (status, reply)
        },
        Some(Box::new(move || {
            let mut ms = |most: u64| match ways.roll(4) {
                0 => Duration::from_millis(ways.roll(most)),
                _ => Duration::from_millis(ways.roll(30)),
            };
            (ms(300), ms(LONGEST.as_millis() as u64))
        })),
    )
    .0
}

/// Always among them.
const ALWAYS: [u64; 9] = [102, 188, 236, 308, 360, 2199, 2236, 2259, 2277];

/// Saves written within this time were on their way at the same time.
const SAME: Duration = Duration::from_millis(2500);

/// The longest way back of an answer.
const LONGEST: Duration = Duration::from_millis(900);

impl Run {
    fn say(&self, what: String) {
        let at = self.since.elapsed().as_millis();
        self.net.lock().unwrap().log.push(format!("{at} {what}"));
    }

    fn start(&self, process: usize, token: Option<&str>) -> Account {
        self.say(format!("start {process} {token:?}"));
        let last = self.slot == Slot::LastWins;
        Account::start(AccountConfig {
            edge: self.edge.clone(),
            key: Some("pk_x".into()),
            player_token: token.map(stored),
            game: "g".into(),
            data_dir: self.dirs[process].clone(),
            slots: vec!["progress".into()],
            merge: (self.slot == Slot::Merged).then_some(both as Merge),
            last_write_wins: last.then(|| "progress".into()).into_iter().collect(),
            analytics: false,
            ..AccountConfig::default()
        })
    }

    /// The game saves what it has read, one level up.
    fn save(&mut self, process: usize, a: &Account) {
        let who = {
            // (During a sign-in it's still the last player's.)
            let s = lock(&a.st);
            s.moving.clone().unwrap_or_else(|| s.me().to_string())
        };
        let read = a.read_save("progress");
        if !who.starts_with("p_") || read.is_none() && !a.ready() {
            return;
        }
        let read: Value = read.map_or(Value::Null, |t| serde_json::from_str(&t).unwrap());
        self.n += 1;
        let now = Instant::now();
        self.net.lock().unwrap().written.insert(self.n, now);
        let level = field(&read, "level") + 1;
        let save = json!({ "level": level, "by": who, "n": self.n, "in": [self.n] });
        self.say(format!("save {process} {save}"));
        a.write_save("progress", &save.to_string());
        self.saved.entry(who).or_default().push((level, self.n));
    }

    /// Another device of theirs goes on from what Partii has.
    fn elsewhere(&mut self, who: &str) {
        let cloud = self.w.lock().unwrap().cloud.clone();
        let mut cloud = cloud.lock().unwrap();
        let Some(there) = cloud.get_mut(&format!("p_{who}/progress")) else {
            return;
        };
        self.n += 1;
        let now = Instant::now();
        self.net.lock().unwrap().written.insert(self.n, now);
        let level = field(&there.1, "level") + 10;
        let save = json!({ "level": level, "by": format!("p_{who}"), "n": self.n, "in": [self.n] });
        *there = (there.0 + 1, save.clone());
        drop(cloud);
        self.say(format!("elsewhere {save}"));
    }

    fn slow(&self, takes: Duration) {
        let mut slow = SLOW.lock().unwrap();
        slow.retain(|(d, _)| !self.dirs.contains(d));
        if !takes.is_zero() {
            slow.extend(self.dirs.iter().map(|d| (d.clone(), takes)));
        }
    }
}

fn order(seed: u64) -> Result<(), String> {
    let mut dice = Dice(seed);
    let slot = [Slot::Merged, Slot::Plain, Slot::LastWins][dice.roll(3) as usize];
    let (w, net, since) = (Shared::default(), Arc::default(), Instant::now());
    let edge = bad_partii(seed, slot, &w, &net, since);
    let dir = new_dir(&format!("orders-{seed}"));
    // (Another way to the same folder: for this process it's another game's.)
    let second = dir.join("..").join(dir.file_name().unwrap());
    let dirs = [dir.clone(), second];
    let (n, saved) = (0, HashMap::new());
    let mut run = Run {
        since,
        slot,
        w,
        net,
        edge,
        dirs,
        n,
        saved,
    };
    let someone = |dice: &mut Dice| ["ada", "ada", "bob"][dice.roll(3) as usize];
    let mut games: [Option<Account>; 2] = [None, None];
    for _ in 0..24 {
        // Mostly the first process.
        let p = dice.one_in(4) as usize;
        match (dice.roll(12), &games[p]) {
            (0..=1, _) | (_, None) => {
                // The game lets go of the account, and starts the next one: at once, or later.
                run.say(format!("let go {p}"));
                games[p] = None;
                if dice.one_in(3) {
                    settle(dice.roll(1200));
                }
                let token = (!dice.one_in(5)).then(|| someone(&mut dice));
                games[p] = Some(run.start(p, token));
            }
            (2..=6, Some(a)) => run.save(p, a),
            (7, Some(a)) => {
                let who = someone(&mut dice);
                run.say(format!("sign in {p} {who}"));
                a.login("email", json!({ "who": who }));
                let end = Instant::now() + Duration::from_secs(8);
                while a.take_login().is_none() && Instant::now() < end {
                    settle(5);
                }
            }
            (8, _) => {
                let mut net = run.net.lock().unwrap();
                net.down = !net.down;
                let line = format!("{} down {}", since.elapsed().as_millis(), net.down);
                net.log.push(line);
            }
            (9, _) => {
                let takes = [0, 0, 20, 80][dice.roll(4) as usize];
                run.say(format!("disk {takes}"));
                run.slow(Duration::from_millis(takes));
            }
            (10, _) => run.elsewhere(someone(&mut dice)),
            _ => {
                run.say(format!("quit {p}"));
                games[p] = None;
            }
        }
        settle(match dice.roll(6) {
            0 => dice.roll(1500),
            1..=3 => dice.roll(200),
            _ => 0,
        });
    }
    drop(games);
    run.net.lock().unwrap().down = false;
    settle(4000);
    run.slow(Duration::ZERO);
    // Everybody comes back once more, after playing elsewhere.
    for who in ["ada", "bob"] {
        run.elsewhere(who);
        let a = run.start(0, Some(who));
        let end = Instant::now() + Duration::from_secs(40);
        while !(a.ready() && a.pending_writes() == 0) {
            if Instant::now() > end {
                run.net
                    .lock()
                    .unwrap()
                    .wrong
                    .push(format!("{who} never done"));
                break;
            }
            settle(20);
        }
        let mine = run.saved.get(&format!("p_{who}"));
        let best = mine.into_iter().flatten().max().copied();
        let cloud = cloud_of(&run.w, &format!("p_{who}/progress")).unwrap_or_default();
        let has = field(&cloud, "level");
        let mut offered = Vec::new();
        settle(100);
        while let Some(k) = a.take_save_conflict() {
            offered.push(k.contents);
        }
        run.say(format!(
            "{who} has {cloud} offered {offered:?} best {best:?}"
        ));
        let lost = match best {
            Some((level, _)) => has < level && offered.is_empty(),
            None => false,
        };
        if lost && slot != Slot::LastWins {
            let mut net = run.net.lock().unwrap();
            net.wrong.push(format!("{who}: {best:?} is lost"));
        }
    }
    settle(200);
    run.slow(Duration::ZERO);
    let _ = std::fs::remove_dir_all(dir);
    let net = run.net.lock().unwrap();
    if net.wrong.is_empty() {
        return Ok(());
    }
    Err(format!(
        "seed {seed} {slot:?}: {:#?}\n{}",
        net.wrong,
        net.log.join("\n")
    ))
}

#[test]
fn random_orders_keep_every_save_right() {
    let _quiet = QUIET.lock().unwrap_or_else(|p| p.into_inner());
    let seeds = std::env::var("PARTII_ORDERS").ok().and_then(|s| {
        let (from, to) = s.split_once("..")?;
        Some(from.parse().ok()?..to.parse().ok()?)
    });
    let seeds: std::ops::Range<u64> = seeds.unwrap_or(0..16);
    let more = (seeds.start == 0).then_some(ALWAYS).into_iter().flatten();
    let next = Mutex::new(seeds.chain(more));
    let wrong = Mutex::new(Vec::new());
    std::thread::scope(|s| {
        for _ in 0..16 {
            s.spawn(|| loop {
                let Some(seed) = next.lock().unwrap().next() else {
                    break;
                };
                if let Err(why) = order(seed) {
                    wrong.lock().unwrap().push(why);
                }
            });
        }
    });
    let wrong = wrong.into_inner().unwrap();
    assert!(
        wrong.is_empty(),
        "{} wrong\n{}",
        wrong.len(),
        wrong.join("\n\n")
    );
}
