//! Replay-buffer recorder.
//! Video (mode "gpu"): own zero-copy pipeline in gpucap.rs -> H.264 over a named pipe.
//! Video (mode "cpu..."): the same capture, shrunk + converted on the graphics card, read back -> an encoder in ffmpeg
//! (else ffmpeg ddagrab -> hwdownload). The backups, when the zero-copy encoder doesn't start.
//! Audio: WASAPI loopback (+ optional mic) via cpal -> mixed, paced PCM into ffmpeg stdin -> AAC.
//! Output: rolling 2s mpegts segments (video + raw s302m audio); save = concat last N seconds, video copied,
//! audio encoded to AAC.

use crate::settings::Settings;
// smaller Echo Cloud copies, no duplicate uploads, share-only uploads, reads for the server
#[path = "cloudsave.rs"]
mod cloudsave;
#[path = "copyonce.rs"]
mod copyonce; // one Echo Cloud copy of a clip at a time
#[path = "statelock.rs"]
mod statelock; // cloud.json / links.json: one change at a time
#[path = "recorder/wholefile.rs"]
mod wholefile; // lists saved through a whole new file, downloads that broke off not kept
use wholefile::{download, download_checked, write_patient};
#[path = "recorder/upcancel.rs"]
mod upcancel; // Cancel stops the upload of the clip it was pressed for
pub use upcancel::{cancel_upload, clear_cancel, take_cancel, up_cancelled, LINK_REL};
use upcancel::cancel_for;
// Echo Cloud uploads in parts, while the copy is being made
#[path = "partup.rs"]
mod partup;
// imports, GIFs, combining, filmstrips, screenshots, track levels, fps stats
#[path = "recorder/media.rs"]
mod media;
pub use media::*;
// auto captions (whisper)
#[path = "recorder/captions.rs"]
mod captions;
pub use captions::*;
// smaller copies: fit for Discord, AV1 shrink, H.264 copies
#[path = "recorder/shrink.rs"]
mod shrink;
pub use shrink::*;
// Echo Cloud account: server calls, keys, plan, profile, file list
#[path = "recorder/echocloud.rs"]
mod echocloud;
pub use echocloud::*;
// the automatic deletes: a clip's age, keeping a removed clip off the cloud downloads
#[path = "recorder/autodel.rs"]
mod autodel;
pub use autodel::came_in; // the app's "Clean up now" goes by it too
// uploads and share links
#[path = "recorder/shares.rs"]
mod shares;
pub use shares::*;
// share links back from the account after signing in again
#[path = "recorder/linkback.rs"]
mod linkback;
// the user's own clouds through rclone: accounts, library, downloads, streaming, sync
#[path = "recorder/clouds.rs"]
mod clouds;
pub use clouds::*;
// saving a clip: joining the buffer's parts and sound tracks
#[path = "recorder/save.rs"]
mod save;
pub use save::*;
// recording the replay buffer: start / stop, video input, health, self-test
#[path = "recorder/capture.rs"]
mod capture;
pub use capture::*;
// the sound: microphones, desktop sound, per-app tracks, call detection, the mixer and the audio thread
#[path = "recorder/audio.rs"]
mod audio;
pub use audio::*;
#[path = "recorder/outdev.rs"] mod outdev; pub use outdev::list_outputs; // the output devices desktop sound and voice chat come from (GitHub #6)
#[path = "recorder/sounddrop.rs"] mod sounddrop; // sound ffmpeg didn't read: dropped after 8 s, then a restart
#[path = "recorder/leftovers.rs"] mod leftovers; use leftovers::kill_leftovers; // helpers a crashed Echo left running
#[path = "recorder/appmarks.rs"] mod appmarks; // where each app track plays (on the recorded device or another)
#[path = "recorder/gamevoice.rs"] mod gamevoice; pub use gamevoice::GAME_DESKTOP_OFF; // a game's own voice chat on the voice device: the mix takes the game from desktop
#[path = "recorder/micwatch.rs"] mod micwatch; pub use micwatch::MIC_VOICE_OFF; // a mic that only gives zeros: compared with a voice-call stream
// game detection: the game in front, game names, the remembered games and their icons
#[path = "recorder/games.rs"]
mod games;
pub use games::*;
// games added by hand (Settings > Games > Add a game) and the open programs to pick one from
#[path = "recorder/mygames.rs"]
mod mygames;
pub use mygames::{open_programs, program_key, Program};
#[path = "recorder/myapps.rs"] mod myapps; pub use myapps::apps_playing; // apps put on a sound track by hand (Settings > Audio)
// the Record while it runs (video aside, sound encoded as it goes), saving it, and saving one cut off by a crash
#[path = "recorder/recfeed.rs"]
mod recfeed;
#[path = "recorder/av1mend.rs"]
mod av1mend;
// the names a clip gives its sound tracks (Mix, Desktop, Mic, Game, Voice chat, Browser, Music)
#[path = "recorder/tracknames.rs"]
mod tracknames;
use tracknames::track_tags;
// an MP4's video codec read from its headers (no ffprobe), e.g. "is this clip AV1 already?"
#[path = "recorder/mp4box.rs"]
mod mp4box;
pub use mp4box::av1_from_header;
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use serde::{Deserialize, Serialize};
use std::{
    collections::VecDeque,
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Child, ChildStdin, Command, Stdio},
    sync::{
        atomic::{AtomicBool, AtomicU32, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant, SystemTime},
};

const SEG: u32 = 2; // seconds per segment
/// sub-folders of the clips folder that are not clip folders
const RESERVED_DIRS: [&str; 4] = ["Screenshots", "GIFs", "Audio", "Discord"];

/// "FiveM / Staff evidence\\" -> "FiveM/Staff evidence": safe folder path, "/" between levels.
fn clean_folder(s: &str) -> String {
    s.split(['/', '\\'])
        .map(|p| p.trim().chars().filter(|c| !r#":*?"<>|"#.contains(*c)).collect::<String>().trim().trim_end_matches('.').trim().to_string())
        .filter(|p| !p.is_empty())
        .collect::<Vec<_>>().join("/")
}

/// Hidden or one of Echo's own folders at the top level.
fn folder_reserved(rel: &str) -> bool {
    rel.split('/').any(|p| p.starts_with('.'))
        || rel.split('/').next().is_some_and(|f| RESERVED_DIRS.iter().any(|r| r.eq_ignore_ascii_case(f)))
}

/// 18 Nov 2026: the recorder's last-resort mode (Windows): ffmpeg's software H.264 encoder, used only when every
/// graphics-card encoder failed. rec_core.rs warns about it; specs.rs reports it as "(CPU copy)".
pub const SOFTWARE_MODE: &str = "cpu-x264";

/// What the software encoder records with: 720p, 30 FPS and 8 Mbps at most.
pub fn software_settings(cfg: &Settings) -> Settings {
    let mut c = cfg.clone();
    c.fps = c.fps.min(30);
    if c.resolution.parse::<u32>().map_or(true, |h| h > 720) {
        c.resolution = "720".into();
    }
    c.bitrate_mbps = c.bitrate_mbps.min(8);
    c
}

/// 21 Nov 2026 (anonymous performance numbers, prototype-native perf.rs): who uses the CPU. Process ids of the
/// recorder's own helper processes [ffmpeg, gpu-screen-recorder] (0 = none) - any other child process of Echo is a
/// job (clip save, upload copy, thumbnails...). OS thread ids of the recorder's busy threads inside Echo's process
/// [capture + hardware encoder (Windows zero-copy), audio mixer] - the rest of Echo's own CPU is the window, the
/// player and the graphics driver's / encoder's own threads.
pub static PERF_PIDS: [AtomicU32; 2] = [AtomicU32::new(0), AtomicU32::new(0)];
pub static PERF_TIDS: [AtomicU32; 2] = [AtomicU32::new(0), AtomicU32::new(0)];
/// When the picture's first packet went to ffmpeg (Windows, picture over a pipe). ffmpeg starts each input's clock at
/// its own first packet, so the sound counts from this same moment (recorder/audio.rs).
pub static FIRST_PICTURE: Mutex<Option<Instant>> = Mutex::new(None);

/// the calling thread's OS id (Windows thread id / Linux tid), for PERF_TIDS; 0 if unknown
pub fn os_thread_id() -> u32 {
    #[cfg(windows)]
    {
        unsafe { windows::Win32::System::Threading::GetCurrentThreadId() } // SAFETY: GetCurrentThreadId takes nothing.
    }
    #[cfg(not(windows))]
    {
        // "/proc/thread-self" -> "<pid>/task/<tid>"
        fs::read_link("/proc/thread-self").ok().and_then(|p| p.file_name().and_then(|f| f.to_str()).and_then(|s| s.parse().ok())).unwrap_or(0)
    }
}

pub struct Recorder {
    child: Mutex<Option<Child>>,
    audio_stop: Mutex<Arc<AtomicBool>>,
    cfg: Mutex<Settings>,
    /// live volumes (f32 bits): desktop, mic
    volumes: Arc<[AtomicU32; 2]>,
    pub buf_dir: PathBuf,
    pub mode: Mutex<String>,
    /// one save at a time (they share the buffer and can be 500 MB of reading)
    save_lock: Mutex<()>,
    /// start() and stop() never overlap (a settings restart during start-up used to run two recorders)
    life: Mutex<()>,
    /// recorder stopped because the PC is idle (resumes on input)
    pub idle_paused: AtomicBool,
    /// game window to record when Settings > Video > "Game window only" is on (0 = whole monitor)
    pub window: std::sync::atomic::AtomicIsize,
    /// why the buffer is paused: "" running, "idle", "game" (game set to not record), "nogame"
    pub pause_reason: Mutex<String>,
    /// long (full-session) recording in progress
    session: Mutex<Option<Session>>,
    /// cloud: local "rclone serve http" for streaming cloud-only clips (port)
    cloud_serve: Mutex<Option<(Child, u16)>>,
    /// cloud: what the background sync is doing right now ("" = idle)
    pub cloud_busy: Mutex<String>,
    cloud_lock: Mutex<()>,
    /// last game the watch loop saw in front (name, when) - used when the hotkey is pressed outside the game
    pub last_game: Mutex<Option<(String, Instant)>>,
}

struct Session {
    dir: PathBuf,
    started: Instant,
    /// lost_total() when it started (None = this capture way has no counter)
    lost0: Option<u64>,
    fps: u64,
    stop: Arc<AtomicBool>,
    worker: Option<std::thread::JoinHandle<()>>,
    /// bookmark key presses and auto-clip marks (unix seconds)
    marks: Vec<Bookmark>,
}

/// A mark on a clip or a long recording: a plain bookmark (`k` and `l` empty) or the kind of moment an auto-clip
/// marked (`k` = icon kind such as "death" / "headshot", `l` = its label).
#[derive(Clone, Debug, PartialEq)]
pub struct Bookmark {
    pub t: f64,
    pub k: String,
    pub l: String,
}

impl Bookmark {
    pub fn plain(t: f64) -> Bookmark {
        Bookmark { t, k: String::new(), l: String::new() }
    }
    pub fn typed(t: f64, k: &str, l: &str) -> Bookmark {
        Bookmark { t, k: k.into(), l: l.into() }
    }
    /// Rounded to `dec` decimals. A plain bookmark saves as a bare number (clips saved before typed marks still
    /// open); a typed one as {"t":18.39,"k":"death","l":"Death"} in the same list.
    fn value(&self, dec: i32) -> serde_json::Value {
        let p = 10f64.powi(dec);
        let t = (self.t * p).round() / p;
        if self.k.is_empty() {
            serde_json::Number::from_f64(t).map_or(serde_json::Value::Null, serde_json::Value::Number)
        } else {
            serde_json::json!({ "t": t, "k": self.k, "l": self.l })
        }
    }
    fn from_value(v: &serde_json::Value) -> Option<Bookmark> {
        match v {
            serde_json::Value::Number(n) => Some(Bookmark::plain(n.as_f64()?)),
            serde_json::Value::Object(o) => {
                let t = o.get("t")?.as_f64()?;
                let k = o.get("k").and_then(|x| x.as_str()).unwrap_or("");
                let l = o.get("l").and_then(|x| x.as_str()).unwrap_or("");
                Some(if k.is_empty() { Bookmark::plain(t) } else { Bookmark::typed(t, k, l) })
            }
            _ => None,
        }
    }
    /// The list saved in <thumbs>/<stem>.marks.json.
    pub fn parse_list(json: &str) -> Vec<Bookmark> {
        serde_json::from_str::<serde_json::Value>(json)
            .ok()
            .and_then(|v| v.as_array().cloned())
            .map(|a| a.iter().filter_map(Bookmark::from_value).collect())
            .unwrap_or_default()
    }
    pub fn list_json(marks: &[Bookmark]) -> String {
        serde_json::Value::Array(marks.iter().map(|m| m.value(2)).collect()).to_string()
    }
    /// One line of a long recording's marks.txt: plain = 18.390, typed = JSON {"t":18.39,"k":...,"l":...}.
    pub fn to_line(&self) -> String {
        if self.k.is_empty() {
            format!("{:.3}", self.t)
        } else {
            self.value(3).to_string()
        }
    }
    pub fn from_line(line: &str) -> Option<Bookmark> {
        let line = line.trim();
        if line.is_empty() {
            return None;
        }
        if line.starts_with('{') {
            serde_json::from_str::<serde_json::Value>(line).ok().and_then(|v| Bookmark::from_value(&v))
        } else {
            line.replace(',', ".").parse::<f64>().ok().map(Bookmark::plain)
        }
    }
}

/// Where bookmark presses and auto-clip marks (unix seconds) land in a recording, in seconds from its start. `ends` =
/// when each of its pieces was finished. A hole between two pieces (the recorder was paused or restarted) isn't in the
/// video, so it doesn't count.
fn mark_times_of(ends: &[f64], marks: &[Bookmark]) -> Vec<Bookmark> {
    let seg = SEG as f64;
    let mut at = 0.0;
    let mut spans: Vec<(f64, f64, f64)> = Vec::new(); // from, to (unix), to (in the video)
    for (i, &end) in ends.iter().enumerate() {
        let gap = if i == 0 { seg } else { end - ends[i - 1] };
        let len = if gap <= 0.0 { 0.0 } else if gap > seg * 2.0 { seg } else { gap };
        at += len;
        spans.push((end - len, end, at));
    }
    let mut out: Vec<Bookmark> = marks.iter().filter_map(|m| {
        let t = m.t;
        let &(from, to, at) = spans.iter().find(|s| t <= s.1)?;
        if spans.first().is_some_and(|f| t < f.0) {
            return None;
        }
        // pressed in a hole: the first picture after it
        Some(Bookmark { t: ((at - (to - t.max(from))) * 100.0).round() / 100.0, k: m.k.clone(), l: m.l.clone() })
    }).collect();
    out.sort_by(|a, b| a.t.total_cmp(&b.t));
    out
}

#[derive(Serialize)]
pub struct GameInfo {
    pub name: String,
    /// path of the game's exe icon (PNG in the app folder; "" = none)
    pub icon: String,
    /// its change time (cache-buster for the window)
    pub icon_v: u64,
    /// false = only a folder you made (e.g. "Mixed") - shown in the sidebar, not in Settings > Games
    pub game: bool,
}

#[derive(Serialize)]
pub struct ClipInfo {
    pub path: String,
    pub name: String,
    /// sub-folder inside the clips folder ("" = top level)
    pub folder: String,
    pub size: u64,
    /// unix seconds
    pub modified: u64,
}

/// A share link Echo already made (.thumbs/links.json, by clip): "Copy share link" hands the same link out again
/// instead of making a new one (and re-making the share copy) every time.
#[derive(Serialize, Deserialize, Clone, Default)]
struct LinkEntry {
    url: String,
    /// Echo Cloud object the link points to ("Echo/…"); empty = another cloud's link
    #[serde(default)] key: String,
    #[serde(default)] days: u32,
    /// unix s, 0 = never
    #[serde(default)] expires: u64,
    /// watermark style at the time + clip size/time: when either changes the link is made again
    #[serde(default)] wm: String,
    #[serde(default)] sig: String,
    /// what the share page shows (sent again when only the lifetime changes)
    #[serde(default)] meta: serde_json::Value,
    /// the H.264 share copy in your own cloud this link plays (rclone path,
    /// "gdrive_1:Echo/.shared/<folder>/<name>.mp4") - deleted when the link ends
    #[serde(default)] own: String,
}

#[derive(Serialize, Deserialize, Clone, Default)]
#[serde(default)]
pub struct ClipMeta {
    pub tags: Vec<String>,
    pub note: String,
    /// words spoken in the clip (from auto captions), only filled for the library search
    #[serde(skip_serializing_if = "String::is_empty")]
    pub said: String,
}

#[derive(Serialize)]
pub struct Thumb {
    pub thumb: String,
    pub duration: f64,
}

/// Path inside a filtergraph option: forward slashes, escaped drive colon.
pub fn ff_path(p: &Path) -> String {
    // 16 Dec 2026: an apostrophe (C:\Users\O'Brien) ended the quote - every export with the watermark failed
    p.to_string_lossy().replace('\\', "/").replace(':', "\\:").replace('\'', r"'\\\''")
}

/// Feedback sounds, synthesised as a small WAV (no asset files needed).
#[derive(Clone, Copy)]
pub enum Sound {
    Saved,
    Failed,
    Mark,
    Shot,
    Stopped,
    /// a clip Echo saved by itself
    Auto,
}

pub fn sound_wav(kind: Sound, volume: f32) -> Vec<u8> {
    const RATE: u32 = 44100;
    // (frequency Hz, seconds, square-ish?)
    let notes: &[(f32, f32, bool)] = match kind {
        Sound::Saved => &[(880.0, 0.07, false), (1318.5, 0.13, false)],
        Sound::Failed => &[(311.0, 0.12, true), (220.0, 0.22, true)],
        Sound::Mark => &[(1318.5, 0.11, false)],
        Sound::Shot => &[(1046.5, 0.05, false), (1568.0, 0.09, false)],
        // low and short: heard many times in a game, and not the sound of your own key
        Sound::Auto => &[(523.3, 0.05, false), (392.0, 0.05, false), (784.0, 0.14, false)],
        Sound::Stopped => &[(659.3, 0.12, false), (523.3, 0.12, false), (392.0, 0.28, false)],
    };
    // quiet before and after: a sound device that was asleep swallows the first moment, and closing it the last
    let gap = |secs: f32| vec![0i16; (secs * RATE as f32) as usize];
    let mut pcm: Vec<i16> = gap(0.12);
    for &(f, secs, buzzy) in notes {
        let n = (secs * RATE as f32) as usize;
        for i in 0..n {
            let t = i as f32 / RATE as f32;
            let env = (t / 0.005).min(1.0) * (1.0 - i as f32 / n as f32).powf(1.6);
            let w = (t * f * std::f32::consts::TAU).sin();
            let w = if buzzy { (w * 3.0).tanh() * 0.6 } else { w };
            pcm.push((w * env * volume.clamp(0.0, 1.0) * 0.5 * i16::MAX as f32) as i16);
        }
    }
    pcm.extend(gap(0.2));
    let data_len = (pcm.len() * 2) as u32;
    let mut v = Vec::with_capacity(44 + data_len as usize);
    v.extend_from_slice(b"RIFF");
    v.extend_from_slice(&(36 + data_len).to_le_bytes());
    v.extend_from_slice(b"WAVEfmt ");
    v.extend_from_slice(&16u32.to_le_bytes());
    v.extend_from_slice(&1u16.to_le_bytes()); // PCM
    v.extend_from_slice(&1u16.to_le_bytes()); // mono
    v.extend_from_slice(&RATE.to_le_bytes());
    v.extend_from_slice(&(RATE * 2).to_le_bytes());
    v.extend_from_slice(&2u16.to_le_bytes());
    v.extend_from_slice(&16u16.to_le_bytes());
    v.extend_from_slice(b"data");
    v.extend_from_slice(&data_len.to_le_bytes());
    for s in pcm {
        v.extend_from_slice(&s.to_le_bytes());
    }
    v
}

/// Play a feedback sound on a background thread (if enabled in settings).
pub fn play_sound(kind: Sound, cfg: &Settings, force: bool) {
    let volume = if matches!(kind, Sound::Auto) { cfg.auto_volume } else { cfg.sound_volume };
    let (on, key) = match kind {
        Sound::Saved => (cfg.sound_on_save, "saved"),
        Sound::Failed => (cfg.sound_on_fail, "failed"),
        Sound::Mark => (cfg.sound_on_mark, "mark"),
        Sound::Shot => (cfg.sound_on_shot, "shot"),
        Sound::Stopped => (cfg.sound_on_stop, "stopped"),
        Sound::Auto => (cfg.auto_sound != "off", "auto"),
    };
    if !(force || on) || volume <= 0.0 {
        return;
    }
    // auto-clips can sound like a clip of your own
    let (kind, key) = if key == "auto" && cfg.auto_sound == "saved" { (Sound::Saved, "saved") } else { (kind, key) };
    let custom = cfg.sound_files.get(key).filter(|f| !f.is_empty() && Path::new(f).is_file()).cloned();
    let wav = sound_wav(kind, volume);
    std::thread::spawn(move || {
        #[cfg(windows)]
        match custom {
            Some(f) => crate::winutil::play_file(&f),
            None => crate::winutil::play_wav(&wav),
        }
        #[cfg(not(windows))]
        {
            let f = match custom {
                Some(f) => PathBuf::from(f),
                None => {
                    let f = std::env::temp_dir().join(format!("echo_sound_{}_{}.wav", std::process::id(), wav.len()));
                    if fs::write(&f, &wav).is_err() { return; }
                    f
                }
            };
            let ok = sys_cmd("pw-play").arg(&f).stderr(Stdio::null()).status().map_or(false, |s| s.success());
            if !ok { let _ = sys_cmd("paplay").arg(&f).stderr(Stdio::null()).status(); }
        }
    });
}

/// Longest stretch (seconds) between two keyframes in the clip's video, from packet flags (no decoding: fast).
/// 0 when it can't be read.
fn max_key_gap(clip: &str) -> f64 {
    let Ok(o) = hidden("ffprobe").args(["-v", "error", "-select_streams", "v:0", "-show_entries", "packet=pts_time,flags", "-of", "csv=p=0"])
        .arg(clip).stdin(Stdio::null()).stderr(Stdio::null()).output() else { return 0.0 };
    let (mut last, mut gap, mut end) = (None::<f64>, 0f64, 0f64);
    for l in String::from_utf8_lossy(&o.stdout).lines() {
        let mut it = l.split(',');
        let Some(t) = it.next().and_then(|x| x.trim().parse::<f64>().ok()) else { continue };
        end = end.max(t);
        if it.next().map_or(false, |f| f.starts_with('K')) {
            if let Some(p) = last { gap = gap.max(t - p); }
            last = Some(t);
        }
    }
    if let Some(p) = last { gap = gap.max(end - p); }
    gap
}

pub fn app_dir_pub() -> PathBuf { app_dir() }
fn app_dir() -> PathBuf {
    crate::settings::data_dir()
}

#[allow(dead_code)]
fn b64(data: &[u8]) -> String {
    const T: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut o = String::with_capacity(data.len() * 4 / 3 + 4);
    for c in data.chunks(3) {
        let n = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
        for i in 0..4 {
            o.push(if i <= c.len() { T[(n >> (18 - 6 * i) & 63) as usize] as char } else { '=' });
        }
    }
    o
}

/// Standard base64 -> bytes (None if malformed).
pub fn unb64(s: &str) -> Option<Vec<u8>> {
    let val = |c: u8| -> Option<u32> {
        Some(match c { b'A'..=b'Z' => c - b'A', b'a'..=b'z' => c - b'a' + 26, b'0'..=b'9' => c - b'0' + 52, b'+' | b'-' => 62, b'/' | b'_' => 63, _ => return None } as u32)
    };
    let s: Vec<u8> = s.bytes().filter(|c| !c.is_ascii_whitespace() && *c != b'=').collect();
    let mut out = Vec::with_capacity(s.len() * 3 / 4);
    for ch in s.chunks(4) {
        let mut n = 0u32;
        for (i, c) in ch.iter().enumerate() {
            n |= val(*c)? << (18 - 6 * i);
        }
        out.push((n >> 16) as u8);
        if ch.len() > 2 { out.push((n >> 8) as u8); }
        if ch.len() > 3 { out.push(n as u8); }
    }
    Some(out)
}

fn safe_name(s: &str) -> String {
    s.chars().map(|c| if c.is_alphanumeric() || c == '-' || c == '_' || c == '.' { c } else { '_' }).collect()
}

/// Tools shipped with the installer (Echo-Setup.exe puts ffmpeg / rclone in "tools" next to EchoClip.exe):
/// used first, so an installed Echo doesn't download and run programs by itself.
fn bundled(names: &[&str]) -> Option<PathBuf> {
    let dir = std::env::current_exe().ok()?.parent()?.join("tools");
    find_file(&dir, names)
}

fn find_file(dir: &Path, names: &[&str]) -> Option<PathBuf> {
    for e in fs::read_dir(dir).ok()?.flatten() {
        let p = e.path();
        if p.is_dir() {
            if let Some(f) = find_file(&p, names) {
                return Some(f);
            }
        } else if p.file_name().map_or(false, |n| names.iter().any(|x| n.eq_ignore_ascii_case(x))) {
            return Some(p);
        }
    }
    None
}

/// ffmpeg + ffprobe: use the ones on PATH; otherwise (no ffmpeg installed) the copy in %APPDATA%\Clipper\ffmpeg,
/// downloaded once. The folder is put in front of this process' PATH so every "ffmpeg"/"ffprobe" call finds it.
pub fn ensure_ffmpeg() {
    let has = |c: &str| hidden(c).arg("-version").stdout(Stdio::null()).stderr(Stdio::null()).status().map_or(false, |s| s.success());
    let dir = app_dir().join("ffmpeg");
    let use_dir = |d: &Path| {
        let old = std::env::var_os("PATH").unwrap_or_default();
        let mut parts = vec![d.to_path_buf()];
        parts.extend(std::env::split_paths(&old));
        if let Ok(p) = std::env::join_paths(parts) {
            std::env::set_var("PATH", p);
        }
    };
    let local = || find_file(&dir, &["ffmpeg.exe"]).filter(|f| f.with_file_name("ffprobe.exe").exists());
    if let Some(f) = bundled(&["ffmpeg.exe"]).filter(|f| f.with_file_name("ffprobe.exe").exists()).or_else(local) {
        if let Some(d) = f.parent() {
            use_dir(d);
        }
        return;
    }
    if has("ffmpeg") && has("ffprobe") {
        return;
    }
    log_line("ffmpeg: not installed - downloading it once (~100 MB)");
    let _ = fs::create_dir_all(&dir);
    let zip = dir.join("ffmpeg.zip");
    let mut res = Err(String::new());
    // one pinned build, checked by fingerprint (the floating "release-essentials" link can't be checked)
    for _ in 0..2 {
        res = download_checked("https://github.com/GyanD/codexffmpeg/releases/download/9.0.2/ffmpeg-9.0.2-essentials_build.zip", &zip,
            "sha256:60f467265b1e312373dbcd92200c2618a74850f98d3d078e94296bb3fa2047ba");
        if res.is_ok() {
            break;
        }
    }
    if let Err(e) = res {
        log_line(&format!("ffmpeg: download failed: {e}"));
        return;
    }
    let ok = unzip_to(&zip, &dir).map_err(|e| log_line(&format!("ffmpeg: unpack failed: {e}"))).is_ok();
    let _ = fs::remove_file(&zip);
    match local() {
        Some(f) if ok => {
            log_line(&format!("ffmpeg: ready ({})", f.display()));
            if let Some(d) = f.parent() {
                use_dir(d);
            }
        }
        _ => log_line("ffmpeg: couldn't unpack the download"),
    }
}

pub fn log_path() -> PathBuf {
    std::env::temp_dir().join("clipper_ffmpeg.log")
}

/// GPU encoders that can't work on this system: AMD AMF and Intel QSV are Windows-only here, NVENC on Linux needs
/// NVIDIA's libcuda. Each one tried in vain cost an ffmpeg start + decoding (exports were slow on Linux).
#[allow(dead_code)]
fn skip_enc(venc: &[&str]) -> bool {
    if cfg!(windows) { return false; }
    static CUDA: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    let cuda = *CUDA.get_or_init(|| ["/usr/lib64/libcuda.so.1", "/usr/lib/x86_64-linux-gnu/libcuda.so.1", "/usr/lib/libcuda.so.1", "/usr/lib64/nvidia/libcuda.so.1"]
        .iter().any(|p| Path::new(p).exists()));
    venc.iter().any(|a| a.ends_with("_amf") || a.ends_with("_qsv") || (a.ends_with("_nvenc") && !cuda))
}

// ---- 11 Nov 2026: Copy for Discord lands just under the limit. A 20 MB copy of a 30 MB clip came
// out at 5 MB (one pass, no check below the limit). Now: aim at 95 %, measure, redo when it's over or far under.

/// Run ffmpeg `c` (with "-progress pipe:1 -nostats" in its options) until it ends: `progress` gets 0..1 of `dur`
/// seconds from its out_time_us lines, `cancel` stops it. true = it finished OK. (10 Nov 2026)
fn ffmpeg_watch(c: &mut Command, dur: f64, progress: &dyn Fn(f64), cancel: &dyn Fn() -> bool) -> bool {
    let Ok(mut ch) = c.stdout(Stdio::piped()).spawn() else { return false };
    let us = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let reader = ch.stdout.take().map(|out| {
        let us = us.clone();
        std::thread::spawn(move || {
            use std::io::BufRead;
            for line in std::io::BufReader::new(out).lines().map_while(Result::ok) {
                if let Some(v) = line.strip_prefix("out_time_us=").and_then(|v| v.trim().parse::<u64>().ok()) {
                    us.store(v, Ordering::Relaxed);
                }
            }
        })
    });
    let dur = dur.max(1.0);
    let ok = loop {
        match ch.try_wait() {
            Ok(Some(s)) => break s.success(),
            Ok(None) if cancel() => { let _ = ch.kill(); let _ = ch.wait(); break false; }
            Ok(None) => {
                progress((us.load(Ordering::Relaxed) as f64 / 1e6 / dur).clamp(0.0, 1.0));
                std::thread::sleep(Duration::from_millis(200));
            }
            Err(_) => break false,
        }
    };
    if let Some(r) = reader { let _ = r.join(); }
    ok
}

/// ffmpeg error lines that health() treats as "the recorder's encoder stopped" - but written by log_line (an
/// export's / shrink's ffmpeg output), not by the recorder's own ffmpeg. health() subtracts these.
const REC_FAIL_MARKS: [&str; 3] = ["Terminating thread with return code", "Error submitting audio frame", "Error submitting video frame"];
static LOGGED_MARKS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Linux: the web view's GStreamer warnings/errors (main.rs sets GST_DEBUG_FILE to this); part of "Send log".
pub fn gst_log_path() -> PathBuf {
    std::env::temp_dir().join("clipper_gst.log")
}

pub fn log_line(msg: &str) {
    let marks: u64 = REC_FAIL_MARKS.iter().map(|m| msg.matches(m).count() as u64).sum();
    if marks > 0 { LOGGED_MARKS.fetch_add(marks, Ordering::Relaxed); }
    if let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).open(log_path()) {
        let _ = writeln!(f, "{msg}");
    }
}

/// 128 random bits as hex (OS-seeded; for secret localhost addresses).
pub fn random_token() -> String {
    // the operating system's secure random generator (was a hash of the clock with random keys)
    use ring::rand::SecureRandom;
    let mut b = [0u8; 16];
    if ring::rand::SystemRandom::new().fill(&mut b).is_err() {
        use std::hash::{BuildHasher, Hasher};
        for (i, x) in b.iter_mut().enumerate() {
            let mut h = std::collections::hash_map::RandomState::new().build_hasher();
            h.write_u64(i as u64 ^ now_unix());
            *x = h.finish() as u8;
        }
    }
    b.iter().map(|x| format!("{x:02x}")).collect()
}
/// secret path of the cloud streaming server (rclone serve --baseurl)
static SERVE_TOKEN: std::sync::OnceLock<String> = std::sync::OnceLock::new();
fn serve_token() -> &'static str {
    SERVE_TOKEN.get_or_init(random_token)
}
/// for the local video server: it only passes requests on to the cloud streaming server
pub fn serve_token_pub() -> &'static str { serve_token() }

/// A Command for a program from the system. Inside the AppImage, Echo's own bundled
/// libraries (LD_LIBRARY_PATH, GIO/GTK/GStreamer paths pointing into the mount) are
/// removed from its environment - otherwise the system's gpu-screen-recorder, ffmpeg,
/// parec... load the AppImage's older libgnutls/libssl and quit at once
/// ("version `GNUTLS_3_7_7' not found").
pub fn sys_cmd(program: &str) -> Command {
    #[allow(unused_mut)]
    let mut c = Command::new(program);
    // 17 Nov 2026: never the terminal's input (a caller that feeds the program sets stdin(piped) after this). Started
    // from a terminal, an ffmpeg that inherited it could be stopped by the shell (state "T") and Echo looked frozen.
    c.stdin(Stdio::null());
    #[cfg(target_os = "linux")]
    for (k, v) in appimage_env_fixes() { match v { Some(v) => { c.env(k, v); } None => { c.env_remove(k); } } }
    c
}

/// Environment changes for programs started from inside the AppImage (empty outside it).
#[cfg(target_os = "linux")]
pub fn appimage_env_fixes() -> &'static [(String, Option<String>)] {
    static FIX: std::sync::OnceLock<Vec<(String, Option<String>)>> = std::sync::OnceLock::new();
    FIX.get_or_init(|| {
        if std::env::var_os("APPIMAGE").is_none() { return Vec::new(); }
        let dir = std::env::var("APPDIR").ok().filter(|d| d.len() > 1).or_else(|| {
            // .../.mount_XXXX/usr/bin/echo -> .../.mount_XXXX
            std::env::current_exe().ok()?.parent()?.parent()?.parent().map(|p| p.to_string_lossy().into_owned())
        });
        let Some(dir) = dir else { return Vec::new() };
        let dir = dir.trim_end_matches('/').to_string();
        // also any OTHER AppImage's mount: after an update Echo restarts itself from the old version, so its
        // variables still hold the old /tmp/.mount_EchoXXXX paths next to the new ones (recording
        // failed after every auto-update until Echo was quit and started again)
        let inside = |p: &str| p == dir || p.starts_with(&format!("{dir}/")) || p.contains("/.mount_");
        let mut out = Vec::new();
        for (k, v) in std::env::vars() {
            if matches!(k.as_str(), "APPIMAGE" | "APPDIR" | "ARGV0" | "OWD") || !v.split(':').any(&inside) { continue; }
            let keep: Vec<&str> = v.split(':').filter(|p| !p.is_empty() && !inside(p)).collect();
            if keep.is_empty() { out.push((k, None)); } else { out.push((k, Some(keep.join(":")))); }
        }
        if !out.is_empty() {
            let names: Vec<&str> = out.iter().map(|(k, _)| k.as_str()).collect();
            log_line(&format!("appimage: system programs start without Echo's bundled paths ({})", names.join(", ")));
        }
        out
    })
}

fn hidden(program: &str) -> Command {
    #[allow(unused_mut)]
    let mut c = sys_cmd(program);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        c.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    c
}

fn ffmpeg() -> Command {
    // -nostdin: no keyboard controls ("q" to stop...) - ffmpeg never touches a terminal it was started from
    let mut c = hidden("ffmpeg");
    c.arg("-nostdin");
    c
}

/// Unpack a .zip into `dir` inside Echo (paths that would escape `dir` are skipped).
pub fn unzip_to(zip_path: &Path, dir: &Path) -> Result<(), String> {
    let f = fs::File::open(zip_path).map_err(err)?;
    let mut z = zip::ZipArchive::new(std::io::BufReader::new(f)).map_err(|e| format!("bad zip: {e}"))?;
    for i in 0..z.len() {
        let mut e = z.by_index(i).map_err(err)?;
        let Some(rel) = e.enclosed_name() else { continue };
        let out = dir.join(rel);
        if e.is_dir() {
            fs::create_dir_all(&out).map_err(err)?;
            continue;
        }
        if let Some(p) = out.parent() {
            fs::create_dir_all(p).map_err(err)?;
        }
        let mut w = fs::File::create(&out).map_err(err)?;
        std::io::copy(&mut e, &mut w).map_err(err)?;
        #[cfg(unix)]
        if let Some(mode) = e.unix_mode() {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&out, fs::Permissions::from_mode(mode & 0o777));
        }
    }
    Ok(())
}

/// Linux: the GPU's VA-API render node (/dev/dri/renderD128 on most PCs; the first one that exists), or None
pub fn vaapi_device() -> Option<String> {
    if !cfg!(target_os = "linux") { return None; }
    let mut nodes: Vec<String> = fs::read_dir("/dev/dri").ok()?.flatten()
        .map(|e| e.path().to_string_lossy().to_string()).filter(|p| p.contains("renderD")).collect();
    nodes.sort();
    nodes.into_iter().next()
}

/// share links get the watermarked copy (Settings → Sharing → "Watermark on share links", and a watermark style)
/// Watermark shown on share links: the share page lays it over the video and it's on the preview image
/// (the clip itself is uploaded as it is - re-encoding for a burned-in logo was too slow). "off" = none.
fn share_wm(cfg: &crate::settings::Settings) -> &str {
    if cfg.share_watermark && cfg.watermark_style != "off" { match cfg.watermark_style.as_str() { "echo" => "echo", _ => "link" } } else { "off" }
}

/// File name of an AV1 clip's H.264 copy in .thumbs/h264/: its place in the library ("Valorant~x.mp4"), or just
/// its name for a file outside the clips folder. (10 Nov 2026)
fn h264_cache_name(rel: Option<&str>, file_name: &str) -> String {
    match rel {
        Some(r) => r.replace(['/', '\\'], "~"),
        None => file_name.to_string(),
    }
}

pub fn is_av1(path: &str) -> bool {
    if let Some(is) = av1_from_header(Path::new(path)) {
        return is;
    }
    hidden("ffprobe").args(["-v", "error", "-select_streams", "v:0", "-show_entries", "stream=codec_name", "-of", "csv=p=0"])
        .arg(path).output().map_or(false, |o| String::from_utf8_lossy(&o.stdout).trim() == "av1")
}

fn err<E: std::fmt::Display>(e: E) -> String {
    e.to_string()
}

/// The seek-bar strip being made right now (clip path + its ffmpeg), so a move/rename/delete of that clip
/// can stop it instead of failing with "being used by another process" (os error 32).
static STRIP_RUN: Mutex<Option<(PathBuf, std::process::Child)>> = Mutex::new(None);

fn stop_strip_for(p: &Path) {
    if let Ok(mut g) = STRIP_RUN.lock() {
        if let Some((cp, ch)) = g.as_mut() {
            if cp.as_path() == p {
                let _ = ch.kill();
                log_line(&format!("filmstrip: stopped for {} (clip is being moved)", p.display()));
            }
        }
    }
}

/// fs::rename that waits a moment when Windows says the file is in use (a preview, a strip being made,
/// antivirus): stops our own strip build for it, then retries for up to ~4 s.
fn rename_patient(from: &Path, to: &Path) -> Result<(), String> {
    let mut tries = 0;
    loop {
        match fs::rename(from, to) {
            Ok(()) => return Ok(()),
            Err(e) if tries < 16 && matches!(e.raw_os_error(), Some(32) | Some(33) | Some(5)) => {
                if tries == 0 {
                    stop_strip_for(from);
                }
                tries += 1;
                std::thread::sleep(Duration::from_millis(250));
            }
            Err(e) => {
                return Err(if e.raw_os_error() == Some(32) {
                    "The clip is open in another program (a video player or editor) - close it and try again".into()
                } else {
                    e.to_string()
                })
            }
        }
    }
}

/// editor export progress in 1/1000 (polled by the UI)
pub static EXPORT_PROGRESS: AtomicU32 = AtomicU32::new(0);
/// cloud upload in progress, for the UI: rel ("" = none), bytes sent, total, which one (1-based) of how many
#[derive(Serialize, Clone, Default)]
pub struct UpProgress {
    pub rel: String,
    /// where it's going ("Google Drive", "Echo Cloud"…), shown in the progress box
    pub dest: String,
    pub got: u64,
    pub total: u64,
    pub idx: u32,
    pub count: u32,
    /// 10 Nov 2026: what happens before any byte goes up, for the progress box - "" getting ready,
    /// "h264" making the H.264 copy of an AV1 clip, "smaller" making Echo Cloud's smaller copy, "send" the copy is
    /// ready and the upload is starting
    pub stage: String,
    /// how far "h264" / "smaller" is, 0..1 (from ffmpeg's -progress)
    pub stage_f: f32,
}
pub static UP_PROGRESS: Mutex<UpProgress> = Mutex::new(UpProgress { rel: String::new(), dest: String::new(), got: 0, total: 0, idx: 0, count: 0, stage: String::new(), stage_f: 0.0 });
/// "Cancel" on the upload box: stops the running upload (rclone is stopped, an Echo Cloud upload is aborted)
pub static UP_CANCEL: AtomicBool = AtomicBool::new(false);
/// the link is made and its Discord copy is on its way: "Cancel" in the box still counts (it stops the copy and
/// takes the link back), though nothing is uploading any more
pub static LINK_STAGE: AtomicBool = AtomicBool::new(false);
/// clips whose upload was cancelled: the background sync leaves them alone until Echo restarts
/// (uploading one by hand takes it off the list)
pub static UP_SKIPPED: Mutex<Vec<String>> = Mutex::new(Vec::new());
/// clips being sent to a cloud right now (share link or upload), with how many jobs hold each: the background sync
/// leaves them alone. 29 Nov 2026: a share sent a new clip to Echo Cloud while the sync sent the same clip to Google
/// Drive at the same time (two uploads, the share's progress box said "Google Drive").
static UP_BUSY: Mutex<Vec<(String, u32)>> = Mutex::new(Vec::new());
/// any clip is on its way up right now
pub fn upload_running() -> bool {
    UP_BUSY.lock().is_ok_and(|b| !b.is_empty()) || UP_PROGRESS.lock().is_ok_and(|p| !p.rel.is_empty())
}
struct UpBusy(String);
impl UpBusy {
    fn new(rel: &str) -> Self {
        let mut b = UP_BUSY.lock().unwrap();
        match b.iter_mut().find(|(r, _)| r == rel) { Some(e) => e.1 += 1, None => b.push((rel.to_string(), 1)) }
        UpBusy(rel.to_string())
    }
}
impl Drop for UpBusy {
    fn drop(&mut self) {
        let mut b = UP_BUSY.lock().unwrap();
        if let Some(e) = b.iter_mut().find(|(r, _)| *r == self.0) { e.1 = e.1.saturating_sub(1); }
        b.retain(|(_, n)| *n > 0);
    }
}
pub fn up_busy(rel: &str) -> bool { UP_BUSY.lock().is_ok_and(|b| b.iter().any(|(r, _)| r.eq_ignore_ascii_case(rel))) }
pub static MIC_MUTED: AtomicBool = AtomicBool::new(false);
/// set when the audio clock and the wall clock (video timestamps) split apart - sleep / hibernate, a big
/// clock change, or a long stall. Clips would come out hours long with broken sound; the watch loop restarts the recorder.
pub static RESTART_REC: AtomicBool = AtomicBool::new(false);
/// A Record-button recording with its own settings is running (Settings > Quality > Recording, 29 Nov 2026): start()
/// uses settings().for_recording() and a short buffer; clips are off until it stops.
pub static REC_MODE: AtomicBool = AtomicBool::new(false);
/// where ffmpeg's part of the log starts for the running recorder (health(): new error lines after it)
/// unix ms of the audio thread's last finished write to ffmpeg (0 = not running). A write that never
/// returns = ffmpeg stopped reading our audio (then every clip is silent / unsaveable).
static AUDIO_WROTE_AT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
pub(crate) fn now_ms() -> u64 {
    SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}
static REC_STARTED_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static REC_LOG_POS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// unix time of the last restart asked for by a capture thread (at most one per minute: no restart loops)
static LAST_SELF_RESTART: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// A capture part broke while ffmpeg keeps running (GPU capture ended, audio device gone): restart once a minute at most.
fn ask_restart(why: &str) {
    let now = now_unix();
    if now.saturating_sub(LAST_SELF_RESTART.load(Ordering::Relaxed)) < 60 {
        log_line(&format!("{why} - not restarting again within a minute"));
        return;
    }
    LAST_SELF_RESTART.store(now, Ordering::Relaxed);
    log_line(&format!("{why} - restarting the recorder"));
    RESTART_REC.store(true, Ordering::Relaxed);
}
/// Why the video encoders failed at the recorder's last start ("gpu: <ffmpeg's error lines> | cpu: ..."), for the perf
/// numbers (prototype specs.rs "encf"). 28 Nov 2026: ~10 PCs end on the software encoder or a CPU copy and their recorder
/// uses 1-3 whole cores - some (Ryzen 5600H / 5655G) have an AMD encoder that should work. Error lines only, file paths
/// and memory addresses taken out (enc_fail_reason). Empty = the first try (zero-copy) worked.
pub static ENC_FAILS: Mutex<String> = Mutex::new(String::new());

/// The recorder log's new lines since `pos` (one failed encoder try), boiled down to the few lines that say why
/// (failtext.rs).
fn enc_fail_reason(pos: u64) -> String {
    use std::io::{Read, Seek, SeekFrom};
    let mut text = String::new();
    if let Ok(mut f) = fs::File::open(log_path()) {
        if f.seek(SeekFrom::Start(pos)).is_ok() {
            let _ = f.take(64 * 1024).read_to_string(&mut text);
        }
    }
    crate::failtext::boil(&text)
}

/// Filter tail for re-encodes: convert whatever came in to BT.709 TV-range yuv420p (players everywhere expect that).
const TV_YUV: &str = "scale=out_color_matrix=bt709:out_range=tv,format=yuv420p";
/// Matching output tags (so Discord / Chrome / phones don't guess the colours).
const TV_TAGS: [&str; 8] = ["-color_range", "tv", "-colorspace", "bt709", "-color_primaries", "bt709", "-color_trc", "bt709"];

fn unix_secs(t: SystemTime) -> u64 {
    t.duration_since(SystemTime::UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

fn modified(p: &Path) -> Option<SystemTime> {
    fs::metadata(p).and_then(|m| m.modified()).ok()
}

impl Recorder {
    pub fn new(cfg: Settings) -> Self {
        set_mixer(&cfg);
        ec_sync_state(&cfg, 0);
        // an "Echo" entry an older Echo wrote into games.json (a test copy taken for a game) goes at start - the
        // app reads the file directly too (Home's game shelves, game icons)
        let _ = games_seen();
        let volumes = Arc::new([
            AtomicU32::new(cfg.desktop_volume.to_bits()),
            AtomicU32::new(cfg.mic_volume.to_bits()),
        ]);
        Self {
            child: Mutex::new(None),
            audio_stop: Mutex::new(Arc::new(AtomicBool::new(true))),
            cfg: Mutex::new(cfg),
            volumes,
            buf_dir: crate::diskcheck::buffer_dir(), // Linux: the cache folder, not /tmp (RAM)
            mode: Mutex::new(String::new()),
            save_lock: Mutex::new(()),
            life: Mutex::new(()),
            idle_paused: AtomicBool::new(false),
            window: std::sync::atomic::AtomicIsize::new(0),
            pause_reason: Mutex::new(String::new()),
            session: Mutex::new(None),
            cloud_serve: Mutex::new(None),
            cloud_busy: Mutex::new(String::new()),
            cloud_lock: Mutex::new(()),
            last_game: Mutex::new(None),
        }
    }

    pub fn settings(&self) -> Settings {
        self.cfg.lock().unwrap().clone()
    }

    /// Apply new settings. Returns true if the recorder needs a restart.
    pub fn apply(&self, new: Settings) -> bool {
        self.volumes[0].store(new.desktop_volume.to_bits(), Ordering::Relaxed);
        self.volumes[1].store(new.mic_volume.to_bits(), Ordering::Relaxed);
        set_mixer(&new);
        let mut cur = self.cfg.lock().unwrap();
        let restart = cur.recorder_changed(&new);
        *cur = new;
        restart
    }

    pub fn clips_dir(&self) -> PathBuf {
        PathBuf::from(&self.cfg.lock().unwrap().clips_dir)
    }

    pub fn is_recording(&self) -> bool {
        match self.child.lock().unwrap().as_mut() {
            Some(c) => matches!(c.try_wait(), Ok(None)),
            None => false,
        }
    }

    fn thumbs_dir(&self) -> PathBuf {
        self.clips_dir().join(".thumbs")
    }

    /// Cached preview image + duration for `clip`, generated with ffmpeg/ffprobe if missing.
    pub fn thumb(&self, clip: &str) -> Result<Thumb, String> {
        let clip = PathBuf::from(clip);
        let dir = self.thumbs_dir();
        fs::create_dir_all(&dir).map_err(err)?;
        let stem = clip.file_stem().ok_or("bad clip path")?.to_string_lossy().to_string();
        let img = dir.join(format!("{stem}.jpg"));
        let dur_file = dir.join(format!("{stem}.dur"));
        if !img.exists() {
            let at = self.thumb_time(&stem).map_or("0.5".to_string(), |t| format!("{t:.3}"));
            let _ = ffmpeg()
                .args(["-hide_banner", "-loglevel", "error", "-y", "-ss", &at, "-i"])
                .arg(&clip)
                .args(["-frames:v", "1", "-vf", "scale=480:-2", "-q:v", "4"])
                .arg(&img)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
        let duration = match fs::read_to_string(&dur_file).ok().and_then(|s| s.trim().parse().ok()) {
            Some(d) => d,
            None => {
                let out = hidden("ffprobe")
                    .args(["-v", "error", "-show_entries", "format=duration", "-of", "default=nw=1:nk=1"])
                    .arg(&clip)
                    .output()
                    .map_err(err)?;
                let d: f64 = String::from_utf8_lossy(&out.stdout).trim().parse().unwrap_or(0.0);
                if d > 0.0 {
                    let _ = fs::write(&dur_file, d.to_string());
                }
                d
            }
        };
        Ok(Thumb { thumb: img.to_string_lossy().into(), duration })
    }

    /// Top level of the clips folder plus its clip sub-folders (per game / custom).
    fn clip_dirs(&self) -> Vec<(String, PathBuf)> {
        let root = self.clips_dir();
        let mut v = vec![(String::new(), root.clone())];
        // folders and sub-folders ("FiveM/Staff evidence"), a few levels deep
        fn walk(dir: &Path, rel: &str, depth: u32, v: &mut Vec<(String, PathBuf)>) {
            if depth > 5 {
                return;
            }
            if let Ok(rd) = fs::read_dir(dir) {
                for e in rd.flatten() {
                    let p = e.path();
                    let n = e.file_name().to_string_lossy().to_string();
                    if !p.is_dir() || n.starts_with('.') || (rel.is_empty() && RESERVED_DIRS.iter().any(|r| r.eq_ignore_ascii_case(&n))) {
                        continue;
                    }
                    let r = if rel.is_empty() { n } else { format!("{rel}/{n}") };
                    v.push((r.clone(), p.clone()));
                    walk(&p, &r, depth + 1, v);
                }
            }
        }
        walk(&root, "", 1, &mut v);
        v
    }

    /// Is this file a clip in the clips folder or one of its clip sub-folders?
    fn is_clip(&self, p: &Path) -> bool {
        let Some(parent) = p.parent() else { return false };
        let root = self.clips_dir();
        let Ok(rel) = parent.strip_prefix(&root) else { return false };
        let parts: Vec<String> = rel.components().map(|c| c.as_os_str().to_string_lossy().to_string()).collect();
        parts.len() <= 6
            && parts.iter().all(|n| !n.is_empty() && !n.starts_with('.') && n != "..")
            && parts.first().map_or(true, |n| !RESERVED_DIRS.iter().any(|r| r.eq_ignore_ascii_case(n)))
    }

    /// Move a clip into `folder` ("" = top level). Returns the new path.
    pub fn move_clip(&self, path: &str, folder: &str) -> Result<String, String> {
        let p = PathBuf::from(path);
        if !self.is_clip(&p) {
            return Err("not an Echo clip".into());
        }
        let folder = clean_folder(folder);
        if folder_reserved(&folder) {
            return Err("that folder name is reserved".into());
        }
        let dir = if folder.is_empty() { self.clips_dir() } else { self.clips_dir().join(&folder) };
        if p.parent() == Some(dir.as_path()) {
            return Ok(path.into());
        }
        fs::create_dir_all(&dir).map_err(err)?;
        let new = dir.join(p.file_name().ok_or("bad clip path")?);
        if new.exists() {
            return Err(format!("{} already has a clip with that name", if folder.is_empty() { "The main folder" } else { &folder }));
        }
        let old_rel = self.rel_of(path);
        rename_patient(&p, &new)?;
        self.remove_if_empty(p.parent());
        if let (Some(o), Some(n)) = (old_rel, self.rel_of(&new.to_string_lossy())) {
            self.cloud_follow_move(o, n);
        }
        Ok(new.to_string_lossy().into())
    }

    fn remove_if_empty(&self, dir: Option<&Path>) {
        if let Some(d) = dir {
            if d != self.clips_dir() {
                let _ = fs::remove_dir(d); // only succeeds when empty
            }
        }
    }

    /// The Echo watermark (bottom-right) as filtergraph text: video [inl] of height `h` -> [outl]. None = off.
    /// Every re-encode ends in plain BT.709 TV-range yuv420p. Without it ffmpeg 8 sometimes wrote the
    /// watermarked Discord copies as full-range "gbr" video, which Discord / browsers show far too dark.
    /// The watermark APNG for a style ("link" = "echoclip.link" under the name / "echo"), written next to the settings once; None for "off".
    /// The old "By Kimbo" style was dropped on 30 Nov 2026: a saved "kimbo" gets the echoclip.link one.
    fn watermark_file(style: &str) -> Option<PathBuf> {
        // animated (APNG, 1 s): the logo animates in, then the last frame stays for the rest of the video
        const ECHO: &[u8] = include_bytes!("watermark_echo.apng");
        const LINK: &[u8] = include_bytes!("watermark_link.apng");
        let (png, file) = match style {
            "off" => return None,
            "echo" => (ECHO, "watermark_echo.apng"),
            _ => (LINK, "watermark_link.apng"),
        };
        let p = app_dir().join(file);
        // compare the bytes, not only the size: a new watermark (new logo, 12 Nov 2026) must replace the old copy
        if fs::read(&p).ok().as_deref() != Some(png) {
            fs::create_dir_all(app_dir()).ok()?;
            fs::write(&p, png).ok()?;
        }
        Some(p)
    }

    /// pub: the native app's editor export (prototype-native/src/edrender.rs) adds the same watermark
    pub fn watermark_graph(&self, inl: &str, outl: &str, h: u32) -> Option<String> {
        let p = Self::watermark_file(self.settings().watermark_style.as_str())?;
        let wh = ((h as f64 * 0.075).round() as u32).max(20);
        let m = ((h as f64 * 0.025).round() as u32).max(6);
        Some(format!("movie='{}':f=apng,format=rgba,scale=-1:{wh}[wmk{outl}];[{inl}][wmk{outl}]overlay=W-w-{m}:H-h-{m}:format=yuv420,{TV_YUV}[{outl}]", ff_path(&p)))
    }

    /// Half-written files left by a crash or a closed app (imports, saves, shrinks, trims) older than an hour.
    pub fn remove_stale_tmp(&self) {
        let old = SystemTime::now() - Duration::from_secs(3600);
        for (_, dir) in self.clip_dirs() {
            for e in fs::read_dir(&dir).into_iter().flatten().flatten() {
                let n = e.file_name().to_string_lossy().to_lowercase();
                // .render.tmp: the editor's export (16 Dec 2026; one cut off by a crash stayed for good)
                if [".importing.tmp", ".saving.tmp", ".compress.tmp", ".trimming.tmp", ".giftmp", ".render.tmp"].iter().any(|x| n.ends_with(x))
                    && modified(&e.path()).map_or(false, |t| t < old) && fs::remove_file(e.path()).is_ok() {
                    log_line(&format!("cleanup: removed leftover {n}"));
                }
            }
        }
    }

    /// Moves clips whose name contains a game (main folder and catch-all folders like "Exported Clips") into that game's folder.
    pub fn sort_into_folders(&self) -> u32 {
        let mut n = 0;
        const LOOSE: &[&str] = &["", "exported clips", "shared clips", "clips", "videos", "highlights", "exports"];
        for c in self.list_clips().into_iter().filter(|c| LOOSE.contains(&c.folder.to_lowercase().as_str())) {
            let game = game_of_name(&c.name).or_else(|| self.guess_game(&c.name));
            if let Some(g) = game.map(|g| self.settings().game_folder(&g)).filter(|g| !g.is_empty() && !g.eq_ignore_ascii_case(&c.folder)) {
                if self.move_clip(&c.path, &g).is_ok() {
                    n += 1;
                }
            }
        }
        log_line(&format!("folders: sorted {n} clips into game folders"));
        n
    }

    pub fn pause_reason(&self) -> String {
        self.pause_reason.lock().unwrap().clone()
    }
    pub fn set_pause(&self, r: &str) {
        *self.pause_reason.lock().unwrap() = r.into();
        self.idle_paused.store(r == "idle", Ordering::Relaxed);
    }
    /// Delete the replay buffer's segments (privacy key, "Start fresh after each clip"). A segment ffmpeg still has
    /// open can't be deleted on Windows - it's skipped (at most one segment). Returns how many went.
    pub fn wipe_buffer(&self) -> usize {
        let _one_at_a_time = self.save_lock.lock().unwrap_or_else(|e| e.into_inner()); // never under a running save
        fs::read_dir(&self.buf_dir).into_iter().flatten().flatten().map(|e| e.path())
            .filter(|p| p.extension().map_or(false, |x| x == "ts"))
            .filter(|p| fs::remove_file(p).is_ok())
            .count()
    }
    /// start()/stop() running right now
    pub fn busy(&self) -> bool {
        self.life.try_lock().is_err()
    }

    /// Seconds into the long recording (None = not recording one).
    pub fn session_secs(&self) -> Option<u64> {
        self.session.lock().unwrap().as_ref().map(|s| s.started.elapsed().as_secs())
    }

    /// Frames lost since Echo started; None = this way of capturing has no counter.
    pub fn lost_total(&self) -> Option<u64> {
        #[cfg(windows)]
        return (*self.mode.lock().unwrap() == "gpu").then(|| crate::gpucap::LOST.load(Ordering::Relaxed));
        #[cfg(target_os = "linux")]
        return Some(GSR_LOST.load(Ordering::Relaxed));
        #[cfg(not(any(windows, target_os = "linux")))]
        return None;
    }

    /// The long recording's (lost frames, all frames so far); None = not recording one, or no counter.
    pub fn session_lost(&self) -> Option<(u64, u64)> {
        let (l0, all) = {
            let g = self.session.lock().unwrap();
            let s = g.as_ref()?;
            (s.lost0?, s.started.elapsed().as_millis() as u64 * s.fps / 1000)
        };
        Some((self.lost_total()?.saturating_sub(l0), all))
    }

    /// Start a long (full-session) recording: finished buffer segments are copied aside until stop_session().
    /// With its own settings (Settings > Quality > Recording) the recorder first restarts once with them
    /// (REC_MODE); the buffer's older pieces (Clipping settings) are left out of the recording.
    pub fn start_session(&self) -> Result<(), String> {
        if self.session.lock().unwrap().is_some() {
            return Err("already recording".into());
        }
        if !self.is_recording() {
            return Err("the recorder isn't running".into());
        }
        let own = self.settings().recording_differs();
        let mut since = SystemTime::now() - Duration::from_secs(SEG as u64);
        if own {
            REC_MODE.store(true, Ordering::Relaxed);
            if let Err(e) = self.start() {
                REC_MODE.store(false, Ordering::Relaxed);
                let _ = self.start();
                return Err(e);
            }
            // after the restart: the old recorder's last piece (Clipping settings) was finished while it stopped
            since = SystemTime::now();
            log_line("session: recorder restarted with the Recording settings");
        }
        let mut g = self.session.lock().unwrap();
        if g.is_some() {
            return Err("already recording".into());
        }
        // each Record has its own folder: one left over from a crash is saved by recover_records, never deleted here
        let started = unix_secs(SystemTime::now());
        let mut dir = self.clips_dir().join(".session").join(started.to_string());
        while dir.exists() {
            dir = dir.with_extension("x");
        }
        fs::create_dir_all(&dir).map_err(err)?;
        recfeed::write_info(&dir, started);
        recfeed::set_live(&dir, true);
        let stop = Arc::new(AtomicBool::new(false));
        let (st, d, buf) = (stop.clone(), dir.clone(), self.buf_dir.clone());
        let worker = std::thread::spawn(move || {
            let mut last = since;
            // 7 Dec 2026: the pieces' sound is encoded while the Record runs (recfeed.rs) - an hour-long Record took
            // 15 minutes to save, reading ~15 GB of raw sound and video and encoding the sound at the end
            let mut feed = recfeed::Feed::new(d);
            loop {
                let done = st.load(Ordering::Relaxed);
                if done {
                    std::thread::sleep(Duration::from_millis(SEG as u64 * 1000 + 500)); // let the current segment finish
                }
                let mut segs: Vec<(SystemTime, PathBuf)> = fs::read_dir(&buf).map(|rd| rd.flatten().map(|e| e.path())
                    .filter(|p| p.extension().map_or(false, |x| x == "ts"))
                    .filter_map(|p| modified(&p).map(|t| (t, p))).collect()).unwrap_or_default();
                segs.sort();
                // the newest piece is still being written. 29 Nov 2026: after the stop wait it was taken too (the
                // recorder keeps running for the buffer), half-written - every Record save in one log had
                // "s302m frame has invalid header" from it; clips never did. Now it's left out unless the recorder
                // stopped (then it's finished: not written to for a whole piece length).
                let writing = segs.last().is_some_and(|(t, _)| SystemTime::now().duration_since(*t).map_or(true, |d| d < Duration::from_secs(SEG as u64)));
                if !done || writing {
                    segs.pop();
                }
                let from = last;
                for (t, p) in segs.into_iter().filter(|(t, _)| *t > from) {
                    // an AV1 piece's video length goes with it, so the Record joins as exactly as clips do
                    let len = p.file_name().and_then(|f| save::listed_lengths(&buf).get(f.to_str()?).copied());
                    let end = t.duration_since(SystemTime::UNIX_EPOCH).map(|x| x.as_secs_f64()).unwrap_or(0.0);
                    // its end time goes into the folder (ends.txt): the bookmarks are placed by it
                    feed.take(&p, end, len);
                    last = t;
                }
                if done {
                    break;
                }
                std::thread::sleep(Duration::from_millis(700));
            }
            feed.close();
        });
        let fps = if REC_MODE.load(Ordering::Relaxed) { self.settings().for_recording().fps } else { self.settings().fps } as u64;
        *g = Some(Session { dir, started: Instant::now(), lost0: self.lost_total(), fps, stop, worker: Some(worker), marks: Vec::new() });
        log_line("session: manual recording started");
        Ok(())
    }

    /// Bookmark key while a long recording runs: remembers the moment for it. Returns how many it has now, None = no
    /// recording.
    pub fn session_mark(&self, mark: &Bookmark) -> Option<usize> {
        let mut g = self.session.lock().unwrap();
        let s = g.as_mut()?;
        s.marks.push(mark.clone());
        recfeed::add_mark(&s.dir, mark);
        Some(s.marks.len())
    }

    /// Stop the long recording and join it into one clip. Returns the clip path.
    /// `progress(seconds written, seconds in all)` while the recording is joined (the app's "Saving recording…" card)
    pub fn stop_session(&self, progress: &dyn Fn(f64, f64)) -> Result<String, String> {
        if let Some((lost, all)) = self.session_lost() {
            log_line(&format!("session: {lost} of {all} frames lost"));
        }
        let mut s = self.session.lock().unwrap().take().ok_or("not recording")?;
        s.stop.store(true, Ordering::Relaxed);
        if let Some(w) = s.worker.take() {
            let _ = w.join();
        }
        // back to Clipping's settings: the buffer starts empty (its pieces have the Recording's frame rate / size,
        // a clip can't mix them)
        if REC_MODE.swap(false, Ordering::Relaxed) {
            self.stop();
            let n = self.wipe_buffer();
            let r = self.start();
            log_line(&format!("session: back to the Clipping settings ({n} recording pieces left the buffer){}", r.err().map(|e| format!(" - restart failed: {e}")).unwrap_or_default()));
        }
        let game = detect_game();
        let out = self.record_path(game, chrono::Local::now())?;
        let tmp = out.with_extension("saving.tmp");
        // from the folder: pieces the Record path left out (fewer sound tracks at the start) aren't in it
        let mut ends = recfeed::ends_of(&s.dir);
        let r = self.finish_record(&s.dir, &tmp, &mut ends, progress);
        recfeed::set_live(&s.dir, false);
        if let Err(e) = r.and_then(|_| fs::rename(&tmp, &out).map_err(err)) {
            let _ = fs::remove_file(&tmp);
            if e == "nothing was recorded" {
                let _ = fs::remove_dir_all(&s.dir);
                return Err(e);
            }
            // the folder stays: the next start tries again (recover_records)
            log_line(&format!("session: saving failed ({e}) - kept for the next start"));
            return Err("ffmpeg failed to save the recording".into());
        }
        let _ = fs::remove_dir_all(&s.dir);
        let out = out.to_string_lossy().to_string();
        log_line(&format!("session: {} min -> {out}", s.started.elapsed().as_secs() / 60));
        let _ = self.thumb(&out);
        let marks = mark_times_of(&ends, &s.marks);
        if !marks.is_empty() {
            log_line(&format!("session: {} of {} bookmarks", marks.len(), s.marks.len()));
            self.write_marks(&out, &marks);
        }
        Ok(out)
    }

    /// Names of clips that were shared (for the cloud badge): old links from the removed "own R2 bucket"
    /// sharing (.thumbs/shared.json, they keep working) + links made through the cloud.
    pub fn shared_clips(&self) -> Vec<String> {
        let m: std::collections::BTreeMap<String, String> = fs::read_to_string(self.thumbs_dir().join("shared.json")).ok()
            .and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default();
        let mut v: Vec<String> = m.keys().filter_map(|k| k.split('|').next().map(String::from)).collect();
        // links made through the cloud ("Copy share link") that still work
        let now = now_unix();
        for (rel, e) in self.links() {
            if e.expires == 0 || e.expires > now {
                if let Some(n) = Path::new(&rel).file_stem() { v.push(n.to_string_lossy().to_string()); }
            }
        }
        v.sort();
        v.dedup();
        v
    }

    pub fn list_clips(&self) -> Vec<ClipInfo> {
        let mut v: Vec<ClipInfo> = self.clip_dirs().into_iter().flat_map(|(folder, dir)| fs::read_dir(dir)
            .map(|rd| {
                rd.filter_map(|e| e.ok().map(|e| e.path()))
                    .filter(|p| p.extension().map_or(false, |x| x.eq_ignore_ascii_case("mp4")))
                    .filter_map(|p| {
                        let m = fs::metadata(&p).ok()?;
                        Some(ClipInfo {
                            name: p.file_stem()?.to_string_lossy().into(),
                            folder: folder.clone(),
                            path: p.to_string_lossy().into(),
                            size: m.len(),
                            modified: m.modified().ok()?.duration_since(SystemTime::UNIX_EPOCH).ok()?.as_secs(),
                        })
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default()).collect();
        v.sort_by(|a, b| b.modified.cmp(&a.modified));
        v
    }

    /// Bookmarks (seconds into the clip) saved next to its thumbnail.
    pub fn write_marks(&self, clip: &str, marks: &[Bookmark]) {
        if let Some(stem) = Path::new(clip).file_stem() {
            let _ = fs::create_dir_all(self.thumbs_dir());
            let _ = fs::write(self.thumbs_dir().join(format!("{}.marks.json", stem.to_string_lossy())), Bookmark::list_json(marks));
        }
    }
    pub fn marks(&self, clip: &str) -> Vec<Bookmark> {
        Path::new(clip).file_stem()
            .and_then(|s| fs::read_to_string(self.thumbs_dir().join(format!("{}.marks.json", s.to_string_lossy()))).ok())
            .map(|s| Bookmark::parse_list(&s))
            .unwrap_or_default()
    }

    /// Delete a clip (to the Recycle Bin) and its cached preview.
    pub fn delete_clip(&self, path: &str) -> Result<(), String> {
        let p = PathBuf::from(path);
        let shot = p.parent() == Some(self.clips_dir().join("Screenshots").as_path());
        if !self.is_clip(&p) && !shot {
            return Err("not an Echo clip".into());
        }
        #[cfg(windows)]
        {
            // usually a thumbnail / filmstrip / audio scan of ours still has the file open for a moment: wait and try
            // again. 16 Dec 2026: no more killing every ffmpeg of Echo's here - that ended a Record's sound and its final
            // join, share copies and imports. Only the automatic deletes come here; a clip still open waits for the next one
            if let Some(why) = crate::recyclebin::bin_refuses(&p) {
                return Err(why.into()); // the Bin would delete it for good: the clip stays (recyclebin.rs)
            }
            let mut ok = crate::winutil::recycle(path);
            for wait in [500, 1500] {
                if ok {
                    break;
                }
                std::thread::sleep(Duration::from_millis(wait));
                ok = crate::winutil::recycle(path);
            }
            if !ok {
                return Err("Couldn't delete - the clip is open somewhere else (close the player / editor and try again)".into());
            }
        }
        #[cfg(not(windows))]
        {
            // to the Trash, never for good (trash_linux.rs); if nothing takes it, the clip stays and the caller skips it
            #[cfg(target_os = "linux")]
            crate::trash_linux::trash(&p)?;
            #[cfg(not(target_os = "linux"))]
            fs::remove_file(&p).map_err(err)?;
        }
        self.keep_off_downloads(path); // autodel.rs
        if !shot {
            self.remove_if_empty(p.parent());
        }
        if let Some(stem) = p.file_stem().filter(|_| !shot) {
            let stem = stem.to_string_lossy();
            let _ = fs::remove_file(self.thumbs_dir().join(format!("{stem}.jpg")));
            let _ = self.set_favorite(&stem, false);
            let _ = fs::remove_file(self.thumbs_dir().join(format!("{stem}.dur")));
            let _ = fs::remove_file(self.thumbs_dir().join(format!("{stem}.thumbt")));
            let _ = fs::remove_file(self.thumbs_dir().join(format!("{stem}.strip.jpg")));
            let _ = fs::remove_file(self.thumbs_dir().join(format!("{stem}.strip3.jpg")));
            for t in 0..6 {
                let _ = fs::remove_file(self.thumbs_dir().join(format!("{stem}.a{t}.m4a")));
            }
            let _ = fs::remove_file(self.thumbs_dir().join(format!("{stem}.levels.json")));
            let _ = fs::remove_file(self.thumbs_dir().join(format!("{stem}.marks.json")));
            let _ = fs::remove_file(self.thumbs_dir().join(format!("{stem}.words.json")));
            let mut meta = self.meta_all();
            if meta.remove(stem.as_ref()).is_some() {
                let _ = self.write_meta(&meta);
            }
            // shrunk Discord copies
            if let (Some(name), Ok(rd)) = (p.file_name(), fs::read_dir(self.thumbs_dir().join("discord"))) {
                for d in rd.flatten() {
                    let _ = fs::remove_file(d.path().join(name));
                }
            }
        }
        Ok(())
    }

    fn probe(&self, clip: &Path) -> (u32, u32, bool) {
        let out = hidden("ffprobe")
            .args(["-v", "error", "-show_entries", "stream=codec_type,width,height", "-of", "csv=p=0"])
            .arg(clip)
            .output();
        let s = out.map(|o| String::from_utf8_lossy(&o.stdout).to_string()).unwrap_or_default();
        let (mut w, mut h, mut audio) = (1920, 1080, false);
        for l in s.lines() {
            let f: Vec<&str> = l.split(',').map(|x| x.trim()).collect();
            if f.first() == Some(&"video") && f.len() >= 3 {
                w = f[1].parse().unwrap_or(w);
                h = f[2].parse().unwrap_or(h);
            }
            if f.first() == Some(&"audio") {
                audio = true;
            }
        }
        (w, h, audio)
    }

    fn meta_path(&self) -> PathBuf {
        self.thumbs_dir().join("meta.json")
    }
    fn meta_all(&self) -> std::collections::BTreeMap<String, ClipMeta> {
        fs::read_to_string(self.meta_path()).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default()
    }
    fn write_meta(&self, m: &std::collections::BTreeMap<String, ClipMeta>) -> Result<(), String> {
        fs::create_dir_all(self.thumbs_dir()).map_err(err)?;
        write_patient(&self.meta_path(), &serde_json::to_string(m).map_err(err)?)
    }
    /// The moment picked with "Use as thumbnail" (seconds), if any.
    fn thumb_time(&self, stem: &str) -> Option<f64> {
        fs::read_to_string(self.thumbs_dir().join(format!("{stem}.thumbt"))).ok()?.trim().parse().ok()
    }
    // cleanup_old (Auto-cleanup): recorder/autodel.rs
    /// Writes "Echo log <time>.txt" (log + previous log + settings without passwords/keys) for sending to someone who helps.
    pub fn support_file(&self) -> Result<String, String> {
        // ECHO_VERSION is set by the GitHub build (2.0.<n>); a hand build says "0.1.0 (built by hand)"
        let mut out = format!("Echo {} - {}\n", option_env!("ECHO_VERSION").unwrap_or(concat!(env!("CARGO_PKG_VERSION"), " (built by hand)")), chrono::Local::now().format("%Y-%m-%d %H:%M:%S"));
        let mut cfg = serde_json::to_value(self.settings()).unwrap_or_default();
        if let Some(m) = cfg.as_object_mut() {
            for (k, v) in m.iter_mut() {
                let k = k.to_lowercase();
                if (k.contains("secret") || k.contains("key") && k.starts_with("r2") || k.contains("pass") || k.contains("token"))
                    && v.as_str().map_or(false, |s| !s.is_empty()) {
                    *v = serde_json::Value::String("***".into());
                }
            }
        }
        out += &format!("\n--- settings ---\n{}\n", serde_json::to_string_pretty(&cfg).unwrap_or_default());
        let tail = |p: PathBuf| -> String {
            let s = fs::read_to_string(p).unwrap_or_default();
            let lines: Vec<&str> = s.lines().collect();
            lines[lines.len().saturating_sub(400)..].join("\n")
        };
        // start-up facts (libraries, Flatpak, webview) - a long run pushes them out of the last 400 lines
        {
            let s = fs::read_to_string(log_path()).unwrap_or_default();
            // 3 Dec 2026: + how each recording started (capture way, encoder, monitor) and sound that fell behind - the
            // last 60 of those, a long run repeats them at every game. Dec 2026: + the encoder's first seconds (which one,
            // its first packet or why none came)
            let keys = ["linux: libraries", "flatpak:", "webview:", "hotkey:", "update:", "recording:", "gpu: capturing", "gpu: Desktop Duplication",
                "gsr: gpu-screen-recorder", "gsr info: the monitor", "audio: ffmpeg", "audio: writer fell behind", "ffmpeg: this ffmpeg",
                "encoder '", "gpu: first packet", "gpu: no picture", "no picture from the encoder", "gpu: failed", "mode failed", "gpu: skipped"];
            let all: Vec<&str> = s.lines().filter(|l| keys.iter().any(|k| l.contains(k))).collect();
            let keep = &all[all.len().saturating_sub(60)..];
            if !keep.is_empty() { out += &format!("\n--- start-up ---\n{}\n", keep.join("\n")); }
        }
        out += &format!("\n--- log ---\n{}\n", tail(log_path()));
        out += &format!("\n--- previous run ---\n{}\n", tail(log_path().with_extension("prev.log")));
        #[cfg(target_os = "linux")]
        {
            // video playback engine of the window (GStreamer): only its last 300 lines, it can be chatty
            let s = fs::read_to_string(gst_log_path()).unwrap_or_default();
            let lines: Vec<&str> = s.lines().collect();
            // Flatpak: which plugins loaded (GPU "va" vs CPU "libav"/"openh264" decoders) - early lines, keep them
            let loaded: Vec<&str> = lines.iter().copied().filter(|l| l.contains("GST_PLUGIN_LOADING") && l.contains("loaded")).take(80).collect();
            if !loaded.is_empty() {
                out += &format!("\n--- player video engine (plugins loaded) ---\n{}\n", loaded.join("\n"));
            }
            let warn: Vec<&str> = lines.iter().copied().filter(|l| !l.contains("GST_PLUGIN_LOADING")).collect();
            out += &format!("\n--- player video engine (GStreamer warnings) ---\n{}\n", warn[warn.len().saturating_sub(300)..].join("\n"));
        }
        let file = std::env::temp_dir().join(format!("Echo log {}.txt", chrono::Local::now().format("%Y-%m-%d %H-%M")));
        fs::write(&file, out).map_err(err)?;
        Ok(file.to_string_lossy().to_string())
    }

    /// "Send log": uploads the log file to echoclip.link (email addresses removed) and returns the link
    /// (I can read it straight from the link). Kept 14 days by the server.
    pub fn upload_log(&self, file: &str) -> Result<String, String> {
        let text = fs::read_to_string(file).map_err(err)?;
        let mut text = crate::logprivacy::hide_home(&redact_emails(&text)); // no email, no home folder or account name
        if text.len() > 390_000 {
            let mut cut = text.len() - 390_000;
            while !text.is_char_boundary(cut) { cut += 1; }
            text = format!("(start cut off)\n{}", &text[cut..]);
        }
        let cfg = self.settings();
        let body = serde_json::json!({
            "text": text,
            "version": option_env!("ECHO_VERSION").unwrap_or(env!("CARGO_PKG_VERSION")),
            "os": if cfg!(windows) { "Windows" } else { "Linux" },
        });
        let v = ec_call(&ec_api(&cfg), "POST", "/log", &cfg.ec_token, Some(body))?; // signed in: the admin list shows whose log it is
        let url = v["url"].as_str().unwrap_or("").to_string();
        if url.is_empty() { return Err("no link".into()); }
        log_line(&format!("log: uploaded {url}"));
        Ok(url)
    }

    fn favs_path(&self) -> PathBuf {
        self.thumbs_dir().join("favorites.json")
    }
    /// Starred clips (by file name without extension).
    pub fn favorites(&self) -> Vec<String> {
        fs::read_to_string(self.favs_path()).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default()
    }
    pub fn set_favorite(&self, name: &str, on: bool) -> Result<(), String> {
        let mut f = self.favorites();
        f.retain(|x| x != name);
        if on {
            f.push(name.to_string());
        }
        fs::create_dir_all(self.thumbs_dir()).map_err(err)?;
        write_patient(&self.favs_path(), &serde_json::to_string(&f).map_err(err)?)
    }

    /// The Storage limit after a save: the oldest clips go to the Trash while the folder is over it - never a
    /// favourite, never the newest (storagecap.rs; the app shows what went, with Undo).
    fn enforce_storage(&self, cfg: &Settings) {
        let clips = self.list_clips().into_iter().map(|c| (c.path, c.name, c.size)).collect();
        crate::storagecap::enforce(clips, &self.favorites(), cfg.max_storage_gb as u64, |p| self.delete_clip(p), log_line);
    }
}

/// Put text (a share link) on the clipboard.
/// "name@example.com" -> "[email]" (uploaded logs: settings and cloud labels contain the Echo Cloud email)
fn redact_emails(s: &str) -> String {
    let c: Vec<char> = s.chars().collect();
    let local = |ch: char| ch.is_alphanumeric() || "._%+-".contains(ch);
    let dom = |ch: char| ch.is_alphanumeric() || ".-".contains(ch);
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    while i < c.len() {
        if c[i] == '@' {
            let tail: Vec<char> = out.chars().collect();
            let mut k = tail.len();
            while k > 0 && local(tail[k - 1]) { k -= 1; }
            let mut j = i + 1;
            while j < c.len() && dom(c[j]) { j += 1; }
            let d: String = c[i + 1..j].iter().collect();
            let d = d.trim_end_matches('.');
            if k < tail.len() && d.contains('.') {
                let a = tail[..k].iter().collect::<String>().len();
                out.truncate(a);
                out.push_str("[email]");
                i += 1 + d.chars().count();
                continue;
            }
        }
        out.push(c[i]);
        i += 1;
    }
    out
}

pub fn copy_text(text: &str) -> Result<(), String> {
    #[cfg(windows)]
    {
        if crate::winutil::clipboard_text(text) { Ok(()) } else { Err("copy failed".into()) }
    }
    #[cfg(not(windows))]
    {
        wl_copy(&[], text.as_bytes())
    }
}

pub fn copy_to_clipboard(path: &str) -> Result<(), String> {
    #[cfg(windows)]
    {
        if crate::winutil::clipboard_files(&[path]) { Ok(()) } else { Err("copy failed".into()) }
    }
    #[cfg(not(windows))]
    {
        // file:// URI list: Dolphin, Discord, browsers paste it as a file
        let abs = fs::canonicalize(path).map_err(err)?;
        let uri = format!("file://{}", uri_escape(&abs.to_string_lossy()));
        wl_copy(&["--type", "text/uri-list"], format!("{uri}\r\n").as_bytes())
    }
}

#[cfg(not(windows))]
fn uri_escape(p: &str) -> String {
    p.bytes().map(|b| match b {
        b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'/' | b'-' | b'_' | b'.' | b'~' => (b as char).to_string(),
        _ => format!("%{b:02X}"),
    }).collect()
}

/// Linux clipboard via wl-copy (wl-clipboard); xclip as a fallback on X11.
#[cfg(not(windows))]
fn wl_copy(args: &[&str], data: &[u8]) -> Result<(), String> {
    let run = |prog: &str, a: Vec<&str>| -> bool {
        let Ok(mut c) = sys_cmd(prog).args(&a).stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null()).spawn() else { return false };
        if let Some(mut i) = c.stdin.take() { let _ = i.write_all(data); }
        c.wait().map_or(false, |s| s.success())
    };
    if run("wl-copy", args.to_vec()) { return Ok(()); }
    let t = if args.len() == 2 { args[1] } else { "UTF8_STRING" };
    if run("xclip", vec!["-selection", "clipboard", "-t", t]) { return Ok(()); }
    Err(format!("copy failed - install wl-clipboard ({})", crate::linuxutil::install_cmd("wl-clipboard")))
}

/// Remembered between runs (.thumbs/cloud.json).
#[derive(Serialize, Deserialize, Default)]
#[serde(default)]
struct CloudState {
    /// last cloud listing
    files: Vec<CloudFile>,
    /// clips you chose to keep only in the cloud / deleted from this PC only: never auto-download them
    keep_remote: std::collections::BTreeSet<String>,
    /// clips whose cloud copy you deleted while keeping them on this PC: never auto-upload them again
    /// (uploading one by hand takes it off this list) - "Manage Echo Cloud space"
    no_upload: std::collections::BTreeSet<String>,
    /// cloud-savings: clips uploaded to Echo Cloud only for an expiring share link (the server deletes them with the
    /// link unless Echo says they're kept - favourite / auto upload / removed from this PC, see cloudsave.rs)
    share_only: std::collections::BTreeSet<String>,
    /// cloud-savings: Echo Cloud has a smaller copy of these clips: [cloud size, size of the clip on this PC]
    /// 10 Nov 2026: also every other cloud copy that isn't the clip itself - an AV1 clip's H.264
    /// copy (those are in `h264` too), so "Free up space" knows the cloud has the whole clip
    smaller: std::collections::BTreeMap<String, [u64; 2]>,
    /// the cloud copy of these AV1 clips is their H.264 copy (plays everywhere), not a smaller one
    h264: std::collections::BTreeSet<String>,
    /// cloud-savings: the same clip is on this PC twice; Echo Cloud keeps it once, as the other name
    dups: std::collections::BTreeMap<String, String>,
}

// ----- Echo Cloud: our own storage (Cloudflare R2 behind the echo-cloud Worker, see cloud/ in the repo) -----
// Sign in with an email code -> token. The Worker hands out R2 keys (a few hours, only for u/<id>/) that
// go into an rclone s3 remote like any other account; they're renewed before they run out.

/// Standard base64 (for small files sent to Echo Cloud as JSON).
fn base64(b: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut o = String::with_capacity(b.len().div_ceil(3) * 4);
    for c in b.chunks(3) {
        let n = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
        o.push(T[(n >> 18 & 63) as usize] as char);
        o.push(T[(n >> 12 & 63) as usize] as char);
        o.push(if c.len() > 1 { T[(n >> 6 & 63) as usize] as char } else { '=' });
        o.push(if c.len() > 2 { T[(n & 63) as usize] as char } else { '=' });
    }
    o
}

/// Open a web page in the default browser (only https links from Echo Cloud).
pub fn open_web(url: &str) -> Result<(), String> {
    if !url.starts_with("https://") || url.contains('"') {
        return Err("Echo Cloud sent no link - try again".into());
    }
    #[cfg(windows)]
    if !crate::winutil::open_url(url) {
        return Err("Couldn't open the browser".into());
    }
    #[cfg(not(windows))]
    sys_cmd("xdg-open").arg(url).spawn().map_err(err)?;
    Ok(())
}

fn now_unix() -> u64 {
    SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

#[cfg(test)]
mod mark_tests {
    use super::{mark_times_of, Bookmark};
    fn plain(ts: &[f64]) -> Vec<Bookmark> { ts.iter().map(|&t| Bookmark::plain(t)).collect() }
    fn times(ms: &[Bookmark]) -> Vec<f64> { ms.iter().map(|m| m.t).collect() }
    #[test]
    fn marks_follow_the_video() {
        // pieces of 2 s from 100 to 106, a hole, then 206 to 210
        let ends = [102.0, 104.0, 106.0, 208.0, 210.0];
        assert_eq!(times(&mark_times_of(&ends, &plain(&[101.0, 105.5]))), vec![1.0, 5.5]);
        assert_eq!(times(&mark_times_of(&ends, &plain(&[150.0, 207.0, 209.0]))), vec![6.0, 7.0, 9.0]);
        // before the first and after the last piece: not in the video
        assert!(mark_times_of(&ends, &plain(&[50.0, 211.0])).is_empty());
        assert!(mark_times_of(&[], &plain(&[1.0])).is_empty());
        // pieces that come a little late or early don't add up to a drift
        assert_eq!(times(&mark_times_of(&[102.0, 104.3, 106.0], &plain(&[106.0]))), vec![6.0]);
    }
    #[test]
    fn marks_keep_their_kind_through_a_recording() {
        let ends = [102.0, 104.0, 106.0];
        let marks = vec![Bookmark::typed(101.0, "knock", "Knocked out"), Bookmark::plain(105.5)];
        let out = mark_times_of(&ends, &marks);
        assert_eq!(out, vec![Bookmark::typed(1.0, "knock", "Knocked out"), Bookmark::plain(5.5)]);
    }
    #[test]
    fn bookmarks_roundtrip_and_keep_old_files() {
        // clips saved before typed marks: a plain list of numbers
        assert_eq!(Bookmark::parse_list("[18.39,18.9]"), vec![Bookmark::plain(18.39), Bookmark::plain(18.9)]);
        // mixed list: plain + typed, rounded to 2 decimals in the list JSON
        let list = vec![Bookmark::plain(18.396), Bookmark::typed(12.3456, "headshot", "Double head")];
        let json = Bookmark::list_json(&list);
        assert!(json.starts_with("[18.4,{"), "{json}");
        assert_eq!(Bookmark::parse_list(&json), vec![Bookmark::plain(18.4), Bookmark::typed(12.35, "headshot", "Double head")]);
        // recording lines: old plain lines and typed JSON lines in the same marks.txt
        assert_eq!(Bookmark::from_line("18.390"), Some(Bookmark::plain(18.39)));
        let b = Bookmark::typed(7.1234, "death", "Death");
        let line = b.to_line();
        assert!(line.starts_with('{') && line.contains("\"death\"") && line.contains("\"Death\""), "{line}");
        assert_eq!(Bookmark::from_line(&line), Some(Bookmark::typed(7.123, "death", "Death")));
        assert_eq!(Bookmark::from_line(""), None);
        assert!(Bookmark::parse_list("not json").is_empty());
    }
}

