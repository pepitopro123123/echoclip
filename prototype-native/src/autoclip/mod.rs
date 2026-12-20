//! Auto-clips: Echo saves (or marks) a moment by itself when the game says something happened: a triple kill, a goal,
//! an achievement - or when you shout into the mic (shout.rs, from Echo's own mic recording). Off until it's switched on. Only what a game or Steam offers to other programs on this PC is used
//! (a local interface, a log or a file), never a game's memory or the screen, and nothing leaves the PC.
//! A source (cs2.rs, lol.rs, ...) turns that into hits; here they are grouped into one moment and saved.
mod cs2;
mod dota;
mod fortnite;
mod lol;
mod minecraft;
mod pubg;
mod r6;
mod rocket;
mod robrun;
mod runescape;
mod rust;
mod shout;
mod steam;
mod steam_timeline;
mod warthunder;

use crate::settings::Store;
use echo_core::recorder::{log_line, Bookmark};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Src { Cs2, Dota, Lol, Rocket, Minecraft, Steam, Shout, Rsdw, WarThunder, Rust, Pubg, Fortnite, SteamTimeline, R6, RobRun }

/// (settings key, what it's called, on from the start)
pub type Event = (&'static str, &'static str, bool);

pub struct Source {
    pub src: Src,
    /// its switch
    pub key: &'static str,
    pub name: &'static str,
    pub sub: &'static str,
    pub events: &'static [Event],
}

pub const SOURCES: [Source; 15] = [
    Source { src: Src::Cs2, key: "auto_cs2", name: "Counter-Strike 2", sub: "Through Valve's Game State Integration. Echo puts a small file into the game's cfg folder; restart the game once.", events: cs2::EVENTS },
    Source { src: Src::Dota, key: "auto_dota", name: "Dota 2", sub: "Through Valve's Game State Integration. Echo puts a small file into the game's cfg folder; add -gamestateintegration to the game's launch options in Steam once.", events: dota::EVENTS },
    Source { src: Src::Lol, key: "auto_lol", name: "League of Legends", sub: "Through the game's own live data on this PC. Nothing to set up.", events: lol::EVENTS },
    Source { src: Src::Rocket, key: "auto_rl", name: "Rocket League", sub: "Through the game's Stats API. Echo switches it on in the game's settings file; restart the game once.", events: rocket::EVENTS },
    Source { src: Src::Minecraft, key: "auto_mc", name: "Minecraft", sub: "From the Java Edition log file, with the game in English.", events: minecraft::EVENTS },
    Source { src: Src::Steam, key: "auto_steam", name: "Steam achievements", sub: "Any Steam game, from the achievements Steam keeps on this PC.", events: steam::EVENTS },
    Source { src: Src::Shout, key: "auto_shout", name: "When you shout", sub: "A sudden yell or big laugh into your microphone while a game is open, in any game. A muted mic never counts.", events: shout::EVENTS },
    Source { src: Src::Rsdw, key: "auto_rsdw", name: "RuneScape: Dragonwilds", sub: "From the game's log file.", events: runescape::EVENTS },
    Source { src: Src::WarThunder, key: "auto_wt", name: "War Thunder", sub: "From the game's local HUD feed on this PC.", events: warthunder::EVENTS },
    Source { src: Src::Rust, key: "auto_rust", name: "Rust", sub: "From the game's log. Echo also adds the combat log to three key binds in keys.cfg; turning this off removes it again.", events: rust::EVENTS },
    Source { src: Src::Pubg, key: "auto_pubg", name: "PUBG: Battlegrounds", sub: "From the match replays the game saves on this PC.", events: pubg::EVENTS },
    Source { src: Src::Fortnite, key: "auto_fortnite", name: "Fortnite", sub: "From the match replays the game saves on this PC (Record Replays has to be on).", events: fortnite::EVENTS },
    Source { src: Src::SteamTimeline, key: "auto_stl", name: "Steam timeline", sub: "Markers games send to Steam's Game Recording (WARDOGS and Deadlock).", events: steam_timeline::EVENTS },
    Source { src: Src::R6, key: "auto_r6", name: "Rainbow Six Siege", sub: "From the match replays the game saves on this PC.", events: r6::EVENTS },
    Source { src: Src::RobRun, key: "auto_robrun", name: "Rob Run", sub: "From the game's log file. Only marks the moment; no clip is saved by itself.", events: robrun::EVENTS },
];

/// Games that need the maker's OK before a public build may use them (League: Riot's product registration) only show
/// once echoclip.link's update answer lists them in "flags". The list is kept in flags.json, so it holds offline too.
static FLAGS: Mutex<Option<Vec<String>>> = Mutex::new(None);

fn flags_file() -> std::path::PathBuf {
    echo_core::recorder::app_dir_pub().join("flags.json")
}

/// is this flag switched on by the server?
pub fn allowed(flag: &str) -> bool {
    let mut f = FLAGS.lock().unwrap();
    let list = f.get_or_insert_with(|| std::fs::read_to_string(flags_file()).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default());
    list.iter().any(|x| x == flag)
}

/// the update check's answer: an empty list hides those games again
pub fn set_flags(list: Vec<String>) {
    let mut f = FLAGS.lock().unwrap();
    if f.as_ref() == Some(&list) {
        return;
    }
    let _ = std::fs::write(flags_file(), serde_json::to_string(&list).unwrap_or_default());
    *f = Some(list);
}

/// shown in Settings and run at all; the server can also switch one source off ("off:auto_shout", 7 Dec 2026)
pub fn shown(s: &Source) -> bool {
    (s.src != Src::Lol || allowed("lol")) && !crate::crashmark::off(s.key)
}

/// Something worth keeping. `from` = when it began (the first kill of a triple), `wait` = how long more of it may follow.
#[derive(Clone, Debug, PartialEq)]
pub struct Hit {
    pub key: &'static str,
    pub label: String,
    /// the bigger one names the clip
    pub rank: u32,
    pub from: f64,
    pub at: f64,
    pub wait: f64,
}

/// One mark inside a moment: when (unix seconds), the kind of event (icon on the seek bar), its label and how strong
/// it is.
#[derive(Clone, Debug, PartialEq)]
pub struct Mark {
    pub t: f64,
    pub kind: &'static str,
    pub label: String,
    pub rank: u32,
}

/// The icon kind of a mark for an event (its key from the source's EVENTS, or its label for tests / unknown keys).
pub fn mark_kind(key: &str, label: &str) -> &'static str {
    match key {
        "auto_cs2_1" | "auto_dota_1" | "auto_lol_1" | "auto_mc_kill" | "auto_wt_kill" | "auto_pubg_kill"
        | "auto_fortnite_kill" => "kill",
        "auto_cs2_knife" => "knife",
        "auto_cs2_zeus" => "zeus",
        "auto_cs2_2" | "auto_cs2_3" | "auto_cs2_4" | "auto_dota_2" | "auto_dota_3" | "auto_dota_4"
        | "auto_lol_2" | "auto_lol_3" | "auto_lol_4" => "multi",
        "auto_cs2_5" | "auto_dota_5" | "auto_lol_5" | "auto_lol_ace" => "ace",
        "auto_dota_win" => "trophy",
        "auto_lol_steal" => "gem",
        "auto_rl_goal" => "ball",
        "auto_rl_epic" => "epic",
        "auto_rl_hat" => "hat",
        "auto_rl_save" => "save",
        "auto_rl_assist" => "assist",
        "auto_rl_demo" => "demo",
        "auto_mc_challenge" | "auto_steam_ach" => "medal",
        "auto_mc_goal" => "flag",
        "auto_mc_adv" => "star",
        "auto_mc_death" | "auto_rsdw_death" | "auto_wt_death" | "auto_rust_death" | "auto_pubg_death"
        | "auto_fortnite_death" | "auto_stl_death" | "auto_r6_death" | "auto_robrun_death" => "death",
        "auto_shout_loud" => "loud",
        "auto_stl_kill" => if label == "Kill" { "kill" } else { "multi" },
        "auto_stl_assist" => "assist",
        "auto_rust_kill" | "auto_r6_kill" => if label == "Headshot" { "headshot" } else { "kill" },
        "auto_robrun_knockout" => "knock",
        "auto_robrun_arrest" => "arrest",
        _ => mark_kind_label(label),
    }
}

/// Fallback by label: unknown / test keys, and labels saved before the kinds existed.
fn mark_kind_label(label: &str) -> &'static str {
    let l = label.to_ascii_lowercase();
    if l.contains("head") {
        "headshot"
    } else if l.contains("death") || l.contains("you died") || l == "died" {
        "death"
    } else if l.contains("knock") {
        "knock"
    } else if l.contains("arrest") {
        "arrest"
    } else if l.contains("ace") || l.contains("rampage") || l.contains("penta kill") {
        "ace"
    } else if l == "2k" || l == "3k" || l == "4k" || l.contains("double") || l.contains("triple")
        || l.contains("quad") || l.contains("ultra kill") || l.contains("multi-kill")
    {
        "multi"
    } else if l.contains("knife") {
        "knife"
    } else if l.contains("zeus") {
        "zeus"
    } else if l.contains("victory") {
        "trophy"
    } else if l.contains("steal") {
        "gem"
    } else if l.contains("achievement") || l.contains("challenge") {
        "medal"
    } else if l.contains("advancement") {
        "star"
    } else if l.contains("goal") {
        "flag"
    } else if l.contains("epic save") {
        "epic"
    } else if l.contains("save") {
        "save"
    } else if l.contains("hat trick") {
        "hat"
    } else if l.contains("assist") {
        "assist"
    } else if l.contains("demolition") {
        "demo"
    } else if l.contains("loud") {
        "loud"
    } else if l.contains("kill") {
        "kill"
    } else {
        "event"
    }
}

/// The Nth headshot in one moment: the second is a double head, the third a triple head...
pub fn head_streak(n: u32) -> String {
    match n {
        0 | 1 => "Headshot".into(),
        2 => "Double head".into(),
        3 => "Triple head".into(),
        4 => "Quad head".into(),
        _ => "Multi head".into(),
    }
}

/// One moment while it is still going on.
#[derive(Debug, Clone)]
pub struct Moment {
    pub src: Src,
    pub label: String,
    rank: u32,
    from: f64,
    first: f64,
    due: f64,
    pub marks: Vec<Mark>,
}

/// A moment is saved a minute after its first hit at the latest, sooner when the buffer is short: its beginning must
/// still be in there.
const LONGEST: f64 = 60.0;
fn longest(before: f64, buffer: f64) -> f64 { (buffer - before - 2.0).clamp(10.0, LONGEST) }

/// Hits that come close together are one moment: a 5-kill round is one clip and not five.
#[derive(Default)]
pub struct Group { now: Vec<Moment> }

impl Group {
    pub fn add(&mut self, src: Src, h: Hit, after: f64, longest: f64) {
        let due = h.at + after.max(h.wait);
        let kind = mark_kind(h.key, &h.label);
        if let Some(m) = self.now.iter_mut().find(|m| m.src == src && h.at <= m.due) {
            // a hit at the same moment as one already in the moment is the same event (e.g. a kill and the streak it ends)
            let fresh = m.marks.iter().all(|x| (x.t - h.at).abs() > 0.2);
            let mut label = h.label.clone();
            let mut rank = h.rank;
            if kind == "headshot" {
                // headshots in a row in the same moment count up: Double head, Triple head... (a body kill breaks the run)
                let body = m.marks.iter().filter(|x| matches!(x.kind, "kill" | "multi" | "ace" | "knife" | "zeus") && x.t < h.at - 0.2).map(|x| x.t).fold(f64::NEG_INFINITY, f64::max);
                let heads = m.marks.iter().filter(|x| x.kind == "headshot" && x.t > body && (x.t - h.at).abs() > 0.2).count() as u32;
                if heads >= 1 {
                    let n = heads + 1;
                    label = head_streak(n);
                    rank = rank.max(3 + n.min(5));
                }
            }
            if rank > m.rank {
                m.rank = rank;
                m.label = label.clone();
            }
            m.from = m.from.min(h.from);
            m.due = m.due.max(due).min(m.first + longest);
            if fresh {
                m.marks.push(Mark { t: h.at, kind, label, rank });
            }
            return;
        }
        self.now.push(Moment {
            src,
            label: h.label.clone(),
            rank: h.rank,
            from: h.from,
            first: h.at,
            due,
            marks: vec![Mark { t: h.at, kind, label: h.label, rank: h.rank }],
        });
    }
    /// The moments that are over.
    pub fn done(&mut self, now: f64) -> Vec<Moment> {
        let (over, on): (Vec<_>, Vec<_>) = std::mem::take(&mut self.now).into_iter().partition(|m| now >= m.due);
        self.now = on;
        over
    }
}

impl Moment {
    /// How many seconds of the buffer to save at `now`: `before` in front of the moment, no more than there is.
    pub fn seconds(&self, now: f64, before: f64, buffer: u32) -> u32 {
        ((now - self.from + before).ceil() as u32).clamp(5, buffer.max(5))
    }
    /// The moment's marks as they are written with the clip / recording: each with its own event kind and label.
    pub fn bookmarks(&self) -> Vec<Bookmark> {
        let mut v: Vec<Bookmark> = self.marks.iter().map(|m| Bookmark::typed(m.t, m.kind, &m.label)).collect();
        v.sort_by(|a, b| a.t.total_cmp(&b.t));
        v
    }
}

pub fn now_secs() -> f64 {
    SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64())
}

/// What's switched on, read again when the settings file changes.
#[derive(Clone, Default, PartialEq)]
struct Conf {
    on: bool,
    /// what to do in each game that's on: true = only mark
    mark: Vec<(Src, bool)>,
    before: f64,
    after: f64,
    max: u32,
    /// one clip when the next moment comes this soon
    gap: f64,
    /// seconds between two clips
    pause: f64,
    skip_own: bool,
    tag: bool,
    popup: String,
    src: Vec<Src>,
    keys: Vec<&'static str>,
}

impl Conf {
    fn read(s: &Store) -> Conf {
        let on = s.b("auto_clips");
        Conf {
            on,
            mark: SOURCES.iter().map(|x| {
                let own = s.s(&format!("{}_do", x.key));
                (x.src, if own.is_empty() { s.s("auto_do") == "mark" } else { own == "mark" })
            }).collect(),
            before: s.n("auto_before"),
            after: s.n("auto_after"),
            max: s.n("auto_max") as u32,
            gap: s.n("auto_gap"),
            pause: s.n("auto_pause"),
            skip_own: s.b("auto_skip_own"),
            tag: s.b("auto_tag"),
            popup: s.s("auto_popup"),
            src: SOURCES.iter().filter(|x| on && s.b(x.key) && shown(x)).map(|x| x.src).collect(),
            keys: SOURCES.iter().flat_map(|x| x.events.iter()).filter(|e| s.b(e.0)).map(|e| e.0).collect(),
        }
    }
}

static CONF: Mutex<Option<Conf>> = Mutex::new(None);
static GROUP: Mutex<Option<Group>> = Mutex::new(None);
/// what a source says about itself ("" = nothing yet)
static STATUS: Mutex<Vec<(Src, String)>> = Mutex::new(Vec::new());
static RUNNING: AtomicBool = AtomicBool::new(false);

pub fn status(src: Src) -> String {
    STATUS.lock().unwrap_or_else(|e| e.into_inner()).iter().find(|s| s.0 == src).map(|s| s.1.clone()).unwrap_or_default()
}

fn set_status(src: Src, t: &str) {
    let mut v = STATUS.lock().unwrap_or_else(|e| e.into_inner());
    match v.iter_mut().find(|s| s.0 == src) {
        Some(s) if s.1 == t => return,
        Some(s) => s.1 = t.into(),
        None => v.push((src, t.into())),
    }
    drop(v);
    log_line(&format!("auto-clips: {src:?}: {t}"));
    crate::rec_core::push(crate::rec_core::Ev::Settings);
}

/// Called by a source.
fn hit(src: Src, h: Hit) {
    let (after, longest) = {
        let c = CONF.lock().unwrap_or_else(|e| e.into_inner());
        match c.as_ref() {
            Some(c) if c.src.contains(&src) && c.keys.contains(&h.key) => (c.after.max(c.gap), longest(c.before, crate::rec_core::buffer_secs())),
            _ => return,
        }
    };
    log_line(&format!("auto-clips: {src:?}: {}", h.label));
    GROUP.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_with(Group::default).add(src, h, after, longest);
}

/// A source's thread runs until this says so.
#[derive(Clone)]
pub struct Stop(Arc<AtomicBool>);
impl Stop {
    fn new() -> Stop { Stop(Arc::new(AtomicBool::new(false))) }
    pub fn yes(&self) -> bool { self.0.load(Ordering::Relaxed) }
    /// Sleeps; true = stop now.
    pub fn nap(&self, ms: u64) -> bool {
        let mut left = ms;
        while left > 0 && !self.yes() {
            let n = left.min(200);
            std::thread::sleep(Duration::from_millis(n));
            left -= n;
        }
        self.yes()
    }
}

fn start(src: Src) -> Stop {
    let stop = Stop::new();
    let s = stop.clone();
    let _ = std::thread::Builder::new().name("autoclip".into()).spawn(move || match src {
        Src::Cs2 => cs2::run(s),
        Src::Dota => dota::run(s),
        Src::Lol => lol::run(s),
        Src::Rocket => rocket::run(s),
        Src::Minecraft => minecraft::run(s),
        Src::Steam => steam::run(s),
        Src::Shout => shout::run(s),
        Src::Rsdw => runescape::run(s),
        Src::WarThunder => warthunder::run(s),
        Src::Rust => rust::run(s),
        Src::Pubg => pubg::run(s),
        Src::Fortnite => fortnite::run(s),
        Src::SteamTimeline => steam_timeline::run(s),
        Src::R6 => r6::run(s),
        Src::RobRun => robrun::run(s),
    });
    stop
}

/// Started once with the recorder. With auto-clips off it only looks at the settings file's time now and then.
pub fn init() {
    if RUNNING.swap(true, Ordering::Relaxed) { return; }
    let _ = std::thread::Builder::new().name("autoclips".into()).spawn(|| {
        let mut seen = None;
        let mut on: Vec<(Src, Stop)> = vec![];
        let mut saved: Vec<(Src, u32, f64)> = vec![];
        loop {
            let t = std::fs::metadata(crate::settings::path()).and_then(|m| m.modified()).ok();
            if t != seen {
                seen = t;
                let c = Conf::read(&Store::load());
                on.retain(|(s, stop)| {
                    let keep = c.src.contains(s);
                    if !keep {
                        stop.0.store(true, Ordering::Relaxed);
                        set_status(*s, "");
                        unset(*s);
                    }
                    keep
                });
                for s in &c.src {
                    if !on.iter().any(|o| o.0 == *s) { on.push((*s, start(*s))); }
                }
                *CONF.lock().unwrap_or_else(|e| e.into_inner()) = Some(c);
            }
            let over = GROUP.lock().unwrap_or_else(|e| e.into_inner()).as_mut().map(|g| g.done(now_secs())).unwrap_or_default();
            for m in over { keep(m, &mut saved); }
            std::thread::sleep(Duration::from_millis(if on.is_empty() { 2000 } else { 500 }));
        }
    });
}

fn unset(src: Src) {
    match src {
        Src::Cs2 => cs2::remove(),
        Src::Dota => dota::remove(),
        Src::Rocket => rocket::restore(),
        Src::Rust => rust::restore(),
        _ => {}
    }
}

/// %LOCALAPPDATA% on Windows, the XDG data folder elsewhere.
pub fn local_app_data() -> Option<std::path::PathBuf> {
    if cfg!(windows) {
        std::env::var("LOCALAPPDATA").ok().filter(|s| !s.is_empty()).map(std::path::PathBuf::from)
    } else {
        std::env::var("XDG_DATA_HOME").ok().filter(|s| !s.is_empty()).map(std::path::PathBuf::from)
            .or_else(|| std::env::var("HOME").ok().map(|h| std::path::PathBuf::from(h).join(".local/share")))
    }
}

/// A hit for something that happened at `at` still fits in the recorder's buffer.
pub fn recent(at: f64) -> bool {
    let now = now_secs();
    at <= now + 2.0 && now - at <= crate::rec_core::buffer_secs().max(5.0) - 1.0
}

/// Is the whole moment in a clip the player just saved themself?
fn in_clip(m: &Moment, own: (f64, f64)) -> bool {
    m.marks.iter().all(|x| x.t >= own.0 && x.t <= own.1)
}

/// A moment is over: save it or mark it.
fn keep(m: Moment, saved: &mut Vec<(Src, u32, f64)>) {
    let Some(c) = CONF.lock().unwrap_or_else(|e| e.into_inner()).clone() else { return };
    if !c.src.contains(&m.src) { return; }
    let now = now_secs();
    let every = c.popup == "on";
    if c.mark.iter().any(|x| x.0 == m.src && x.1) {
        crate::rec_core::auto_mark(&m.label, &m.bookmarks(), every);
        return;
    }
    if c.skip_own && in_clip(&m, crate::rec_core::own_clip()) {
        log_line(&format!("auto-clips: {:?}: {} is in your own clip", m.src, m.label));
        return;
    }
    // so many per game; half an hour without one counts as a new game
    let n = match saved.iter_mut().find(|s| s.0 == m.src) {
        Some(s) => {
            if now - s.2 > 1800.0 { s.1 = 0; }
            s
        }
        None => {
            saved.push((m.src, 0, 0.0));
            saved.last_mut().unwrap()
        }
    };
    if n.1 > 0 && now - n.2 < c.pause {
        log_line(&format!("auto-clips: {:?}: {} not saved, {} s since the last one", m.src, m.label, (now - n.2) as u32));
        return;
    }
    n.2 = now;
    if c.max > 0 && n.1 >= c.max {
        if n.1 == c.max {
            log_line(&format!("auto-clips: {:?}: {} saved, no more in this game", m.src, c.max));
            if c.popup != "off" { crate::rec_core::toast("Auto-clips are done for now", &format!("{} saved in this game", c.max), true); }
            n.1 += 1;
        }
        return;
    }
    n.1 += 1;
    crate::rec_core::auto_save(&m, c.before, c.tag, every);
}

/// Steam's own folders on this PC.
pub fn steam_roots() -> Vec<std::path::PathBuf> {
    let mut v = vec![];
    #[cfg(windows)]
    if let Some(p) = reg_text("Software\\Valve\\Steam", "SteamPath") { v.push(std::path::PathBuf::from(p)); }
    #[cfg(not(windows))]
    if let Ok(h) = std::env::var("HOME") {
        for p in [".local/share/Steam", ".steam/steam", ".var/app/com.valvesoftware.Steam/.local/share/Steam"] {
            v.push(std::path::PathBuf::from(&h).join(p));
        }
    }
    let mut out: Vec<std::path::PathBuf> = vec![];
    for p in v {
        let p = p.canonicalize().unwrap_or(p);
        if p.join("steamapps").is_dir() && !out.contains(&p) { out.push(p); }
    }
    out
}

#[cfg(windows)]
fn reg_text(key: &str, name: &str) -> Option<String> {
    use windows_sys::Win32::System::Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_SZ};
    let w = |s: &str| s.encode_utf16().chain([0]).collect::<Vec<u16>>();
    let mut buf = [0u16; 520];
    let mut len = (buf.len() * 2) as u32;
    // SAFETY: NUL-terminated key and value names that live until the end of the statement; len tells Windows the buffer's size in bytes.
    let r = unsafe { RegGetValueW(HKEY_CURRENT_USER, w(key).as_ptr(), w(name).as_ptr(), RRF_RT_REG_SZ, std::ptr::null_mut(), buf.as_mut_ptr().cast(), &mut len) };
    (r == 0).then(|| String::from_utf16_lossy(&buf[..(len as usize / 2).saturating_sub(1)]))
}

/// Every Steam library's steamapps/common/<game> that exists.
pub fn steam_game(dir: &str) -> Option<std::path::PathBuf> {
    let mut libs = vec![];
    for r in steam_roots() {
        libs.push(r.join("steamapps"));
        if let Ok(t) = std::fs::read_to_string(r.join("steamapps/libraryfolders.vdf")) {
            libs.extend(vdf_paths(&t).into_iter().map(|p| std::path::PathBuf::from(p).join("steamapps")));
        }
    }
    libs.into_iter().map(|l| l.join("common").join(dir)).find(|p| p.is_dir())
}

fn vdf_paths(t: &str) -> Vec<String> {
    t.lines().filter_map(|l| {
        let mut p = l.split('"').skip(1).step_by(2);
        (p.next()? == "path").then(|| p.next().map(|x| x.replace("\\\\", "\\")))?
    }).collect()
}

/// The secret both Valve games send back, so nothing else on the PC can fake a kill.
fn token() -> String {
    remembered("token").unwrap_or_else(|| {
        use std::hash::{BuildHasher, Hasher};
        let r = || std::collections::hash_map::RandomState::new().build_hasher().finish();
        let t = format!("{:016x}{:016x}", r(), r());
        remember("token", &t);
        t
    })
}

/// The small file where this remembers what it changed elsewhere (a token, the old value of a game's setting).
fn memory() -> std::path::PathBuf { echo_core::settings::data_dir().join("autoclip.json") }
fn remembered(k: &str) -> Option<String> {
    let t = std::fs::read_to_string(memory()).ok()?;
    serde_json::from_str::<serde_json::Value>(&t).ok()?.get(k)?.as_str().map(String::from)
}
fn remember(k: &str, v: &str) {
    let mut o: serde_json::Map<String, serde_json::Value> = std::fs::read_to_string(memory()).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default();
    if v.is_empty() { o.remove(k); } else { o.insert(k.into(), v.into()); }
    let _ = std::fs::write(memory(), serde_json::Value::Object(o).to_string());
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The four that talk over the network, against a stand-in for the games that listens on their ports (scratch HOME):
    /// HOME=... cargo test games_here -- --ignored --nocapture
    #[test]
    #[ignore]
    fn games_here() {
        let all = [Src::Cs2, Src::Dota, Src::Lol, Src::Rocket];
        *CONF.lock().unwrap() = Some(Conf { on: true, after: 5.0, src: all.to_vec(), keys: SOURCES.iter().flat_map(|x| x.events.iter()).map(|e| e.0).collect(), ..Default::default() });
        let stops: Vec<Stop> = all.into_iter().map(start).collect();
        std::thread::sleep(Duration::from_secs(20));
        for s in &stops { s.0.store(true, Ordering::Relaxed); }
        for m in GROUP.lock().unwrap().as_mut().map(|g| g.done(now_secs() + 100.0)).unwrap_or_default() { println!("SAVED {:?} {} x{}", m.src, m.label, m.marks.len()); }
        for s in all { println!("STATUS {s:?} {}", status(s)); }
    }
    fn h(label: &str, rank: u32, from: f64, at: f64) -> Hit { Hit { key: "k", label: label.into(), rank, from, at, wait: 8.0 } }

    #[test]
    fn kills_close_together_are_one_moment() {
        let mut g = Group::default();
        g.add(Src::Cs2, h("2K", 2, 100.0, 104.0), 5.0, LONGEST);
        g.add(Src::Cs2, h("3K", 3, 100.0, 109.0), 5.0, LONGEST);
        assert!(g.done(116.9).is_empty());
        let d = g.done(117.0);
        assert_eq!((d.len(), d[0].label.as_str(), d[0].marks.len()), (1, "3K", 2));
        assert_eq!(d[0].marks.iter().map(|m| (m.label.as_str(), m.kind)).collect::<Vec<_>>(), [("2K", "multi"), ("3K", "multi")]);
        // 15 s in front of the first kill
        assert_eq!(d[0].seconds(117.0, 15.0, 180), 32);
        // never more than the buffer has
        assert_eq!(d[0].seconds(117.0, 15.0, 30), 30);
    }
    #[test]
    fn a_late_one_is_its_own_and_other_games_dont_mix() {
        let mut g = Group::default();
        g.add(Src::Cs2, h("2K", 2, 0.0, 10.0), 5.0, LONGEST);
        g.add(Src::Steam, h("Achievement", 1, 12.0, 12.0), 5.0, LONGEST);
        g.add(Src::Cs2, h("Ace", 5, 30.0, 40.0), 5.0, LONGEST);
        assert_eq!(g.done(100.0).len(), 3);
    }
    #[test]
    fn it_ends_after_a_minute() {
        let mut g = Group::default();
        for i in 0..20 { g.add(Src::Minecraft, h("Kill", 1, 0.0, i as f64 * 5.0), 5.0, LONGEST); }
        assert_eq!(g.done(60.0).len(), 1);
    }
    #[test]
    fn a_short_buffer_keeps_the_beginning() {
        assert_eq!((longest(15.0, 180.0), longest(15.0, 30.0), longest(60.0, 30.0)), (60.0, 13.0, 10.0));
    }
    #[test]
    fn your_own_clip_already_has_it() {
        let m = Moment {
            src: Src::Cs2,
            label: "3K".into(),
            rank: 3,
            from: 100.0,
            first: 104.0,
            due: 112.0,
            marks: vec![
                Mark { t: 104.0, kind: "multi", label: "2K".into(), rank: 2 },
                Mark { t: 109.0, kind: "multi", label: "3K".into(), rank: 3 },
            ],
        };
        assert!(in_clip(&m, (80.0, 110.0)));
        assert!(!in_clip(&m, (80.0, 106.0)));
        assert!(!in_clip(&m, (0.0, 0.0)));
    }
    #[test]
    fn every_event_has_a_kind() {
        for s in SOURCES {
            for e in s.events {
                assert_ne!(mark_kind(e.0, e.1), "event", "{} ({}) has no mark kind", e.0, e.1);
            }
        }
        assert_eq!(mark_kind("auto_cs2_knife", "Knife kill"), "knife");
        assert_eq!(mark_kind("auto_cs2_zeus", "Zeus kill"), "zeus");
        assert_eq!(mark_kind("auto_dota_win", "Victory"), "trophy");
        assert_eq!(mark_kind("auto_lol_steal", "Baron steal"), "gem");
        assert_eq!(mark_kind("auto_lol_ace", "Team ace"), "ace");
        assert_eq!(mark_kind("auto_rl_epic", "Epic save"), "epic");
        assert_eq!(mark_kind("auto_stl_kill", "Double"), "multi");
        assert_eq!(mark_kind("auto_stl_assist", "Assist"), "assist");
        assert_eq!(mark_kind("auto_rust_kill", "Headshot"), "headshot");
        assert_eq!(mark_kind("auto_rust_kill", "Kill"), "kill");
        // unknown keys and old names fall back by label
        assert_eq!(mark_kind("k", "Headshot"), "headshot");
        assert_eq!(mark_kind("k", "Knocked out"), "knock");
        assert_eq!(mark_kind("k", "Arrested"), "arrest");
        assert_eq!(mark_kind("k", "Penta kill"), "ace");
        assert_eq!(mark_kind("k", "Ultra kill"), "multi");
        assert_eq!(mark_kind("k", "Advancement"), "star");
        assert_eq!(mark_kind("k", "Something new"), "event");
    }
    #[test]
    fn robrun_knockout_and_death_keep_their_own_marks() {
        let mut g = Group::default();
        let knock = Hit { key: "auto_robrun_knockout", label: "Knocked out".into(), rank: 1, from: 100.0, at: 100.0, wait: 8.0 };
        let death = Hit { key: "auto_robrun_death", label: "Death".into(), rank: 2, from: 105.0, at: 105.0, wait: 8.0 };
        g.add(Src::RobRun, knock, 5.0, LONGEST);
        g.add(Src::RobRun, death, 5.0, LONGEST);
        let d = g.done(200.0);
        assert_eq!(d.len(), 1);
        assert_eq!((d[0].label.as_str(), d[0].marks.len()), ("Death", 2));
        assert_eq!(d[0].marks.iter().map(|m| (m.kind, m.label.as_str(), m.rank)).collect::<Vec<_>>(), [("knock", "Knocked out", 1), ("death", "Death", 2)]);
        let b = d[0].bookmarks();
        assert_eq!(b, vec![Bookmark::typed(100.0, "knock", "Knocked out"), Bookmark::typed(105.0, "death", "Death")]);
    }
    #[test]
    fn headshots_in_a_row_count_up() {
        let hs = |at: f64| Hit { key: "auto_rust_kill", label: "Headshot".into(), rank: 4, from: at, at, wait: 8.0 };
        let kill = |at: f64| Hit { key: "auto_rust_kill", label: "Kill".into(), rank: 3, from: at, at, wait: 8.0 };
        let mut g = Group::default();
        for t in [10.0, 12.0, 14.0, 16.0, 18.0] {
            g.add(Src::Rust, hs(t), 5.0, LONGEST);
        }
        // a body kill right after is its own kind, and the duplicated hit at 18.0 doesn't add a mark
        g.add(Src::Rust, hs(18.0), 5.0, LONGEST);
        g.add(Src::Rust, kill(20.0), 5.0, LONGEST);
        // the body kill broke the run: the next headshot is a single head again
        g.add(Src::Rust, hs(22.0), 5.0, LONGEST);
        g.add(Src::Rust, hs(24.0), 5.0, LONGEST);
        let d = g.done(300.0);
        assert_eq!(d.len(), 1);
        let m = &d[0];
        assert_eq!((m.label.as_str(), m.rank), ("Multi head", 8));
        assert_eq!(
            m.marks.iter().map(|x| (x.kind, x.label.as_str(), x.rank)).collect::<Vec<_>>(),
            [
                ("headshot", "Headshot", 4),
                ("headshot", "Double head", 5),
                ("headshot", "Triple head", 6),
                ("headshot", "Quad head", 7),
                ("headshot", "Multi head", 8),
                ("kill", "Kill", 3),
                ("headshot", "Headshot", 4),
                ("headshot", "Double head", 5),
            ]
        );
        assert_eq!(head_streak(2), "Double head");
        assert_eq!(head_streak(3), "Triple head");
    }
    #[test]
    fn library_folders() {
        assert_eq!(vdf_paths("\"libraryfolders\"\n{\n\t\"0\"\n\t{\n\t\t\"path\"\t\t\"D:\\\\Games\"\n\t\t\"label\"\t\t\"\"\n"), vec!["D:\\Games"]);
    }
    #[test]
    fn every_event_has_its_own_key() {
        let mut k: Vec<&str> = SOURCES.iter().flat_map(|s| s.events.iter().map(|e| e.0).chain([s.key])).collect();
        let n = k.len();
        k.sort();
        k.dedup();
        assert_eq!(n, k.len());
    }
}
