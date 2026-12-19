//! first-run setup ("Welcome to Echo", Echo's #setup), the mic test + microphone list, the
//! "Show me around" tour (once after the setup, again from Settings > App), and the sidebar update card wired to
//! Echo's server: GET /update/<windows|linux>/x86_64/<version> (204 = up to date, else {version, notes, url,
//! signature}) + GET /changes?since=<version> for the updates someone skipped. "Restart Echo" downloads the
//! installer, checks its minisign signature against Echo's updater key (tauri.conf.json) and runs it.
//! Test hooks: ECHO_SETUP=1 opens the setup, ECHO_TOUR=1 starts the tour (2-6: at that step), ECHO_FAKE_VERSION=1.0.50 pretends to be
//! that version (a hand-made build is 0.1.0 and never offers updates, like Echo).
use crate::settings::Store;
use crate::{AppWindow, LangItem, SBox, SRow, Su, SuStep, Tour, Upd, UpdOld};
use slint::{ComponentHandle, ModelRc, VecModel};
use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::Duration;

type Refresh = Rc<dyn Fn()>;

/// Echo's updater public key (src-tauri/tauri.conf.json plugins.updater.pubkey - public, not a secret)
const UPDATER_PUBKEY: &str = "dW50cnVzdGVkIGNvbW1lbnQ6IG1pbmlzaWduIHB1YmxpYyBrZXk6IDYwRDk3QzlDNzIzQzQ5NkYKUldSdlNUeHluSHpaWUhIc2d0NVR2cThJRXBISXh2aCtuUm5MTmRKTDBOT1FSVkRYRjNiZGxQK2QK";

const TOUR: [(&str, &str, &str); 6] = [
    ("Your clips", "Every clip lands here. Hover one for its buttons; hold Ctrl to show them on every clip.", "library"),
    ("Your save key", "Press it in a game and the last minutes become a clip. Click a key to change it.", "library"),
    ("Save without a key", "Saves a clip right now. Record next to it records until you press it again.", "library"),
    ("Find clips fast", "Filter by game, cloud or type - or just search.", "library"),
    ("Share links", "Free Echo Cloud makes links that play right inside Discord.", "settings"),
    ("Watermark & storage", "Where clips go, how big they get, and the small Echo logo on shares (you can turn it off here).", "settings"),
];

thread_local! {
    static MODEL: RefCell<Option<(Rc<VecModel<SBox>>, Vec<Rc<VecModel<SRow>>>)>> = const { RefCell::new(None) };
    static STORE: RefCell<Option<Rc<RefCell<Store>>>> = const { RefCell::new(None) };
    static PENDING: RefCell<Option<Update>> = const { RefCell::new(None) };
    static TIMERS: RefCell<Vec<slint::Timer>> = const { RefCell::new(vec![]) };
    /// the window (focused() comes from winit's handler) + the Settings page refresh
    static APP: RefCell<Option<slint::Weak<AppWindow>>> = const { RefCell::new(None) };
    static REFRESH: RefCell<Option<Refresh>> = const { RefCell::new(None) };
    /// when Echo last asked for an update (None = not yet: the first check is 30 s after start)
    static UPD_LAST: std::cell::Cell<Option<std::time::Instant>> = const { std::cell::Cell::new(None) };
    /// what's typed in the language search
    static LANG_Q: RefCell<String> = const { RefCell::new(String::new()) };
    /// the language in use when the list opened (shown first)
    static LANG_TOP: RefCell<String> = const { RefCell::new(String::new()) };
    /// Settings' line under the version ("" = the normal text) + a check by hand is running
    static UPD_STATE: RefCell<String> = const { RefCell::new(String::new()) };
    static CHECKING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// 16 Dec 2026: a click on "Restart Echo" asks the server again first and installs what it names now (the offer
    /// could be hours old: taken back since, or the download replaced by a newer build with another signature)
    static INSTALL_AFTER: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// ... and a download or signature check that fails asks once more before saying so
    static RETRIED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// the crash-loop install (crashmark::unfinished) runs once per start
    static CRASH_INSTALL: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[derive(Clone)]
pub struct Update {
    pub version: String,
    pub url: String,
    pub signature: String,
}

/// the newer version the last check found
pub fn pending() -> Option<Update> {
    PENDING.with(|p| p.borrow().clone())
}
pub fn pending_version() -> Option<String> {
    PENDING.with(|p| p.borrow().as_ref().map(|u| u.version.clone()))
}

/// the setup's rows follow every change (main.rs srefresh calls this)
pub fn refresh(a: &AppWindow, st: &Store) {
    if !a.global::<Su>().get_open() {
        return;
    }
    MODEL.with(|m| {
        let mut m = m.borrow_mut();
        let (model, inner) = m.get_or_insert_with(|| (Rc::new(VecModel::default()), vec![]));
        a.global::<Su>().set_boxes(ModelRc::from(model.clone()));
        crate::settings::apply(model, inner, st.boxes_of("setup"));
        let steps: Vec<SuStep> = st.titles_of("setup").iter().map(|t| step_text(t)).collect();
        a.global::<Su>().set_steps(ModelRc::new(VecModel::from(steps)));
    });
    fill_langs(a);
}

/// (heading, intro, optional, icon) of a setup step, by its name in the list. The icons are the ones the same things
/// have elsewhere in Echo (Settings menu, title bar, library); the globe is the only one drawn for this.
fn step_text(title: &str) -> SuStep {
    let (head, intro, optional, icon) = match title {
        "Language" => ("Your language", "Echo speaks your PC's language when it has it. Pick another one here if you like.", false, GLOBE),
        "Save key" => ("Your save key", "Press it in any game and Echo saves what just happened.", false, nav_icon("hotkeys")),
        "Audio" => ("Your audio", "Pick when Echo records and what its clips hear. Everything can be fine-tuned later in Settings.", false, nav_icon("audio")),
        "Quality" => ("Recording quality", "Standard suits most PCs. Higher looks sharper but takes more space.", false, nav_icon("quality")),
        "Old clips" => ("Your old clips", "Moving from another clip app? Bring your clips along - you can also do this later.", false, MOVE_IN),
        "Whole games" => ("Record whole games", "Want the whole match, not only the highlights? Echo can record every game from start to end, and your save key keeps working while it records.", true, REC),
        "Start with PC" => ("Start with your PC?", "Turn it on to have your clips ready without opening Echo first.", true, POWER),
        "Controller" => ("Your controller", "Playing with a pad? Set a button combo and it saves a clip like your save key.", true, nav_icon("games")),
        "Disk space" => ("Disk space", "Echo can shrink old clips while your PC is idle, keep to a limit or clear out old ones - favourites are always kept.", true, nav_icon("storage")),
        "Test it" => ("Test it", "A short check that game sound and your mic get recorded.", true, PLAY),
        _ => (title, "", true, ""),
    };
    SuStep { name: title.into(), head: head.into(), intro: intro.into(), optional, lang: title == "Language", icon: icon.into(), compact: title == "Audio" }
}

const GLOBE: &str = "M12 3a9 9 0 1 0 0 18a9 9 0 1 0 0-18z M3.5 9h17 M3.5 15h17 M12 3c-2.4 2.5-3.6 5.5-3.6 9s1.2 6.5 3.6 9 M12 3c2.4 2.5 3.6 5.5 3.6 9s-1.2 6.5-3.6 9";
/// Ic.move (Move to folder)
const MOVE_IN: &str = "M3 7a2 2 0 0 1 2-2h4l2 2h8a2 2 0 0 1 2 2v8a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2z M10 13h6 M13 10l3 3-3 3";
/// a record button: a dot in a ring (shared icons "record")
const REC: &str = "M12 3a9 9 0 1 0 0 18a9 9 0 1 0 0-18z M12 8.5a3.5 3.5 0 1 0 0 7a3.5 3.5 0 1 0 0-7z";
/// Ic.play
const PLAY: &str = "M7 4v16l13-8z";
/// shared icon la-power (on / off): the Start with your PC step
const POWER: &str = "M12 3v8M6.3 6.3a8 8 0 1 0 11.4 0";

fn nav_icon(id: &str) -> &'static str {
    crate::settings::NAV.iter().find(|n| n.0 == id).map_or("", |n| n.3)
}

/// a language's name in English (the list shows it small next to the language's own name)
fn english_name(code: &str) -> &'static str {
    match code {
        "en" => "English",
        "pt" => "Portuguese",
        "de" => "German",
        "es" => "Spanish",
        "fr" => "French",
        "tr" => "Turkish",
        "ja" => "Japanese",
        "da" => "Danish",
        "fo" => "Faroese",
        "pl" => "Polish",
        "it" => "Italian",
        "nl" => "Dutch",
        "sv" => "Swedish",
        "no" => "Norwegian",
        "ru" => "Russian",
        "uk" => "Ukrainian",
        "lt" => "Lithuanian",
        "lv" => "Latvian",
        "vi" => "Vietnamese",
        "cs" => "Czech",
        "hu" => "Hungarian",
        _ => "",
    }
}

/// the language list for the setup's Language step and the one-time pick, filtered by the search (own name, English
/// name or code)
fn fill_langs(a: &AppWindow) {
    let mine = crate::i18n::system_lang();
    let all = crate::i18n::available();
    let q = LANG_Q.with(|q| q.borrow().trim().to_lowercase());
    let mut v: Vec<LangItem> = all
        .iter()
        .map(|(c, n)| LangItem { code: (*c).into(), name: (*n).into(), en: english_name(c).into(), mine: *c == mine })
        .filter(|l| q.is_empty() || l.name.to_lowercase().contains(&q) || l.en.to_lowercase().contains(&q) || l.code.as_str() == q)
        .collect();
    // the language in use when the list opened first, then the PC's own, then the rest in Echo's order (fixed while
    // it's open, so a row never jumps away under the mouse)
    let top = LANG_TOP.with(|t| t.borrow().clone());
    v.sort_by_key(|l| (l.code.as_str() != top, !l.mine));
    let su = a.global::<Su>();
    su.set_lang_total(all.len() as i32);
    su.set_lang(crate::i18n::current().into());
    su.set_langs(ModelRc::new(VecModel::from(v)));
}

/// the language list on its own: once for people updating, and from Settings › Appearance (Change)
fn open_langpick(a: &AppWindow, from_settings: bool) {
    LANG_Q.with(|q| q.borrow_mut().clear());
    LANG_TOP.with(|t| *t.borrow_mut() = crate::i18n::current());
    fill_langs(a);
    a.global::<Su>().set_pick_settings(from_settings);
    a.global::<Su>().set_pick_open(true);
}

pub fn open_setup(a: &AppWindow) {
    LANG_Q.with(|q| q.borrow_mut().clear());
    LANG_TOP.with(|t| *t.borrow_mut() = crate::i18n::current());
    let su = a.global::<Su>();
    su.set_step(0);
    su.set_reached(0);
    su.set_open(true);
    STORE.with(|s| {
        if let Some(st) = s.borrow().as_ref() {
            refresh(a, &st.borrow());
        }
    });
}

/// Settings buttons this module owns. true = handled.
pub fn act(a: &AppWindow, store: &Rc<RefCell<Store>>, r: &Refresh, act: &str) -> bool {
    match act {
        "welcome" => open_setup(a),
        // Settings > Quality, on PCs with slower built-in graphics
        "light_quality" => {
            let res = store.borrow_mut().write(&[("fps", serde_json::json!(30)), ("codec", serde_json::json!("h264"))]);
            match res {
                Ok(()) => r(),
                Err(e) => crate::toast(a, e),
            }
        }
        "langpick" => open_langpick(a, true),
        "tour" => start_tour(a),
        "updates" => check_updates(a, true),
        "mictest" => mic_test(a, store, r),
        "voicetest" => voice_test(store, r),
        _ => return false,
    }
    true
}

pub fn wire(app: &AppWindow, store: Rc<RefCell<Store>>, r: Refresh) {
    STORE.with(|s| *s.borrow_mut() = Some(store.clone()));
    // setup: first start (Echo's settings.json has no setup_done yet)
    {
        let (w, store) = (app.as_weak(), store.clone());
        app.global::<Su>().on_done(move || {
            let Some(a) = w.upgrade() else { return };
            let _ = store.borrow_mut().write(&[("setup_done", serde_json::json!(true)), ("lang_asked", serde_json::json!(true))]);
            a.global::<Su>().set_open(false);
            store.borrow_mut().listening.clear();
            let w = a.as_weak();
            slint::Timer::single_shot(Duration::from_millis(600), move || {
                if let Some(a) = w.upgrade() {
                    start_tour(&a);
                }
            });
        });
    }
    let first = !store.borrow().v.get("setup_done").and_then(|v| v.as_bool()).unwrap_or(false);
    if first || std::env::var("ECHO_SETUP").is_ok() {
        let w = app.as_weak();
        slint::Timer::single_shot(Duration::from_millis(400), move || {
            if let Some(a) = w.upgrade() {
                open_setup(&a);
            }
        });
    } else {
        // 29 Nov 2026: people who had Echo before it spoke other languages get asked once (the setup asks new people).
        // Someone who already picked one in Settings isn't asked; nor is anyone when there's only English.
        let asked = store.borrow().v.get("lang_asked").and_then(|v| v.as_bool()).unwrap_or(false);
        let picked = !store.borrow().s("language").is_empty();
        if std::env::var("ECHO_LANGPICK").is_ok() || (!asked && !picked && crate::i18n::available().len() > 1) {
            let w = app.as_weak();
            slint::Timer::single_shot(Duration::from_millis(600), move || {
                if let Some(a) = w.upgrade() {
                    open_langpick(&a, false);
                }
            });
        } else if !asked {
            let _ = store.borrow_mut().write(&[("lang_asked", serde_json::json!(true))]);
        }
    }
    // a language picked in the list: it shows at once. The PC's own language is saved as "" (follow the PC).
    {
        let (w, store, r) = (app.as_weak(), store.clone(), r.clone());
        app.global::<Su>().on_pick_lang(move |code| {
            let Some(a) = w.upgrade() else { return };
            let keep = if code.as_str() == crate::i18n::system_lang() { String::new() } else { code.to_string() };
            let _ = store.borrow_mut().write(&[("language", serde_json::json!(keep))]);
            crate::i18n::apply(&a, &keep);
            fill_langs(&a);
            r();
        });
    }
    {
        let w = app.as_weak();
        app.global::<Su>().on_lang_search(move |q| {
            LANG_Q.with(|x| *x.borrow_mut() = q.to_string());
            if let Some(a) = w.upgrade() {
                fill_langs(&a);
            }
        });
    }
    {
        let (w, store) = (app.as_weak(), store.clone());
        app.global::<Su>().on_pick_done(move || {
            let _ = store.borrow_mut().write(&[("lang_asked", serde_json::json!(true))]);
            if let Some(a) = w.upgrade() {
                a.global::<Su>().set_pick_open(false);
            }
        });
    }
    // tour buttons
    {
        let w = app.as_weak();
        app.global::<Tour>().on_next(move || {
            if let Some(a) = w.upgrade() {
                let s = a.global::<Tour>().get_step();
                tour_go(&a, s + 1);
            }
        });
    }
    {
        let w = app.as_weak();
        app.global::<Tour>().on_skip(move || {
            if let Some(a) = w.upgrade() {
                a.global::<Tour>().set_step(-1);
            }
        });
    }
    if let Ok(at) = std::env::var("ECHO_TOUR") {
        let w = app.as_weak();
        slint::Timer::single_shot(Duration::from_millis(1200), move || {
            if let Some(a) = w.upgrade() {
                match at.parse::<i32>() {
                    Ok(n) if n > 1 => tour_go(&a, n - 1),
                    _ => start_tour(&a),
                }
            }
        });
    }
    // microphones (the list takes a moment: ffmpeg / pactl on a thread)
    {
        let (store, r) = (store.clone(), r.clone());
        crate::lib_net::bg(list_mics, move |(m, def)| {
            let mut st = store.borrow_mut();
            st.mics = m;
            st.mic_default = def;
            drop(st);
            r();
        });
    }
    // output devices for Settings > Audio > Sound devices (GitHub #6)
    {
        let (store, r) = (store.clone(), r.clone());
        crate::lib_net::bg(echo_core::recorder::list_outputs, move |o| {
            store.borrow_mut().outs = o;
            r();
        });
    }
    // update card - like Echo, "What's new" soon after start, the first check after 30 s, then every
    // 2 h, and again when the window comes to the front (focused(), at most every 5 min)
    APP.with(|x| *x.borrow_mut() = Some(app.as_weak()));
    REFRESH.with(|x| *x.borrow_mut() = Some(r.clone()));
    wire_updates(app);
    crate::autoupd::start(app);
    crate::specs::warm();
    let w = app.as_weak();
    slint::Timer::single_shot(Duration::from_secs(8), {
        let w = w.clone();
        move || {
            if let Some(a) = w.upgrade() {
                whats_new(&a);
            }
        }
    });
    // 16 Dec 2026: the last start ended within a minute (crashmark.rs, counted once rec_core::wire took the lock,
    // which runs after this): ask at once - a version that dies before 30 s could otherwise never get its fix
    slint::Timer::single_shot(Duration::from_secs(2), {
        let w = w.clone();
        move || {
            if crate::crashmark::unfinished() > 0 {
                if let Some(a) = w.upgrade() {
                    check_updates(&a, false);
                }
            }
        }
    });
    slint::Timer::single_shot(Duration::from_secs(30), {
        let w = w.clone();
        move || {
            if crate::crashmark::unfinished() > 0 {
                return; // asked at 2 s
            }
            if let Some(a) = w.upgrade() {
                check_updates(&a, false);
            }
        }
    });
    // a minute in: this start went fine
    slint::Timer::single_shot(Duration::from_secs(60), crate::crashmark::start_done);
    // 13 Nov 2026: the 30 s check has no minutes measured yet, so a session shorter than the 2 h repeat
    // never sent its numbers; one more check after 10 minutes (report_on_quit covers the quit)
    slint::Timer::single_shot(Duration::from_secs(10 * 60), {
        let w = w.clone();
        move || {
            if let Some(a) = w.upgrade() {
                check_updates(&a, false);
            }
        }
    });
    let t = slint::Timer::default();
    t.start(slint::TimerMode::Repeated, Duration::from_secs(2 * 3600), move || {
        if let Some(a) = w.upgrade() {
            check_updates(&a, false);
        }
    });
    TIMERS.with(|x| x.borrow_mut().push(t));
}

/// Echo's updSoon - the window came to the front (main.rs, winit Focused): ask again when the last
/// check is more than 5 min old (people keep Echo in the tray for days). Never before the first check (30 s).
pub fn focused() {
    let due = UPD_LAST.with(|l| l.get().is_some_and(|t| t.elapsed() > Duration::from_secs(5 * 60)));
    if !due {
        return;
    }
    UPD_LAST.with(|l| l.set(Some(std::time::Instant::now())));
    // not inside winit's event handler
    slint::Timer::single_shot(Duration::from_millis(0), || {
        if let Some(a) = APP.with(|x| x.borrow().as_ref().and_then(|w| w.upgrade())) {
            check_updates(&a, false);
        }
    });
}

/// Settings > App Settings > About under "Echo X": (Echo's #updstate text, the button)
pub fn upd_state() -> (String, String) {
    let s = UPD_STATE.with(|s| s.borrow().clone());
    if version() == "0.1.0" && s.starts_with("This copy") {
        return (s, "Get Echo".into());
    }
    (if s.is_empty() { "Echo checks for updates by itself every few hours.".into() } else { s }, "Check for updates".into())
}

fn set_upd_state(s: impl Into<String>) {
    UPD_STATE.with(|x| *x.borrow_mut() = s.into());
    if let Some(r) = REFRESH.with(|x| x.borrow().clone()) {
        r();
    }
}

// ---------- tour ----------
pub fn start_tour(a: &AppWindow) {
    let has_clips = crate::LIB.with(|l| l.borrow().as_ref().is_some_and(|l| l.view_len() > 0));
    tour_go(a, if has_clips { 0 } else { 1 });
}

fn tour_go(a: &AppWindow, i: i32) {
    let t = a.global::<Tour>();
    if i < 0 || i as usize >= TOUR.len() {
        t.set_step(-1);
        return;
    }
    let (title, text, page) = TOUR[i as usize];
    if page == "library" && (a.get_view() != "library" || a.get_player_open()) {
        a.invoke_pick_filter("all".into());
    }
    if page == "settings" && a.get_view() != "settings" {
        a.invoke_page("Settings".into());
    }
    t.set_count(TOUR.len() as i32);
    t.set_title(title.into());
    t.set_text(text.into());
    t.set_step(i);
    let w = a.as_weak();
    slint::Timer::single_shot(Duration::from_millis(50), move || {
        if let Some(a) = w.upgrade() {
            a.invoke_focus_tour();
        }
    });
}

// ---------- microphones + mic test ----------
/// ((device name Echo stores in mic_device, label), the default device's name) - Echo's own list_mics
/// + mic_label (what its recorder opens), so the default row can say "Windows default (<device>)"; the old lists
/// below only when Echo's finds nothing
fn list_mics() -> (Vec<(String, String)>, String) {
    let (names, def) = echo_core::recorder::list_mics();
    if !names.is_empty() {
        return (names.iter().map(|n| (n.clone(), echo_core::recorder::mic_label(n))).collect(), def);
    }
    (list_mics_old(), def)
}
fn list_mics_old() -> Vec<(String, String)> {
    #[cfg(windows)]
    {
        // DirectShow's audio inputs have the same friendly names as WASAPI's ("Microphone (HyperX Cloud II)")
        let Some(ff) = crate::sheets::ffmpeg() else { return vec![] };
        let o = crate::edrender::hidden_cmd(&ff).args(["-hide_banner", "-list_devices", "true", "-f", "dshow", "-i", "dummy"]).output();
        let t = o.map(|o| String::from_utf8_lossy(&o.stderr).to_string()).unwrap_or_default();
        let mut v = vec![];
        for l in t.lines() {
            if l.contains("(audio)") {
                if let (Some(a), Some(b)) = (l.find('"'), l.rfind('"')) {
                    if b > a + 1 {
                        let n = l[a + 1..b].to_string();
                        v.push((n.clone(), n));
                    }
                }
            }
        }
        v
    }
    #[cfg(not(windows))]
    {
        // the sound server's microphones (pactl), monitors of speakers left out - like Echo's linux_sources
        let o = std::process::Command::new("pactl").env("LC_ALL", "C").args(["list", "sources"]).stderr(std::process::Stdio::null()).output();
        let t = o.map(|o| String::from_utf8_lossy(&o.stdout).to_string()).unwrap_or_default();
        let mut v = vec![];
        let (mut name, mut desc) = (String::new(), String::new());
        let flush = |name: &mut String, desc: &mut String, v: &mut Vec<(String, String)>| {
            if !name.is_empty() && !name.ends_with(".monitor") {
                v.push((name.clone(), if desc.is_empty() { name.clone() } else { desc.clone() }));
            }
            name.clear();
            desc.clear();
        };
        for l in t.lines() {
            let l2 = l.trim();
            if l.starts_with("Source #") {
                flush(&mut name, &mut desc, &mut v);
            } else if let Some(x) = l2.strip_prefix("Name:") {
                name = x.trim().to_string();
            } else if let Some(x) = l2.strip_prefix("Description:") {
                desc = x.trim().to_string();
            }
        }
        flush(&mut name, &mut desc, &mut v);
        v
    }
}

/// 3 s from the chosen mic (or the first / default one) -> loudest peak (ffmpeg volumedetect)
fn mic_test(a: &AppWindow, store: &Rc<RefCell<Store>>, r: &Refresh) {
    let Some(ff) = crate::sheets::ffmpeg() else {
        crate::toast(a, "The mic test needs ffmpeg (Echo downloads it - start Echo once)");
        return;
    };
    let (dev, mics, def) = {
        let st = store.borrow();
        (st.s("mic_device"), st.mics.clone(), st.mic_default.clone())
    };
    if store.borrow().mic_test == LISTENING {
        return; // already listening (a double click)
    }
    store.borrow_mut().mic_test = LISTENING.into();
    r();
    // 11 Nov 2026 (2.0.4 bug: "Listening…" never ended): the result goes to the UI thread with
    // invoke_from_event_loop; mic_record itself gives up after 10 s
    std::thread::spawn(move || {
        let res = mic_record(&ff, dev, mics, def);
        let _ = slint::invoke_from_event_loop(move || mic_done(res));
    });
}

const LISTENING: &str = "Listening… say something";

/// the mic test's answer on the UI thread
fn mic_done(res: Result<f64, String>) {
    let Some(store) = STORE.with(|s| s.borrow().clone()) else { return };
    store.borrow_mut().mic_test = match res {
        Ok(db) if db > -45.0 => format!("✓ Your mic works (loudest {db:.0} dB)."),
        // 11 Dec 2026 (ticket): not a sound at all while Discord heard the mic - Windows' generic sound driver; a new
        // driver fixed it
        Ok(db) if cfg!(windows) && db <= -90.0 => "× No sound at all from the mic. If Discord hears it, install the sound driver from your PC or motherboard maker.".to_string(),
        Ok(db) => format!("× Almost silent (loudest {db:.0} dB) - is the mic muted, or is it another device?"),
        Err(e) => format!("× Couldn't record from the mic: {}", e.chars().take(140).collect::<String>()),
    };
    if let Some(r) = REFRESH.with(|x| x.borrow().clone()) {
        r();
    }
}

/// worker: 3 s from the mic -> loudest peak in dB
fn mic_record(ff: &std::path::Path, dev: String, mics: Vec<(String, String)>, def: String) -> Result<f64, String> {
    #[cfg(windows)]
    let input: Vec<String> = {
        // DirectShow's names can be cut short (31 characters): the mic Echo uses, or the default one, matched
        // to DirectShow's list by its start
        let ds = list_mics_old();
        let want = if dev.is_empty() { def } else { dev };
        let d = ds
            .iter()
            .find(|m| m.0 == want)
            .or_else(|| ds.iter().find(|m| !want.is_empty() && want.starts_with(m.0.as_str())))
            .map(|m| m.0.clone())
            .or_else(|| ds.first().map(|m| m.0.clone()))
            .unwrap_or_else(|| mics.first().map(|m| m.0.clone()).unwrap_or_default());
        if d.is_empty() {
            return Err("No microphone found".to_string());
        }
        vec!["-f".into(), "dshow".into(), "-i".into(), format!("audio={d}")]
    };
    #[cfg(not(windows))]
    let input: Vec<String> = {
        let _ = (&mics, &def);
        vec!["-f".into(), "pulse".into(), "-i".into(), if dev.is_empty() { "default".into() } else { dev }]
    };
    // 11 Nov 2026: at most 10 s - a mic that opens but never sends sound kept ffmpeg (and "Listening…") going
    // forever, since "-t 3" counts recorded sound, not time
    let mut ch = crate::edrender::hidden_cmd(&ff)
        .args(["-hide_banner", "-nostats", "-nostdin"])
        .args(&input)
        .args(["-t", "3", "-af", "volumedetect", "-f", "null", "-"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| e.to_string())?;
    let reader = ch.stderr.take().map(|mut e| {
        std::thread::spawn(move || {
            let mut s = String::new();
            let _ = std::io::Read::read_to_string(&mut e, &mut s);
            s
        })
    });
    let t0 = std::time::Instant::now();
    let timed_out = loop {
        match ch.try_wait() {
            Ok(Some(_)) | Err(_) => break false,
            Ok(None) if t0.elapsed() > Duration::from_secs(10) => {
                let _ = ch.kill();
                let _ = ch.wait();
                break true;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(100)),
        }
    };
    let t = reader.and_then(|r| r.join().ok()).unwrap_or_default();
    if timed_out {
        return Err("the mic sent no sound for 10 s - is it plugged in and switched on?".to_string());
    }
    let max = t.lines().find_map(|l| l.split("max_volume:").nth(1)).and_then(|x| x.trim().trim_end_matches("dB").trim().parse::<f64>().ok());
    match max {
        Some(db) => Ok(db),
        None => Err(t.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("couldn't open the microphone").to_string()),
    }
}

// ---------- Echo Clip It test (Settings > Capture Hotkeys > Voice, 18 Dec 2026) ----------
const V_PREP: &str = "Preparing speech recognition (the first time it downloads ~45 MB)…";
const V_LISTEN: &str = "Listening… say \"Echo clip it\" or \"Echo clip that\"";

/// the "Test voice" button: prepares the model if needed, listens 5 s and shows what Echo heard - saves no clip.
/// Works with the mic muted or off in clips too: Echo Clip It listens to the raw mic with its own capture.
fn voice_test(store: &Rc<RefCell<Store>>, r: &Refresh) {
    let cur = store.borrow().voice_test.clone();
    if cur == V_PREP || cur == V_LISTEN {
        return; // already running (a double click)
    }
    store.borrow_mut().voice_test = V_PREP.into();
    r();
    let mic = store.borrow().s("mic_device");
    std::thread::spawn(move || {
        let res = voice_test_run(&mic);
        let _ = slint::invoke_from_event_loop(move || voice_done(res));
    });
}

/// worker: whisper + the model for the UI language (tiny.en-q8_0 for English, base-q8_0 for the other 20:
/// downloaded the first time), then up to 5 s to hear one phrase. `mic` is the microphone picked in Settings
/// ("" = system default), the same one the recorder would use.
fn voice_test_run(mic: &str) -> Result<String, String> {
    let lang = crate::i18n::current();
    echo_core::voicecmd::set_lang(&lang);
    if !echo_core::recorder::voice_ready(&lang) {
        echo_core::recorder::voice_prepare(&lang)?;
    }
    if !echo_core::voicecmd::test_start(5, mic) {
        return Err("speech recognition isn't ready".into());
    }
    let _ = slint::invoke_from_event_loop(voice_listening);
    let t0 = std::time::Instant::now();
    loop {
        std::thread::sleep(Duration::from_millis(60));
        if let Some(res) = echo_core::voicecmd::test_take() {
            return res;
        }
        if t0.elapsed() > Duration::from_secs(15) {
            echo_core::voicecmd::test_cancel();
            return Err("speech recognition took too long".into());
        }
    }
}

/// on the UI thread: the model is here, now listening
fn voice_listening() {
    let Some(store) = STORE.with(|s| s.borrow().clone()) else { return };
    store.borrow_mut().voice_test = V_LISTEN.into();
    if let Some(r) = REFRESH.with(|x| x.borrow().clone()) {
        r();
    }
}

/// the test's answer on the UI thread
fn voice_done(res: Result<String, String>) {
    let Some(store) = STORE.with(|s| s.borrow().clone()) else { return };
    let lang = crate::i18n::current();
    store.borrow_mut().voice_test = match res {
        Ok(text) if text.trim().is_empty() => "× Heard nothing - is the mic muted, or too quiet?".to_string(),
        Ok(text) if echo_core::voicecmd::is_clip_command(&text, &lang) => format!("✓ Heard \"{}\" - Echo Clip It works.", text.trim()),
        Ok(text) => format!("× Heard \"{}\" - not the command. Try \"Echo clip it\".", text.trim()),
        Err(e) => format!("× Couldn't test Echo Clip It: {}", e.chars().take(140).collect::<String>()),
    };
    if let Some(r) = REFRESH.with(|x| x.borrow().clone()) {
        r();
    }
}

// ---------- updates ----------
fn version() -> String {
    std::env::var("ECHO_FAKE_VERSION").unwrap_or_else(|_| crate::lib_set::app_version())
}

pub(crate) fn ver_gt(a: &str, b: &str) -> bool {
    ver_key(a) > ver_key(b)
}

/// 2.0.25 -> (2, 0, 25, MAX); a beta / dev build 2.0.25-dev.3 -> (2, 0, 25, 3): older than the Stable 2.0.25 it
/// leads up to (24 Nov 2026, ci/build.yml), newer than 2.0.24. Beta and dev share one count, so the label is ignored.
fn ver_key(s: &str) -> (u32, u32, u32, u32) {
    let s = s.trim().trim_start_matches('v');
    let s = s.split('+').next().unwrap_or("");
    let (core, pre) = s.split_once('-').map_or((s, None), |(c, p)| (c, Some(p)));
    let n: Vec<u32> = core.split('.').take(3).map(|x| x.parse().unwrap_or(0)).collect();
    let pre = pre.map_or(u32::MAX, |p| p.rsplit('.').next().and_then(|x| x.parse().ok()).unwrap_or(0));
    (n.first().copied().unwrap_or(0), n.get(1).copied().unwrap_or(0), n.get(2).copied().unwrap_or(0), pre)
}

/// Linux: Echo installed by a package manager (the AUR package puts it under /opt, owned by root). The package manager
/// updates it there; Echo can't and shouldn't replace its own program file. owner = the program folder's owner, me = mine.
fn managed(owner: Option<u32>, me: Option<u32>) -> bool {
    owner == Some(0) && me.is_some_and(|u| u != 0)
}

fn pkg_managed() -> bool {
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::MetadataExt;
        let owner = std::env::current_exe().ok().and_then(|p| p.parent().and_then(|d| std::fs::metadata(d).ok())).map(|m| m.uid());
        let me = std::fs::metadata("/proc/self").ok().map(|m| m.uid());
        !can_self_update() && !echo_core::linuxutil::in_flatpak() && managed(owner, me)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = managed;
        false
    }
}

#[cfg(test)]
mod managed_tests {
    use super::managed;
    #[test]
    fn root_owned_folder_is_the_package_managers() {
        assert!(managed(Some(0), Some(1000)));
        assert!(!managed(Some(1000), Some(1000)));
        assert!(!managed(Some(0), Some(0)));
        assert!(!managed(None, Some(1000)));
    }
}

#[cfg(test)]
mod ver_tests {
    use super::ver_gt;
    #[test]
    fn stable_and_test_builds_in_order() {
        assert!(ver_gt("2.0.25", "2.0.24"));
        assert!(ver_gt("2.0.25-dev.1", "2.0.24"));
        assert!(ver_gt("2.0.25", "2.0.25-dev.9"));
        assert!(ver_gt("2.0.25-beta.3", "2.0.25-dev.2"));
        assert!(ver_gt("2.0.26-dev.1", "2.0.25"));
        assert!(ver_gt("2.0.25-dev.1", "2.0.23"));
        assert!(ver_gt("2.0.24", "0.1.0"));
        assert!(!ver_gt("2.0.25-dev.1", "2.0.25"));
        assert!(!ver_gt("2.0.24", "2.0.24"));
        assert!(!ver_gt("2.0.25-dev.2", "2.0.25-dev.2"));
        assert!(!ver_gt("2.0.24", "2.0.25-dev.1"));
        // update_refuses_an_older_version (16 Dec 2026): what the automatic offer needs
        assert!(!ver_gt("2.0.50", "2.0.56") && !ver_gt("", "2.0.56") && !ver_gt("garbage", "2.0.56"));
    }
}

/// installed copy that can replace itself (Windows: next to uninstall.exe; Linux: the AppImage)
pub fn can_self_update() -> bool {
    // 16 Dec 2026: and only when this user may write the folder - a copy installed to C:\Program Files with admin
    // rights (or an AppImage in a root-owned folder) failed every update and was offered it again and again; it gets
    // "Download" like a copy that can't replace itself. Asked once per run.
    static OK: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *OK.get_or_init(|| {
        #[cfg(windows)]
        let dir = std::env::current_exe().ok().and_then(|p| p.parent().map(|d| d.to_path_buf())).filter(|d| d.join("uninstall.exe").exists());
        #[cfg(target_os = "linux")]
        let dir = crate::linux::own_appimage().and_then(|p| p.parent().map(|d| d.to_path_buf()));
        #[cfg(not(any(windows, target_os = "linux")))]
        let dir: Option<PathBuf> = None;
        let ok = dir.as_deref().is_some_and(writable);
        if dir.is_some() && !ok {
            crate::lib_net::log_line("update: Echo's folder can't be written by this user - updates come from the website");
        }
        ok
    })
}

/// can this user make (and delete) a file in `dir`?
fn writable(dir: &std::path::Path) -> bool {
    let f = dir.join(format!(".echo-write-test-{}", std::process::id()));
    let ok = std::fs::write(&f, b"").is_ok();
    let _ = std::fs::remove_file(&f);
    ok
}

/// Echo's linux_update_cmd (src-tauri main.rs) for the plain tar.gz build: a terminal one-liner that
/// downloads the newest tar.gz, swaps the Echo program next to this one, then restarts Echo. None on Windows, for the
/// AppImage and for Flatpak. ⚠ not run here (Windows PC)
fn linux_update_cmd() -> Option<String> {
    #[cfg(windows)]
    {
        None
    }
    #[cfg(not(windows))]
    {
        #[cfg(target_os = "linux")]
        let flatpak = echo_core::linuxutil::in_flatpak();
        #[cfg(not(target_os = "linux"))]
        let flatpak = false;
        if flatpak || can_self_update() || pkg_managed() {
            return None;
        }
        let exe = std::env::current_exe().ok()?;
        let dir = exe.parent()?.to_string_lossy().to_string();
        let name = exe.file_name()?.to_string_lossy().to_string();
        let q = |s: &str| format!("'{}'", s.replace('\'', "'\\''"));
        Some(format!(
            "d={}; t=$(mktemp -d) && curl -fsSL https://echoclip.link/download/linux-tar | tar -xz -C \"$t\" && cp \"$t/Echo-linux/Echo\" \"$d/.echo-new\" && chmod +x \"$d/.echo-new\" && mv -f \"$d/.echo-new\" \"$d/\"{} && rm -rf \"$t\" && {{ pkill -x {}; sleep 1; (nohup \"$d/\"{} >/dev/null 2>&1 &); echo 'Echo updated and restarted'; }}",
            q(&dir),
            q(&name),
            q(&name.chars().take(15).collect::<String>()),
            q(&name)
        ))
    }
}

/// the card's button: Echo's updCheck labels
fn install_label() -> &'static str {
    if can_self_update() {
        "Restart Echo"
    } else if pkg_managed() {
        "How to update"
    } else if linux_update_cmd().is_some() {
        "Copy update command"
    } else {
        "Download"
    }
}

fn wire_updates(app: &AppWindow) {
    let w = app.as_weak();
    app.global::<Upd>().on_clicked(move || {
        let Some(a) = w.upgrade() else { return };
        let u = a.global::<Upd>();
        if u.get_busy() {
            return;
        }
        if u.get_btn() == "Got it" {
            u.set_on(false);
            u.set_older_on(false);
        } else {
            install(&a);
        }
    });
    app.global::<Upd>().on_all_clicked(|| crate::open_url("https://echoclip.link/changelog"));
}

/// the card's earlier-updates list from /changes (newest first)
fn fill_older(a: &AppWindow, list: &[(String, String)], after: bool) {
    let u = a.global::<Upd>();
    let n = list.len();
    let s = if n > 1 { "s" } else { "" };
    u.set_more(match (n, after) {
        (0, _) => "".into(),
        (_, true) => format!("View {n} earlier update{s} you missed").into(),
        (_, false) => format!("+ {n} more update{s} included").into(),
    });
    let show: Vec<UpdOld> = list.iter().take(if n > 8 { 6 } else { 8 }).map(|(v, t)| UpdOld { v: v.into(), notes: t.into() }).collect();
    let rest = n - show.len();
    u.set_older(Rc::new(VecModel::from(show)).into());
    u.set_all(if rest > 0 { format!("+ {rest} older update{} on echoclip.link", if rest > 1 { "s" } else { "" }) } else { "All changes on echoclip.link".into() }.into());
}

fn changes_since(since: &str) -> Vec<(String, String)> {
    let v = crate::lib_net::ec_call("GET", &format!("/changes?since={since}"), "", None).unwrap_or_default();
    v["releases"].as_array().map(|a| a.iter().filter_map(|r| Some((r["version"].as_str()?.to_string(), r["notes"].as_str().unwrap_or("").to_string()))).collect()).unwrap_or_default()
}

/// "Updated to Echo X" once after an update (settings.json native_seen_version = the last version that ran).
/// like Echo's whatsNew the card shows at once - with the notes saved when the update was found
/// (native_ui.json "whatsnew", Echo's echo_whatsnew), else "Echo X is installed." - also offline; /changes then
/// fills in the notes and the updates skipped in between.
fn whats_new(a: &AppWindow) {
    let cur = version();
    if cur == "0.1.0" {
        return;
    }
    let Some(store) = STORE.with(|s| s.borrow().clone()) else { return };
    let seen = store.borrow().s("native_seen_version");
    let saved = crate::lib_fx::ui_get("whatsnew");
    let stored = if saved["v"].as_str() == Some(cur.as_str()) { saved["notes"].as_str().unwrap_or("").to_string() } else { String::new() };
    if seen == cur || (seen.is_empty() && saved.is_null()) || (!seen.is_empty() && !ver_gt(&cur, &seen)) {
        if seen != cur {
            let _ = store.borrow_mut().write(&[("native_seen_version", serde_json::json!(cur))]);
        }
        return;
    }
    let _ = store.borrow_mut().write(&[("native_seen_version", serde_json::json!(cur))]);
    crate::lib_fx::ui_set("whatsnew", serde_json::Value::Null);
    let u = a.global::<Upd>();
    u.set_title(format!("Updated to Echo {cur}").into());
    u.set_text(if stored.is_empty() { format!("Echo {cur} is installed.") } else { format!("What's new: {stored}") }.into());
    u.set_btn("Got it".into());
    u.set_primary(false);
    u.set_busy(false);
    u.set_more("".into());
    u.set_older_on(false);
    u.set_on(true);
    if seen.is_empty() {
        return;
    }
    let w = a.as_weak();
    crate::lib_net::bg(move || changes_since(&seen), move |list| {
        let Some(a) = w.upgrade() else { return };
        let u = a.global::<Upd>();
        // an update check took the card meanwhile
        if u.get_btn() != "Got it" {
            return;
        }
        let Some(top) = list.iter().find(|(v, _)| !ver_gt(v, &cur)).cloned() else { return };
        if !top.1.is_empty() {
            u.set_text(format!("What's new: {}", top.1).into());
        }
        let older: Vec<(String, String)> = list.into_iter().filter(|(v, _)| *v != top.0).collect();
        fill_older(&a, &older, true);
    });
}

/// 13 Nov 2026: the anonymous numbers normally ride along with the update check, so the minutes since
/// the last check were lost when Echo quit. Quitting sends them in one request (same fields as the check, 3 s at most,
/// the answer is ignored). Nothing when switched off or nothing was measured; dev builds (0.1.0) never report.
pub fn report_on_quit() {
    crate::crashmark::start_done(); // a quit on purpose isn't a start that went wrong
    let cur = version();
    if cur == "0.1.0" {
        return;
    }
    let q = crate::perf::query();
    if q.is_empty() {
        return;
    }
    let os = if cfg!(windows) { "windows" } else { "linux" };
    let url = format!("{}/update/{os}/x86_64/{cur}{q}", crate::lib_net::ec_api());
    // the install number too, or the server would count this request as another PC (pcid.rs)
    match crate::lib_net::request("GET", &url, crate::pcid::header(), None, 3) {
        Ok((code, _)) => echo_core::recorder::log_line(&format!("stats: sent on quit ({code})")),
        Err(e) => echo_core::recorder::log_line(&format!("stats: not sent on quit ({e})")),
    }
}

/// Settings > App Settings > Update channel (17 Nov 2026): ("stable" | "beta" | "dev", the dev code)
pub fn channel() -> (String, String) {
    let cfg = crate::library::echo_settings();
    let get = |k: &str| cfg.as_ref().and_then(|c| c.get(k)).and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
    let ch = match get("update_channel").as_str() {
        "beta" => "beta",
        "dev" => "dev",
        _ => "stable",
    };
    (ch.to_string(), get("channel_pass"))
}

/// what the channel row in Settings shows
pub fn channel_label(ch: &str) -> &'static str {
    match ch {
        "beta" => "Beta",
        "dev" => "Dev",
        _ => "Stable",
    }
}

/// the server said the Dev code is wrong and Echo moved itself to Stable (set off the window's thread, told on it)
static CH_RESET: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// a downloaded language pack is waiting to be shown (set off the window's thread)
static LANG_NEW: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// the update check said a newer pack exists ({"code", "version", "url"}): fetch it - never while a game runs (no
/// downloads then; the next check, a few hours later, tries again)
fn lang_pack(l: &serde_json::Value) {
    let code = l["code"].as_str().unwrap_or("");
    let version = l["version"].as_u64().unwrap_or(0);
    let path = l["url"].as_str().unwrap_or("");
    if code.is_empty() || version == 0 || !path.starts_with('/') || path.contains("..") {
        return;
    }
    if echo_core::recorder::detect_game().is_some() {
        crate::lib_net::log_line(&format!("language: pack {code} v{version} waits (a game is running)"));
        return;
    }
    let r = crate::lib_net::request("GET", &format!("{}{path}", crate::lib_net::ec_api()), vec![], None, 30)
        .and_then(|(c, body)| if c == 200 { crate::i18n::save_download(code, version, &body) } else { Err(format!("server answered {c}")) });
    match r {
        Ok(()) => {
            crate::lib_net::log_line(&format!("language: pack {code} v{version} downloaded"));
            LANG_NEW.store(true, std::sync::atomic::Ordering::Relaxed);
        }
        Err(e) => crate::lib_net::log_line(&format!("language: pack {code} v{version} not saved ({e})")),
    }
}

pub fn check_updates(a: &AppWindow, by_hand: bool) {
    let cur = version();
    if cur == "0.1.0" {
        // Echo's updManual: say it plainly, then the button takes you to the installer
        if by_hand {
            if upd_state().1 == "Get Echo" {
                crate::open_url("https://echoclip.link/download");
            } else {
                set_upd_state("This copy of Echo was built by hand and never updates itself. Install Echo from echoclip.link to get updates.");
            }
        }
        return;
    }
    if by_hand {
        if CHECKING.with(|c| c.replace(true)) {
            return;
        }
        set_upd_state("Checking…");
    }
    UPD_LAST.with(|l| l.set(Some(std::time::Instant::now())));
    let os = if cfg!(windows) { "windows" } else { "linux" };
    let w = a.as_weak();
    let cur2 = cur.clone();
    crate::lib_net::bg(
        move || -> Result<Option<(serde_json::Value, Vec<(String, String)>)>, String> {
            // + the anonymous memory / CPU averages since the last check + the PC's specs (perf.rs, specs.rs; "" when
            // switched off in Settings > About)
            let mut url = format!("{}/update/{os}/x86_64/{cur2}{}", crate::lib_net::ec_api(), crate::perf::query());
            // + "first=1" once per install for the server's all-time installs count (no ID, just one anonymous +1 like the
            // daily check-in, so not tied to the perf switch); the marker file is only written once the server answered
            let counted = echo_core::recorder::app_dir_pub().join("install-counted");
            let first = !counted.exists();
            if first {
                url.push_str(if url.contains('?') { "&first=1" } else { "?first=1" });
            }
            // update channels (17 Nov 2026): beta / dev ask for their builds; dev sends the tester code (the server
            // answers stable for a wrong code). Stable = no parameter = exactly the old request.
            let (ch, pass) = channel();
            // 10 Dec 2026: + the random install number while the anonymous numbers are on (pcid.rs)
            let mut headers = crate::pcid::header();
            if ch != "stable" {
                url.push_str(if url.contains('?') { "&ch=" } else { "?ch=" });
                url.push_str(&ch);
                if ch == "dev" {
                    headers.push(("x-echo-code".to_string(), pass));
                }
            }
            // live language packs (29 Nov 2026): the language in use + its pack version ride along; the server adds
            // "lang" to its answer only when it has a newer pack (no extra call otherwise)
            // "fl=1": the answer lists which games the server allows (auto-clips that wait for a game maker's OK)
            url.push_str(if url.contains('?') { "&fl=1" } else { "?fl=1" });
            // 7 Dec 2026: "cr=1" once after Echo crashed (crashmark.rs) - counted per version, no ID
            if crate::crashmark::take(crate::perf::enabled()) {
                url.push_str("&cr=1");
            }
            let lang = crate::i18n::current();
            if lang != "en" {
                url.push_str(if url.contains('?') { "&" } else { "?" });
                url.push_str(&format!("lang={lang}&lv={}", crate::i18n::pack_version(&lang)));
            }
            let (code, body) = crate::lib_net::request("GET", &url, headers, None, 30)?;
            if first && (code == 200 || code == 204) {
                let _ = std::fs::write(&counted, b"1");
            }
            if code == 204 || body.trim().is_empty() {
                return Ok(None);
            }
            if code >= 300 {
                return Err(format!("update server answered {code}"));
            }
            let v: serde_json::Value = serde_json::from_str(&body).map_err(|e| e.to_string())?;
            if let Some(l) = v.get("lang") {
                lang_pack(l);
            }
            if let Some(f) = v.get("flags").and_then(|x| x.as_array()) {
                crate::autoclip::set_flags(f.iter().filter_map(|x| x.as_str().map(String::from)).collect());
            }
            // 8 Dec 2026: the Dev code isn't right (any more) - the admin page changed it. The server already answered
            // for Stable; Echo moves itself there too, so Settings says Stable and it stops sending the old code
            if v.get("channel_reset").and_then(|x| x.as_str()) == Some("stable") && channel().0 == "dev" {
                match crate::settings::Store::load().write(&[("update_channel", serde_json::json!("")), ("channel_pass", serde_json::json!(""))]) {
                    Ok(()) => {
                        crate::lib_net::log_line("update: the dev code isn't valid any more - back on Stable");
                        CH_RESET.store(true, std::sync::atomic::Ordering::Relaxed);
                    }
                    Err(e) => crate::lib_net::log_line(&format!("update: the dev code isn't valid, couldn't switch to Stable ({e})")),
                }
            }
            // only a language pack, no new Echo
            if v.get("version").and_then(|x| x.as_str()).unwrap_or("").is_empty() {
                return Ok(None);
            }
            let list = changes_since(&cur2);
            Ok(Some((v, list)))
        },
        move |r| {
            if by_hand {
                CHECKING.with(|c| c.set(false));
            }
            let Some(a) = w.upgrade() else { return };
            // a newer language pack came: show it right away
            if LANG_NEW.swap(false, std::sync::atomic::Ordering::Relaxed) {
                crate::i18n::apply(&a, &crate::i18n::saved_lang());
            }
            if CH_RESET.swap(false, std::sync::atomic::Ordering::Relaxed) {
                crate::toast(&a, "Your Dev code has changed, so Echo is back on Stable. Ask the developer for the new code to get dev builds again");
                crate::lib_set::refresh_page();
            }
            match r {
                Ok(None) => {
                    crate::lib_net::log_line(&format!("update: up to date ({cur})"));
                    crate::autoupd::none();
                    offer_gone(&a);
                    if by_hand {
                        set_upd_state("You have the newest version.");
                    }
                }
                Err(e) => {
                    crate::lib_net::log_line(&format!("update: check failed: {e}"));
                    // a click on "Restart Echo" goes on with the offer it has (an offline check takes nothing back)
                    if INSTALL_AFTER.with(|c| c.replace(false)) {
                        install_now(&a);
                        return;
                    }
                    if by_hand {
                        set_upd_state(format!("Couldn't check: {e}"));
                    } else {
                        // offline at start (right after boot / sleep) waited 4 h for the next check: try again in
                        // 15 min (one chain; it ends at the first answer)
                        let w = a.as_weak();
                        slint::Timer::single_shot(Duration::from_secs(15 * 60), move || {
                            if let Some(a) = w.upgrade() {
                                check_updates(&a, false);
                            }
                        });
                    }
                }
                // 16 Dec 2026 (bug hunt A16): only a newer version is offered by itself - a broken or taken-over server
                // could name a signed old build (the list of older versions stays a choice you make)
                // (2.0.72 was an internal build before 2.0.0: older, as the server counts it)
                Ok(Some((v, _))) if !ver_gt(v["version"].as_str().unwrap_or(""), if cur == "2.0.72" { "1.99.0" } else { &cur }) => {
                    crate::lib_net::log_line(&format!("update: the server offered {} - not newer than {cur}, ignored", v["version"].as_str().unwrap_or("?")));
                    crate::autoupd::none();
                    offer_gone(&a);
                    if by_hand {
                        set_upd_state("You have the newest version.");
                    }
                }
                Ok(Some((v, list))) => {
                    let ver = v["version"].as_str().unwrap_or("").to_string();
                    let notes = v["notes"].as_str().unwrap_or("").to_string();
                    crate::lib_net::log_line(&format!("update: {ver} available (this is {cur})"));
                    PENDING.with(|p| {
                        *p.borrow_mut() = Some(Update { version: ver.clone(), url: v["url"].as_str().unwrap_or("").into(), signature: v["signature"].as_str().unwrap_or("").into() })
                    });
                    crate::autoupd::found(&ver, v["pub_date"].as_str().unwrap_or(""));
                    // remembered for "What's new" after the restart, also when /changes can't be reached then
                    crate::lib_fx::ui_set("whatsnew", serde_json::json!({ "v": ver, "notes": notes }));
                    let u = a.global::<Upd>();
                    // a download / install already running keeps its "Updating…" button
                    if !u.get_busy() {
                        u.set_title("Update ready".into());
                        u.set_text(if notes.is_empty() { format!("Echo {ver} is here (you have {cur}).") } else { format!("Echo {ver} is here (you have {cur}). What's new: {notes}") }.into());
                        u.set_btn(install_label().into());
                        u.set_primary(true);
                        let older: Vec<(String, String)> = list.into_iter().filter(|(v, _)| *v != ver).collect();
                        fill_older(&a, &older, false);
                        u.set_on(true);
                    }
                    if by_hand {
                        set_upd_state(format!("Echo {ver} is ready - click \"{}\" on the left.", install_label()));
                    }
                    // Echo hidden in the tray never shows the card: the tray menu offers it too
                    if can_self_update() {
                        crate::tray::update_ready(&ver);
                    }
                    if INSTALL_AFTER.with(|c| c.replace(false)) {
                        install_now(&a);
                    } else if crate::crashmark::unfinished() >= 2
                        && can_self_update()
                        && !pkg_managed()
                        && !a.global::<Upd>().get_busy()
                        && !CRASH_INSTALL.with(|c| c.replace(true))
                    {
                        // 16 Dec 2026: two starts in a row ended within a minute - this version may never stay up long
                        // enough for a click, so the newer one installs now (this answer is fresh: no second check)
                        crate::lib_net::log_line(&format!("update: the last starts ended within a minute - installing {ver} now"));
                        RETRIED.with(|c| c.set(false));
                        install_now(&a);
                    }
                }
            }
        },
    );
}

/// AppImage update - the new file over the running AppImage ($APPIMAGE), on a worker. Ok = the
/// AppImage to start. ⚠ Linux only, not compiled on the PC it was written on.
#[cfg(not(windows))]
fn swap_appimage(f: &std::path::Path) -> Result<PathBuf, String> {
    let msg = || "The update couldn't be installed - download Echo from echoclip.link".to_string();
    let target = crate::linux::own_appimage().ok_or_else(msg)?;
    let tmp = target.with_extension("new");
    let copied = std::fs::copy(f, &tmp).is_ok() && {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755)).is_ok()
    };
    if !copied {
        let _ = std::fs::remove_file(&tmp);
        return Err(msg());
    }
    // 16 Dec 2026: the new version starts here before it replaces the working one (linux::selftest)
    if !crate::linux::selftest(&tmp) {
        let _ = std::fs::remove_file(&tmp);
        return Err("The update doesn't start on this PC - Echo stays on this version. Download Echo from echoclip.link".into());
    }
    // written to the disk before the swap: a power cut right after can't leave an empty Echo
    if let Ok(fh) = std::fs::File::open(&tmp) {
        let _ = fh.sync_all();
    }
    if std::fs::rename(&tmp, &target).is_err() {
        let _ = std::fs::remove_file(&tmp);
        return Err(msg());
    }
    if let Some(d) = target.parent().and_then(|d| std::fs::File::open(d).ok()) {
        let _ = d.sync_all();
    }
    Ok(target)
}

/// minisign check of the downloaded file against Echo's updater key (Tauri's .sig = base64 of the .minisig text)
fn verify(file: &std::path::Path, sig_b64: &str) -> Result<(), String> {
    use base64::Engine;
    let b64 = base64::engine::general_purpose::STANDARD;
    let pk_txt = String::from_utf8(b64.decode(UPDATER_PUBKEY).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
    let pk = minisign_verify::PublicKey::decode(&pk_txt).map_err(|e| e.to_string())?;
    let sig_txt = String::from_utf8(b64.decode(sig_b64.trim()).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
    let sig = minisign_verify::Signature::decode(&sig_txt).map_err(|e| e.to_string())?;
    let data = std::fs::read(file).map_err(|e| e.to_string())?;
    pk.verify(&data, &sig, false).map_err(|e| e.to_string())
}

/// Download the update and check its signature; on Linux the new AppImage is in place afterwards. (a worker)
pub fn fetch(u: &Update) -> Result<PathBuf, String> {
    let name = u.url.rsplit('/').next().unwrap_or("echo-update").split('?').next().unwrap_or("echo-update").to_string();
    let f = std::env::temp_dir().join(format!("echo-update-{}-{name}", u.version));
    crate::lib_net::download(&u.url, &f)?;
    if let Err(e) = verify(&f, &u.signature) {
        let _ = std::fs::remove_file(&f);
        crate::lib_net::log_line(&format!("update: signature check failed: {e}"));
        return Err("The update's signature didn't match - not installed".into());
    }
    // the AppImage swap (a ~100 MB copy) runs here on the worker, not in the done step
    #[cfg(not(windows))]
    let f = {
        let new = swap_appimage(&f);
        let _ = std::fs::remove_file(&f);
        new?
    };
    Ok(f)
}

/// Downloads of earlier updates (over 100 MB each, and /tmp is memory on many Linux PCs). One still in use stays.
pub fn clear_old_downloads() {
    let Ok(rd) = std::fs::read_dir(std::env::temp_dir()) else { return };
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().to_string();
        let old = e.metadata().and_then(|m| m.modified()).is_ok_and(|t| t.elapsed().is_ok_and(|d| d.as_secs() > 600));
        if name.starts_with("echo-update-") && old && std::fs::remove_file(e.path()).is_ok() {
            crate::lib_net::log_line(&format!("update: removed the old download {name}"));
        }
    }
}

/// Start the downloaded update. `quiet` = nobody clicked: no installer window; Echo stays until the installer closes it, so
/// an installer that can't start leaves a running Echo behind. False = it couldn't start.
pub fn run_update(f: &std::path::Path, quiet: bool) -> bool {
    crate::lib_net::log_line(&format!("update: installing {}", f.display()));
    crate::crashmark::start_done(); // the update ends this start on purpose
    #[cfg(windows)]
    {
        // the NSIS installer like Tauri's passive mode: progress only, reopens Echo when done; silent when quiet
        // /UPDATE like Tauri's updater: shortcuts the person deleted aren't made again
        if std::process::Command::new(f).args([if quiet { "/S" } else { "/P" }, "/R", "/UPDATE"]).spawn().is_err() {
            return false;
        }
        if !quiet {
            let _ = slint::quit_event_loop();
            std::process::exit(0);
        }
        true
    }
    #[cfg(not(windows))]
    {
        let _ = quiet;
        // AppImage: the file was swapped on the worker (swap_appimage): start the new one
        // 12 Nov 2026: else the new Echo keeps the old AppImage runtime alive (linux.rs)
        // 16 Dec 2026: the new Echo waits for this one, and outlives it under systemd (linux::spawn_new_echo; that also
        // keeps the 12 Nov no_inherit_fds)
        #[cfg(target_os = "linux")]
        let started = crate::linux::spawn_new_echo(f, &crate::adminrun::restart_args(&[], std::process::id()));
        #[cfg(not(target_os = "linux"))]
        let started = std::process::Command::new(f).spawn().is_ok();
        if started {
            let _ = slint::quit_event_loop();
            std::process::exit(0);
        }
        false
    }
}

/// 16 Dec 2026: the server took the offer back (a paused or held release: 204) or has nothing newer - the card, the
/// tray item and the stored offer go, so a click later can't install it anyway. A download already running stays.
fn offer_gone(a: &AppWindow) {
    let had = PENDING.with(|p| p.borrow_mut().take()).is_some();
    let u = a.global::<Upd>();
    if INSTALL_AFTER.with(|c| c.replace(false)) {
        u.set_busy(false);
        u.set_on(false);
        crate::toast(a, crate::i18n::tr("That update was taken back - Echo stays on this version for now"));
    } else if had && !u.get_busy() && u.get_title().as_str() == "Update ready" {
        u.set_on(false);
    }
    if had {
        crate::tray::update_gone();
    }
}

pub fn install(a: &AppWindow) {
    let Some(u) = PENDING.with(|p| p.borrow().clone()) else {
        check_updates(a, true);
        return;
    };
    if pkg_managed() {
        crate::toast(a, crate::i18n::tr("Echo came from your package manager. Update it there, for example with yay -Syu."));
        return;
    }
    if !can_self_update() || u.url.is_empty() {
        // Echo's update_install for the Linux tar.gz build: the command goes on the clipboard
        if let Some(cmd) = linux_update_cmd() {
            match crate::lib_net::copy_text(&cmd) {
                Ok(_) => crate::toast(a, "Update command copied - paste it in a terminal and press Enter. Echo restarts by itself."),
                Err(e) => crate::toast(a, e),
            }
            return;
        }
        crate::open_url("https://echoclip.link/download");
        return;
    }
    // Echo's updInstall - "Updating…" (no second click), "Try again" when it fails
    let card = a.global::<Upd>();
    if card.get_busy() {
        return;
    }
    card.set_busy(true);
    card.set_btn("Updating…".into());
    // asks the server first (above): install_now runs from its answer
    RETRIED.with(|c| c.set(false));
    INSTALL_AFTER.with(|c| c.set(true));
    check_updates(a, false);
}

/// The download + install of the offer the server just confirmed (install, after its fresh check).
fn install_now(a: &AppWindow) {
    let Some(u) = PENDING.with(|p| p.borrow().clone()) else {
        a.global::<Upd>().set_busy(false);
        return;
    };
    let card = a.global::<Upd>();
    card.set_busy(true);
    card.set_btn("Updating…".into());
    let failed = |a: &AppWindow, e: String| {
        let card = a.global::<Upd>();
        card.set_busy(false);
        card.set_btn("Try again".into());
        crate::toast(a, e);
    };
    let id = crate::prog_box(&format!("Downloading Echo {}…", u.version));
    crate::prog_set(id, None, None, Some(-1.0));
    let w = a.as_weak();
    crate::lib_net::bg(
        move || fetch(&u),
        move |r| {
            let Some(a) = w.upgrade() else { return };
            crate::prog_done(id, 400);
            match r {
                // the file may have changed under the offer (a publish in between): ask once more, then say it
                Err(e) if !RETRIED.with(|c| c.replace(true)) => {
                    crate::lib_net::log_line(&format!("update: {e} - asking the server again"));
                    INSTALL_AFTER.with(|c| c.set(true));
                    check_updates(&a, false);
                }
                Err(e) => failed(&a, e),
                Ok(f) => {
                    if !run_update(&f, false) {
                        failed(&a, "The update couldn't be installed - download Echo from echoclip.link".into());
                    }
                }
            }
        },
    );
}
