//! The sound side of the recorder: microphones and the desktop sound (WASAPI on Windows, PulseAudio / PipeWire on
//! Linux), the per-app tracks (game, voice chat, browser, music) with their app lists and call detection, the mixer
//! settings and `audio_thread`, which feeds all tracks to ffmpeg. A child module of recorder.rs: it sees the
//! recorder's private helpers. Read the sound-track checklist in CLAUDE.md before changing anything here.

use super::*;

/// Format of the default output device (what loopback delivers).
pub(super) fn loopback_format() -> Result<(u32, u16), String> {
    #[cfg(target_os = "linux")]
    return Ok((48000, 2));
    #[allow(unreachable_code)]
    let dev = cpal::default_host().default_output_device().ok_or("No audio output device")?;
    let cfg = dev.default_output_config().map_err(err)?;
    Ok((cfg.sample_rate().0, cfg.channels()))
}

pub(super) type Buf = Arc<Mutex<VecDeque<f32>>>;

/// What a queue may hold at most: 2 s. The audio writer empties it every 10 ms; while it is stuck (ffmpeg not reading)
/// or gone, the microphone would fill the memory, 23 MB a minute (7 GB in five hours on a tester's PC).
pub(super) fn cap_queue(q: &mut VecDeque<f32>, rate: u32, ch: usize) {
    let cap = rate as usize * ch * 2;
    if q.len() > cap { let d = q.len() - cap; q.drain(..d); }
}

/// Linear resampler + channel mapper (mics often run at 16/44.1 kHz and mono).
struct Resampler {
    step: f64,
    t: f64,
    cin: usize,
    cout: usize,
    out_rate: u32,
    prev: Vec<f32>,
}

impl Resampler {
    fn new(in_rate: u32, out_rate: u32, cin: usize, cout: usize) -> Self {
        Resampler { step: in_rate as f64 / out_rate as f64, t: 0.0, cin: cin.max(1), cout, out_rate, prev: vec![0.0; cout] }
    }
    fn push(&mut self, input: &[f32], q: &mut VecDeque<f32>) {
        let mut cur = vec![0.0f32; self.cout];
        for f in input.chunks(self.cin) {
            if self.cin >= 6 && self.cout == 2 && f.len() >= 6 {
                // surround -> stereo (Windows order FL FR FC LFE BL BR [SL SR]): centre (voices) and the
                // rear/side speakers go into both sides, LFE is left out
                let g = |i: usize| *f.get(i).unwrap_or(&0.0);
                let (sl, sr) = (g(4) + g(6), g(5) + g(7));
                cur[0] = g(0) + 0.707 * g(2) + 0.5 * sl;
                cur[1] = g(1) + 0.707 * g(2) + 0.5 * sr;
            } else {
                for (c, v) in cur.iter_mut().enumerate() {
                    *v = if self.cin == 1 { f[0] } else { *f.get(c).unwrap_or(&0.0) };
                }
            }
            while self.t < 1.0 {
                let t = self.t as f32;
                for c in 0..self.cout {
                    q.push_back(self.prev[c] + (cur[c] - self.prev[c]) * t);
                }
                self.t += self.step;
            }
            self.t -= 1.0;
            self.prev.copy_from_slice(&cur);
        }
        cap_queue(q, self.out_rate, self.cout);
    }
}

/// Opens desktop loopback (`mic == false`) or the default microphone on its own thread and
/// pushes samples, converted to `ch` channels, into `buf`. Never blocks the caller.
/// Microphones Windows knows about: (names, default name).
pub fn list_mics() -> (Vec<String>, String) {
    // Linux: the sound server's microphones (PipeWire / PulseAudio), never the raw ALSA cards - opening those
    // directly took the headset mic away from PipeWire (Discord lost it, even after Echo closed)
    #[cfg(target_os = "linux")]
    {
        let srcs = linux_sources();
        // name of the current default ("System default (DualShock 4 …)") - so a controller that took over is visible
        let def = sys_cmd("pactl").env("LC_ALL", "C").arg("get-default-source").stdin(Stdio::null()).stderr(Stdio::null()).output().ok()
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .and_then(|n| srcs.iter().find(|(a, _)| *a == n).map(|(_, d)| d.clone()))
            .unwrap_or_default();
        return (srcs.into_iter().map(|(n, _)| n).collect(), def);
    }
    #[allow(unreachable_code)]
    let host = cpal::default_host();
    #[allow(unused_mut)]
    let mut names: Vec<String> = host.input_devices().map(|it| it.filter_map(|d| d.name().ok()).collect()).unwrap_or_default();
    #[allow(unused_mut)]
    let mut def = host.default_input_device().and_then(|d| d.name().ok()).unwrap_or_default();
    // Linux/ALSA lists every plug-in variant of each card; keep one entry per real card
    #[cfg(target_os = "linux")]
    {
        names.retain(|n| n.starts_with("sysdefault:CARD="));
        if def == "default" || def == "pipewire" || def == "sysdefault" { def = String::new(); }
    }
    (names, def)
}

/// Friendly mic name: on Linux "sysdefault:CARD=Wireless" -> the card's full name from /proc/asound/cards
pub fn mic_label(name: &str) -> String {
    #[cfg(target_os = "linux")]
    if let Some(d) = SRC_DESC.lock().unwrap().desc_of(name) { return d.clone(); }
    #[cfg(target_os = "linux")]
    { if let Some(id) = name.strip_prefix("sysdefault:CARD=") {
        if let Ok(t) = std::fs::read_to_string("/proc/asound/cards") {
            for l in t.lines() {
                // " 1 [Wireless       ]: USB-Audio - HyperX Cloud II Wireless"
                if let (Some(a), Some(b)) = (l.find('['), l.find(']')) {
                    if a < b && l[a + 1..b].trim() == id {
                        if let Some(p) = l.find(" - ") { return l[p + 3..].trim().to_string(); }
                    }
                }
            }
        }
        return id.to_string();
    } }
    name.to_string()
}

/// Linux: sound-server source name -> its description ("HyperX Cloud Alpha Wireless Mono"), from the last list
#[cfg(target_os = "linux")]
static SRC_DESC: Mutex<Vec<(String, String)>> = Mutex::new(Vec::new());

#[cfg(target_os = "linux")]
trait DescGet { fn desc_of(&self, n: &str) -> Option<&String>; }

#[cfg(target_os = "linux")]
impl DescGet for Vec<(String, String)> { fn desc_of(&self, n: &str) -> Option<&String> { self.iter().find(|(a, _)| a == n).map(|(_, d)| d) } }

/// Linux: microphones of the sound server (`pactl list sources`, monitors of speakers left out): (name, description)
#[cfg(target_os = "linux")]
fn linux_sources() -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    if let Ok(o) = sys_cmd("pactl").env("LC_ALL", "C").args(["list", "sources"]).stdin(Stdio::null()).stderr(Stdio::null()).output() {
        let t = String::from_utf8_lossy(&o.stdout);
        let (mut name, mut desc, mut monitor) = (String::new(), String::new(), false);
        let mut flush = |name: &mut String, desc: &mut String, monitor: &mut bool| {
            if !name.is_empty() && !*monitor && !name.ends_with(".monitor") {
                out.push((name.clone(), if desc.is_empty() { name.clone() } else { desc.clone() }));
            }
            name.clear(); desc.clear(); *monitor = false;
        };
        for l in t.lines() {
            let l2 = l.trim();
            if l.starts_with("Source #") { flush(&mut name, &mut desc, &mut monitor); }
            else if let Some(v) = l2.strip_prefix("Name:") { name = v.trim().to_string(); }
            else if let Some(v) = l2.strip_prefix("Description:") { desc = v.trim().to_string(); }
            else if l2.starts_with("Monitor of Sink:") { monitor = l2 != "Monitor of Sink: n/a"; }
            else if l2.starts_with("device.class = \"monitor\"") { monitor = true; }
        }
        flush(&mut name, &mut desc, &mut monitor);
    } else {
        log_line(&format!("audio: listing microphones needs pactl ({})", crate::linuxutil::install_cmd("pulseaudio-utils")));
    }
    *SRC_DESC.lock().unwrap() = out.clone();
    out
}

/// Linux mic through the sound server (parec), like desktop sound: the device stays shared with Discord etc.
/// `mic_name` = a source name from list_mics, "" = system default. Old settings ("sysdefault:CARD=…", raw ALSA)
/// are matched to the source with the same card name, else the default.
#[cfg(target_os = "linux")]
fn linux_mic(mic_name: String, buf: Buf, stop: Arc<AtomicBool>, rate: u32, ch: u16) {
    use std::io::Read;
    let srcs = linux_sources();
    let dev = if mic_name.is_empty() { None }
        else if srcs.iter().any(|(n, _)| *n == mic_name) { Some(mic_name.clone()) }
        else {
            let card = mic_label(&mic_name).to_lowercase();
            let hit = if mic_name.starts_with("sysdefault:") && !card.is_empty() {
                srcs.iter().find(|(_, d)| d.to_lowercase().contains(&card)).map(|(n, _)| n.clone())
            } else { None };
            if hit.is_none() { log_line(&format!("audio: mic '{mic_name}' not found, using the system default")); }
            hit
        };
    let device = dev.clone().unwrap_or_else(|| "@DEFAULT_SOURCE@".into());
    let mut child = match sys_cmd("parec")
        .args([&format!("--device={device}"), "--format=float32le", &format!("--rate={rate}"), &format!("--channels={ch}"), "--raw", "--latency-msec=20",
            "--client-name=Echo", "--stream-name=Echo microphone"])
        .stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn()
    {
        Ok(c) => c,
        Err(e) => { log_line(&format!("audio: mic capture needs parec ({}): {e}", crate::linuxutil::install_cmd("pulseaudio-utils"))); return; }
    };
    CAP_DEV.lock().unwrap()[1] = device.clone();
    log_line(&format!("audio: mic via parec {} (shared with other apps)",
        dev.as_deref().map(|d| format!("'{}'", mic_label(d))).unwrap_or_else(|| "system default".into())));
    let mut out = child.stdout.take().unwrap();
    let mut b = vec![0u8; 4096 * 4];
    let mut rest: Vec<u8> = Vec::new();
    while !stop.load(Ordering::Relaxed) {
        let n = match out.read(&mut b) {
            Ok(0) | Err(_) => { if !stop.load(Ordering::Relaxed) { log_line("audio: mic capture ended (device gone?)"); } break; }
            Ok(n) => n,
        };
        rest.extend_from_slice(&b[..n]);
        let whole = rest.len() / 4 * 4;
        {
            let mut q = buf.lock().unwrap();
            for c in rest[..whole].chunks_exact(4) { q.push_back(f32::from_le_bytes([c[0], c[1], c[2], c[3]])); }
            cap_queue(&mut q, rate, ch as usize);
        }
        rest.drain(..whole);
    }
    let _ = child.kill();
    let _ = child.wait();
}

#[cfg(target_os = "linux")]
fn linux_desktop_audio(dev: String, buf: Buf, stop: Arc<AtomicBool>, rate: u32, ch: u16) {
    use std::io::Read;
    let mut child = match sys_cmd("parec")
        .args([&format!("--device={dev}"), "--format=float32le", &format!("--rate={rate}"), &format!("--channels={ch}"), "--raw", "--latency-msec=20"])
        .stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn()
    {
        Ok(c) => c,
        Err(e) => { log_line(&format!("audio: desktop capture needs parec ({}): {e}", crate::linuxutil::install_cmd("pulseaudio-utils"))); return; }
    };
    log_line(&format!("audio: sound via parec {dev}"));
    let mut out = child.stdout.take().unwrap();
    let mut b = vec![0u8; 4096 * 4];
    let mut rest: Vec<u8> = Vec::new();
    while !stop.load(Ordering::Relaxed) {
        let n = match out.read(&mut b) { Ok(0) | Err(_) => break, Ok(n) => n };
        rest.extend_from_slice(&b[..n]);
        let whole = rest.len() / 4 * 4;
        {
            let mut q = buf.lock().unwrap();
            for c in rest[..whole].chunks_exact(4) { q.push_back(f32::from_le_bytes([c[0], c[1], c[2], c[3]])); }
            cap_queue(&mut q, rate, ch as usize);
        }
        rest.drain(..whole);
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// Device each capture is using right now: [desktop, mic, voice chat device] ("" = none / not started). health() compares them
/// with Windows' current defaults (headset switched off and on again, default speakers changed).
pub(super) static CAP_DEV: Mutex<[String; 3]> = Mutex::new([String::new(), String::new(), String::new()]);

/// unix time of the last default-device check (every 10 s)
#[cfg(windows)]
pub(super) static DEV_CHECKED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

// Linux returns early with its own capture; the cpal part is for Windows (and the compiler sees it as unreachable).
#[allow(unreachable_code)]
/// `slot`: 0 desktop, 1 mic, 2 a voice chat device (outdev.rs); `mic_name` = the chosen device, "" = the default
fn spawn_capture(slot: usize, mic_name: String, buf: Buf, stop: Arc<AtomicBool>, rate: u32, ch: u16) {
    let mic = slot == 1;
    CAP_DEV.lock().unwrap()[slot] = String::new();
    #[cfg(target_os = "linux")]
    {
        if mic { std::thread::spawn(move || linux_mic(mic_name, buf, stop, rate, ch)); }
        else {
            // a missing voice chat device stays silent: the default would put the desktop sound on the voice track too
            let Some(dev) = super::outdev::linux_monitor(&mic_name).or_else(|| (slot == 0).then(|| "@DEFAULT_MONITOR@".to_string())) else { return };
            std::thread::spawn(move || linux_desktop_audio(dev, buf, stop, rate, ch));
        }
        return;
    }
    std::thread::spawn(move || {
        let what = ["desktop", "mic", "voice chat device"][slot];
        // 8 Dec 2026: what the mic delivered - samples, whether any wasn't exactly 0, and how many make 10 s
        let (got, heard, need) = (Arc::new(std::sync::atomic::AtomicU64::new(0)), Arc::new(AtomicBool::new(false)), Arc::new(std::sync::atomic::AtomicU64::new(u64::MAX)));
        let (g, h) = (got.clone(), heard.clone());
        let res = (|| -> Result<cpal::Stream, String> {
            let host = cpal::default_host();
            let chosen = if !mic_name.is_empty() {
                let hit = |d: &cpal::Device| d.name().map_or(false, |n| n == mic_name);
                let d = if mic { host.input_devices().ok().and_then(|mut it| it.find(hit)) } else { host.output_devices().ok().and_then(|mut it| it.find(hit)) };
                if d.is_none() {
                    log_line(&format!("audio: {what} '{mic_name}' not found - {}", if slot == 2 { "the voice chat track stays silent until it's back".to_string() } else { format!("using the {} default", if cfg!(windows) { "Windows" } else { "system" }) }));
                }
                d
            } else {
                None
            };
            let dev = match chosen {
                Some(d) => Some(d),
                None if slot == 2 => None, // a missing voice chat device: silent, not the default (that's the desktop sound)
                None if mic => host.default_input_device(),
                None => host.default_output_device(),
            }
            .ok_or("no device")?;
            CAP_DEV.lock().unwrap()[slot] = dev.name().unwrap_or_default();
            let cfg = if mic { dev.default_input_config() } else { dev.default_output_config() }.map_err(err)?;
            log_line(&format!("audio: {what} '{}' {:?} {}Hz {}ch",
                dev.name().unwrap_or_default(), cfg.sample_format(), cfg.sample_rate().0, cfg.channels()));
            let (in_rate, cin, cout) = (cfg.sample_rate().0, cfg.channels() as usize, ch as usize);
            need.store(in_rate as u64 * cin as u64 * 10, Ordering::Relaxed);
            if in_rate != rate {
                log_line(&format!("audio: {what} resampling {in_rate} -> {rate} Hz"));
            }
            let errf = move |e: cpal::StreamError| {
                log_line(&format!("audio: {what} stream error: {e}"));
                // headset unplugged / wireless dongle off: this source stays silent until a restart picks the
                // (new) default device
                if matches!(e, cpal::StreamError::DeviceNotAvailable) {
                    ask_restart(&format!("audio: {what} device disappeared"));
                }
            };
            let b = buf.clone();
            let mut rs = Resampler::new(in_rate, rate, cin, cout);
            let mut tmp: Vec<f32> = Vec::new();
            let s = match cfg.sample_format() {
                cpal::SampleFormat::F32 => dev.build_input_stream(
                    &cfg.config(),
                    move |d: &[f32], _: &cpal::InputCallbackInfo| {
                        super::micwatch::note_level(d, &g, &h);
                        rs.push(d, &mut b.lock().unwrap())
                    },
                    errf, None),
                cpal::SampleFormat::I16 => dev.build_input_stream(
                    &cfg.config(),
                    move |d: &[i16], _: &cpal::InputCallbackInfo| {
                        tmp.clear();
                        tmp.extend(d.iter().map(|s| *s as f32 / 32768.0));
                        super::micwatch::note_level(&tmp, &g, &h);
                        rs.push(&tmp, &mut b.lock().unwrap());
                    },
                    errf, None),
                cpal::SampleFormat::I32 => dev.build_input_stream(
                    &cfg.config(),
                    move |d: &[i32], _: &cpal::InputCallbackInfo| {
                        tmp.clear();
                        tmp.extend(d.iter().map(|s| *s as f32 / 2147483648.0));
                        super::micwatch::note_level(&tmp, &g, &h);
                        rs.push(&tmp, &mut b.lock().unwrap());
                    },
                    errf, None),
                f => return Err(format!("unsupported sample format {f:?}")),
            }
            .map_err(err)?;
            s.play().map_err(err)?;
            Ok(s)
        })();
        match res {
            Ok(_stream) => {
                log_line(&format!("audio: {what} capture running"));
                let mut watch = super::micwatch::Watch::new(mic);
                let name = CAP_DEV.lock().unwrap()[1].clone();
                let mut own = Some(_stream);
                while !stop.load(Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_millis(200));
                    if watch.tick((got.load(Ordering::Relaxed), heard.load(Ordering::Relaxed), need.load(Ordering::Relaxed)), &name, &buf, rate, ch) {
                        own = None; // the voice-call stream feeds the queue now
                    }
                }
                watch.end();
                drop(own);
            }
            Err(e) => log_line(&format!("audio: {what} unavailable: {e}")),
        }
    });
}

/// One per-app capture (a process tree) feeding its own queue.
struct AppSrc {
    pid: u32,
    buf: Buf,
    stop: Arc<AtomicBool>,
    /// what to call the app in the editor ("Discord")
    name: String,
    /// the last second (unix time) it was heard
    heard: std::sync::atomic::AtomicU64,
}

/// All captures of one app track (e.g. several browsers on the Browser track).
type Group = Arc<Mutex<Vec<AppSrc>>>;

/// Extra tracks, in file order after mix/desktop/mic: a:3 game, a:4 voice chat, a:5 browsers, a:6 music apps
/// (a:6 since early Nov 2026 - older clips have 6 tracks, the editor and self-test handle both).
pub const APP_TRACKS: [&str; 4] = ["Game", "Voice chat", "Browser", "Music"];

/// Voice chat apps made for playing together. Their sound goes on the voice chat track, and one of them with a
/// microphone open counts as a call ("Games + voice calls"). Names are the program's, lower case, without ".exe".
/// The app called Root is left out: the board game Root has the same program name.
const VOICE_GAMING: &[&str] = &["discord", "discordcanary", "discordptb", "discorddevelopment", "discord-canary", "discord-ptb", "vesktop", "webcord",
    "legcord", "armcord", "equibop", "goofcord", "dorion", "ts3client_win64", "ts3client_win32", "ts3client_linux_amd64", "ts3client_linux_x86", "teamspeak",
    "teamspeak3", "teamspeak5", "teamspeak6", "mumble", "mumble-worker", "stoat", "stoat-desktop", "stoat-for-desktop", "revolt", "revolt-desktop", "fluxer", "fluxer-desktop",
    "fluxer-canary", "kook", "ventrilo", "guilded", "element", "element-desktop", "element-nightly", "cinny"];

/// Apps that also do calls. They are on the voice chat track only while they use the microphone (and CALL_TAIL after):
/// a message ping, a video in a chat or Steam's own sounds have no place on it, nor in "Only the apps below".
pub(super) const VOICE_OTHER: &[&str] = &["teams", "ms-teams", "msteams", "teams-for-linux", "zoom", "slack", "skype", "telegram", "telegram-desktop", "ayugram", "64gram",
    "signal", "signal-desktop", "whatsapp", "whatsapp.root", "zapzap", "viber", "line", "wechat", "weixin", "qq", "kakaotalk", "jami", "webex", "ciscocollabhost",
    "steamwebhelper"];

/// How long such an app stays on the track after it let go of the microphone: a muted call gives it back and takes it
/// again, and the track must not come and go with that.
pub const CALL_TAIL: Duration = Duration::from_secs(60);

const BROWSER_APPS: &[&str] = &["firefox", "firefox-bin", "firefox-esr", "chrome", "google-chrome", "chromium", "chromium-browser", "brave", "brave-browser",
    "msedge", "microsoft-edge", "opera", "opera_gx", "vivaldi", "vivaldi-bin", "librewolf", "zen", "zen-bin", "floorp", "waterfox", "thorium"];

/// music / media players (Spotify etc.): their own track, so music can be cut out or kept in the editor
const MUSIC_APPS: &[&str] = &["spotify", "applemusic", "itunes", "tidal", "tidal-hifi", "deezer", "qobuz", "amazon music", "musicbee", "foobar2000", "aimp", "winamp",
    "vlc", "mpv", "youtube music", "youtube music desktop app", "youtube-music", "youtube-music-desktop-app", "plexamp", "rhythmbox", "elisa", "strawberry",
    "clementine", "audacious", "amberol", "lollypop", "cider", "feishin", "spotube", "tauon", "quodlibet", "sonora"];

/// A program's name as people know it ("ts3client_win64.exe" -> "TeamSpeak").
pub(super) fn app_shown(program: &str) -> String {
    if let Some((_, n)) = super::myapps::my_app(program) { return n; }
    let p = super::myapps::alsa_app(program).unwrap_or(program).to_lowercase();
    let p = p.trim_end_matches(".exe");
    let known = [("discord", "Discord"), ("ts3client", "TeamSpeak"), ("teamspeak", "TeamSpeak"), ("mumble", "Mumble"), ("teams", "Teams"), ("ms-teams", "Teams"), ("msteams", "Teams"),
        ("zoom", "Zoom"), ("telegram", "Telegram"), ("ayugram", "Telegram"), ("64gram", "Telegram"), ("signal", "Signal"), ("whatsapp", "WhatsApp"), ("zapzap", "WhatsApp"),
        ("wechat", "WeChat"), ("weixin", "WeChat"), ("qq", "QQ"), ("kakaotalk", "KakaoTalk"), ("ciscocollabhost", "Webex"), ("steamwebhelper", "Steam"), ("element", "Element"),
        ("stoat", "Stoat"), ("revolt", "Revolt"), ("fluxer", "Fluxer"), ("kook", "KOOK"), ("firefox", "Firefox"), ("google-chrome", "Chrome"), ("chrome", "Chrome"), ("chromium", "Chromium"),
        ("brave", "Brave"), ("msedge", "Edge"), ("microsoft-edge", "Edge"), ("opera", "Opera"), ("vivaldi", "Vivaldi"), ("librewolf", "LibreWolf"), ("zen", "Zen"), ("applemusic", "Apple Music"),
        ("itunes", "iTunes"), ("tidal", "Tidal"), ("musicbee", "MusicBee"), ("aimp", "AIMP"), ("vlc", "VLC"), ("mpv", "mpv"), ("youtube", "YouTube Music")];
    if let Some((_, n)) = known.iter().find(|(k, _)| p == *k || p.strip_prefix(k).is_some_and(|r| r.starts_with(|c: char| !c.is_ascii_lowercase()) || *k == "discord")) {
        return n.to_string();
    }
    let mut c = p.chars();
    c.next().map(|f| f.to_uppercase().collect::<String>() + c.as_str()).unwrap_or_default()
}

/// When each app was heard on its track: (track, name) -> from-to times, joined over short pauses. A saved clip takes
/// the names from here, so the editor can say "Discord" instead of "Voice chat".
static HEARD: Mutex<std::collections::BTreeMap<(usize, String), Vec<(u64, u64)>>> = Mutex::new(std::collections::BTreeMap::new());

fn note_heard(now: u64, k: usize, name: &str) {
    let mut h = HEARD.lock().unwrap();
    let v = h.entry((k, name.to_string())).or_default();
    match v.last_mut() {
        Some(l) if now <= l.1 + 20 => l.1 = l.1.max(now),
        _ => v.push((now, now)),
    }
    // twelve hours: longer than any clip and any Record
    v.retain(|r| r.1 + 12 * 3600 > now);
}

/// The apps heard on a track between two times, the one heard longest first (three at most).
pub(super) fn heard_names(k: usize, from: u64, to: u64) -> Vec<String> {
    let h = HEARD.lock().unwrap();
    let mut v: Vec<(u64, String)> = h.iter().filter(|((t, n), _)| *t == k && !n.is_empty())
        .map(|((_, n), r)| (r.iter().filter(|r| r.1 >= from && r.0 <= to).map(|r| r.1.min(to) - r.0.max(from) + 1).sum(), n.clone()))
        .filter(|(s, _)| *s > 0).collect();
    v.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
    v.into_iter().take(3).map(|(_, n)| n).collect()
}

/// Which app track a program belongs on (1 voice chat, 2 browsers, 3 music).
pub(super) fn app_group(program: &str) -> Option<usize> {
    let p = program.to_lowercase();
    let p = p.trim_end_matches(".exe");
    if let Some((k, _)) = super::myapps::my_app(p) {
        Some(k) // you chose its track
    } else if VOICE_GAMING.contains(&p) || VOICE_OTHER.contains(&p) {
        Some(1)
    } else if BROWSER_APPS.contains(&p) {
        Some(2)
    } else if MUSIC_APPS.contains(&p) {
        Some(3)
    } else {
        None
    }
}

/// Every ~2 s: works out which processes are the game / voice chat / browsers and starts or
/// stops a per-app loopback capture for each (whole process tree).
#[cfg(windows)]
fn app_supervisor(groups: [Group; 4], stop: Arc<AtomicBool>, rate: u32, ch: u16) {
    std::thread::spawn(move || {
        let mut game: Option<u32> = None;
        let mut tick = 0u32;
        let mut failed: std::collections::HashSet<u32> = Default::default();
        // when each call app (VOICE_OTHER) last used the microphone, and where each voice app plays
        let mut called: std::collections::HashMap<u32, Instant> = Default::default();
        let mut voice_at: std::collections::HashMap<u32, bool> = Default::default();
        while !stop.load(Ordering::Relaxed) {
            let procs = crate::winutil::processes();
            let alive = |pid: u32| procs.iter().any(|p| p.0 == pid);
            // game: the game in front; kept while it runs and no other game takes over
            if let Some((pid, stem, title)) = crate::winutil::foreground_pid() {
                if !is_echo_process(pid) && game_name(&stem, &title, crate::winutil::foreground_fullscreen()).is_some() {
                    game = Some(pid);
                }
            }
            if game.is_some_and(|g| !alive(g)) {
                game = None;
                super::gamevoice::watch(&[], &[]); // no game: the mix takes nothing from desktop for it
            }
            // root processes of a set of exes (child processes are included by the capture)
            let of: Vec<Option<usize>> = procs.iter().map(|p| app_group(&p.2)).collect();
            let roots = |k: usize| -> Vec<u32> {
                procs.iter()
                    .zip(&of)
                    .filter(|(_, g)| **g == Some(k))
                    .map(|(p, _)| p)
                    .filter(|p| !procs.iter().zip(&of).any(|(q, g)| q.0 == p.1 && *g == Some(k)))
                    .map(|p| p.0)
                    .collect()
            };
            let mut want: [Vec<u32>; 4] = [game.into_iter().collect(), roots(1), roots(2), roots(3)];
            // call apps only while they are in a call
            let mut call_only = want[1].clone();
            call_only.retain(|r| procs.iter().any(|p| p.0 == *r && call_only_app(&p.2, "").is_some()));
            if !call_only.is_empty() {
                // every second round: Steam is always open on most gaming PCs
                let mics = if tick % 2 == 0 { crate::winutil::capture_session_pids().unwrap_or_default() } else { vec![] };
                for &r in &call_only {
                    if !mics.is_empty() && process_tree(&procs, r).iter().any(|p| mics.contains(p)) {
                        called.insert(r, Instant::now());
                    }
                }
                want[1].retain(|r| !call_only.contains(r) || called.get(r).is_some_and(|t| t.elapsed() < CALL_TAIL));
            }
            called.retain(|r, _| call_only.contains(r));
            // an app that is also the game in front (unlikely) stays on the Game track only
            let g0 = want[0].clone();
            for w in &mut want[1..] {
                w.retain(|p| !g0.contains(p));
            }
            let by_device = !super::outdev::voice().is_empty(); // voice chat from a device: track 4 isn't by app
            if by_device { want[1].clear(); }
            // which output device each app plays to: one look at the audio sessions every ~6 s (every 2 s until
            // each running app was heard once). Only while it plays - a quiet app keeps its last answer.
            tick = tick.wrapping_add(1);
            let unknown = (0..4).any(|k| !want[k].is_empty() && super::appmarks::unknown(k));
            if (unknown || tick % 3 == 0) && want.iter().any(|w| !w.is_empty()) {
                if let Some(seen) = crate::winutil::audio_sessions(&super::outdev::desktop()) {
                    let now = now_ms();
                    super::gamevoice::watch(&want[0].first().map(|g| process_tree(&procs, *g)).unwrap_or_default(), &seen); // GitHub #7
                    for (k, roots) in want.iter().enumerate() {
                        if roots.is_empty() {
                            continue;
                        }
                        if k == 1 {
                            let apps: Vec<(u32, Vec<u32>)> = roots.iter().map(|r| (*r, process_tree(&procs, *r))).collect();
                            let Some(off) = voice_off_device(&apps, &seen, &mut voice_at) else { continue };
                            super::appmarks::set_app_device(k, off, now);
                            continue;
                        }
                        // the app's whole process tree (Discord plays from a child process)
                        let mut tree: Vec<u32> = roots.clone();
                        let mut i = 0;
                        while i < tree.len() {
                            let p = tree[i];
                            tree.extend(procs.iter().filter(|q| q.1 == p && q.0 != p).map(|q| q.0));
                            i += 1;
                            if tree.len() > 500 { break; }
                        }
                        let on = seen.iter().any(|&(pid, def)| def && tree.contains(&pid));
                        let off = !on && seen.iter().any(|&(pid, def)| !def && tree.contains(&pid));
                        if !on && !off {
                            continue;
                        }
                        super::appmarks::set_app_device(k, off, now);
                    }
                }
            }
            for (k, g) in groups.iter().enumerate() {
                if k == 1 && by_device { continue; }
                let mut list = g.lock().unwrap();
                list.retain(|s| {
                    let keep = want[k].contains(&s.pid) && !s.stop.load(Ordering::Relaxed);
                    if !keep {
                        s.stop.store(true, Ordering::Relaxed);
                    }
                    keep
                });
                for &pid in &want[k] {
                    if list.iter().any(|s| s.pid == pid) || failed.contains(&pid) {
                        continue;
                    }
                    let name = procs.iter().find(|p| p.0 == pid).map(|p| p.2.clone()).unwrap_or_default();
                    let src = AppSrc { pid, buf: Arc::new(Mutex::new(VecDeque::new())), stop: Arc::new(AtomicBool::new(false)), name: app_shown(&name), heard: Default::default() };
                    let (b, st, all) = (src.buf.clone(), src.stop.clone(), stop.clone());
                    let what = APP_TRACKS[k];
                    log_line(&format!("audio: {what} track <- {name} (pid {pid})"));
                    std::thread::spawn(move || {
                        let st2 = st.clone();
                        let r = crate::winutil::app_loopback(pid, rate, ch, st.clone(), |x| {
                            if all.load(Ordering::Relaxed) { st2.store(true, Ordering::Relaxed); }
                            let mut q = b.lock().unwrap();
                            q.extend(x.iter().copied());
                            cap_queue(&mut q, rate, ch as usize);
                        });
                        if let Err(e) = r {
                            log_line(&format!("audio: {what} capture of pid {pid} failed: {e}"));
                        }
                        st.store(true, Ordering::Relaxed); // supervisor drops it
                    });
                    list.push(src);
                }
                // a capture that ended by itself (error) is not retried for the same pid
                for s in list.iter() {
                    if s.stop.load(Ordering::Relaxed) {
                        failed.insert(s.pid);
                    }
                }
            }
            for _ in 0..20 {
                if stop.load(Ordering::Relaxed) { break; }
                std::thread::sleep(Duration::from_millis(100));
            }
        }
        for g in &groups {
            for s in g.lock().unwrap().iter() {
                s.stop.store(true, Ordering::Relaxed);
            }
        }
    });
}

/// Linux: the same 4 app tracks from PipeWire / PulseAudio. Every ~2 s the playback streams ("sink inputs")
/// are listed with pactl and sorted onto the tracks by their app (binary / name / process); each one is
/// recorded on its own with `parec --monitor-stream=<index>` (only listens - what you hear is unchanged).
/// AppSrc.pid holds the stream index here.
#[cfg(target_os = "linux")]
fn app_supervisor(groups: [Group; 4], stop: Arc<AtomicBool>, rate: u32, ch: u16) {
    std::thread::spawn(move || {
        let mut said_missing = false;
        let mut logged: std::collections::HashSet<u32> = Default::default();
        let mut called: std::collections::HashMap<String, Instant> = Default::default(); // call apps: last used the mic
        while !stop.load(Ordering::Relaxed) {
            let streams = linux_sink_inputs();
            if streams.is_none() && !said_missing {
                said_missing = true;
                log_line(&format!("audio: per-app tracks need pactl + parec ({})", crate::linuxutil::install_cmd("pulseaudio-utils")));
            }
            let streams = streams.unwrap_or_default();
            // the game and everything it started (Wine / Proton games play sound from their own process)
            let game = linux_game();
            let game_pids: Vec<u32> = match &game { Some((_, pid, _)) => linux_process_tree(*pid), None => Vec::new() };
            // a Java game in a Flatpak launcher reports its sandbox pid (or none), so the pid can't match: go by "java"
            let java_game = game.as_ref().is_some_and(|(n, _, exe)| linux_is_java_game(n, exe));
            let mut want: [Vec<u32>; 4] = Default::default();
            let by_device = !super::outdev::voice().is_empty();
            // call apps (VOICE_OTHER) only while they are in a call
            if streams.iter().any(|s| call_only_app(&s.binary, &s.name).is_some()) {
                for s in linux_mic_users() {
                    if let Some(a) = call_only_app(&s.binary, &s.name) { called.insert(a, Instant::now()); }
                }
            }
            for s in &streams {
                let k = if s.pid.is_some_and(|p| game_pids.contains(&p)) || (java_game && s.is_java()) { 0 } else if let Some(k) = linux_app_group(&s.binary, &s.name) { k } else { continue };
                if k == 1 && by_device { continue; } // voice chat from a device (outdev.rs)
                if k == 1 && call_only_app(&s.binary, &s.name).is_some_and(|a| !called.get(&a).is_some_and(|t| t.elapsed() < CALL_TAIL)) { continue; }
                want[k].push(s.index);
                if logged.insert(s.index) {
                    log_line(&format!("audio: {} track <- {} (stream {}{})", APP_TRACKS[k], if s.binary.is_empty() { &s.name } else { &s.binary }, s.index,
                        s.pid.map(|p| format!(", pid {p}")).unwrap_or_default()));
                }
            }
            for (k, g) in groups.iter().enumerate() {
                if k == 1 && by_device { continue; }
                let mut list = g.lock().unwrap();
                list.retain(|s| {
                    let keep = want[k].contains(&s.pid) && !s.stop.load(Ordering::Relaxed);
                    if !keep { s.stop.store(true, Ordering::Relaxed); }
                    keep
                });
                for &idx in &want[k] {
                    if list.iter().any(|s| s.pid == idx) { continue; }
                    let name = streams.iter().find(|s| s.index == idx).map(|s| app_shown(if app_group(&s.binary).is_some() || s.name.is_empty() { &s.binary } else { &s.name })).unwrap_or_default();
                    let src = AppSrc { pid: idx, buf: Arc::new(Mutex::new(VecDeque::new())), stop: Arc::new(AtomicBool::new(false)), name, heard: Default::default() };
                    let (b, st, all) = (src.buf.clone(), src.stop.clone(), stop.clone());
                    std::thread::spawn(move || linux_stream_capture(idx, b, st, all, rate, ch));
                    list.push(src);
                }
            }
            for _ in 0..20 {
                if stop.load(Ordering::Relaxed) { break; }
                std::thread::sleep(Duration::from_millis(100));
            }
        }
        for g in &groups {
            for s in g.lock().unwrap().iter() { s.stop.store(true, Ordering::Relaxed); }
        }
    });
}

#[cfg(not(any(windows, target_os = "linux")))]
fn app_supervisor(_: [Group; 4], _: Arc<AtomicBool>, _: u32, _: u16) {}

#[cfg(target_os = "linux")]
pub(super) struct LinuxStream { pub(super) index: u32, pub(super) pid: Option<u32>, pub(super) binary: String, pub(super) name: String, node: String }

#[cfg(target_os = "linux")]
impl LinuxStream {
    fn is_java(&self) -> bool {
        [&self.binary, &self.node].iter().any(|x| x.eq_ignore_ascii_case("java") || x.eq_ignore_ascii_case("javaw"))
    }
}

/// The game in front is Minecraft or another Java game (its sound streams are then named "java").
#[cfg(target_os = "linux")]
fn linux_is_java_game(name: &str, exe: &str) -> bool {
    let stem = Path::new(exe).file_stem().map(|x| x.to_string_lossy().to_lowercase()).unwrap_or_default();
    name.eq_ignore_ascii_case("minecraft") || stem == "java" || stem == "javaw"
}

/// Playback streams from `pactl list sink-inputs` (text output: works with PulseAudio and pipewire-pulse,
/// old and new pactl). None = pactl missing / no sound server.
#[cfg(target_os = "linux")]
pub(super) fn linux_sink_inputs() -> Option<Vec<LinuxStream>> {
    let o = sys_cmd("pactl").env("LC_ALL", "C").args(["list", "sink-inputs"]).stdin(Stdio::null()).stderr(Stdio::null()).output().ok()?;
    if !o.status.success() { return None; }
    Some(parse_sink_inputs(&String::from_utf8_lossy(&o.stdout)))
}

/// Programs that record from a microphone right now.
#[cfg(target_os = "linux")]
fn linux_mic_users() -> Vec<LinuxStream> {
    match sys_cmd("pactl").env("LC_ALL", "C").args(["list", "source-outputs"]).stdin(Stdio::null()).stderr(Stdio::null()).output() {
        Ok(o) if o.status.success() => parse_sink_inputs(&String::from_utf8_lossy(&o.stdout)),
        _ => Vec::new(),
    }
}

/// A voice chat app (Discord, TeamSpeak, Mumble...) is in a call = it has a microphone open right now. For
/// "Games + voice calls" (only_while_game). Linux: `pactl list source-outputs`; Windows: an active capture session
/// of one of them. Cheap: one pactl call / one pass over the input devices.
pub fn discord_call() -> bool {
    #[cfg(target_os = "linux")]
    {
        linux_mic_users().iter().any(|s| is_call_app(&s.binary) || is_call_name(&s.name) || call_only_app(&s.binary, &s.name).is_some())
    }
    #[cfg(windows)]
    {
        let Some(pids) = crate::winutil::capture_session_pids() else { return false };
        if pids.is_empty() {
            return false;
        }
        call_in(&crate::winutil::processes(), &pids)
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    false
}

/// "discord.exe", "DiscordCanary.exe", "ts3client_win64.exe", "mumble"…
#[allow(dead_code)]
pub(super) fn is_call_app(program: &str) -> bool {
    let p = program.to_lowercase();
    let p = p.trim_end_matches(".exe");
    p.starts_with("discord") || p.starts_with("ts3client") || VOICE_GAMING.contains(&p)
}

/// An app of VOICE_OTHER (its key: the same app gives the same one for its sound and its microphone).
#[allow(dead_code)]
fn call_only_app(program: &str, name: &str) -> Option<String> {
    let p = program.to_lowercase();
    let p = p.trim_end_matches(".exe");
    if VOICE_OTHER.contains(&p) {
        return Some(p.to_string());
    }
    let n = name.to_lowercase();
    ["zoom voiceengine", "telegram desktop", "telegram", "signal", "skype", "zapzap"].contains(&n.as_str()).then_some(n)
}

/// The processes of an app: `root` and everything it started.
#[allow(dead_code)]
fn process_tree(procs: &[(u32, u32, String)], root: u32) -> Vec<u32> {
    let mut tree = vec![root];
    let mut i = 0;
    while i < tree.len() && tree.len() < 500 {
        let p = tree[i];
        for q in procs {
            if q.1 == p && !tree.contains(&q.0) { tree.push(q.0); }
        }
        i += 1;
    }
    tree
}

/// Is one of the voice apps using the microphone? `mics` = the processes that do. An app's microphone can sit in a
/// helper it started (WhatsApp and Teams use a web view), so the programs above it count too - except for browsers
/// and games started from a chat app, which have a name of their own.
#[allow(dead_code)]
fn call_in(procs: &[(u32, u32, String)], mics: &[u32]) -> bool {
    mics.iter().any(|&m| {
        let Some(me) = procs.iter().find(|p| p.0 == m) else { return false };
        if is_call_app(&me.2) || call_only_app(&me.2, "").is_some() {
            return true;
        }
        if me.2 != "msedgewebview2.exe" {
            return false;
        }
        let mut at = me.1;
        for _ in 0..6 {
            let Some(up) = procs.iter().find(|p| p.0 == at) else { return false };
            if is_call_app(&up.2) || call_only_app(&up.2, "").is_some() {
                return true;
            }
            at = up.1;
        }
        false
    })
}

/// Does the voice chat track play to another device than the recorded one? `seen` = (process, on the recorded device)
/// of everything playing now, `apps` = every voice app with its processes, `last` = each app's last answer (kept while
/// it is quiet, gone with the app). One app off the recorded device is enough: a missing voice is worse than another
/// app's sound twice. None = none of them was heard yet.
#[allow(dead_code)]
fn voice_off_device(apps: &[(u32, Vec<u32>)], seen: &[(u32, bool)], last: &mut std::collections::HashMap<u32, bool>) -> Option<bool> {
    last.retain(|root, _| apps.iter().any(|a| a.0 == *root));
    for (root, tree) in apps {
        let on = seen.iter().any(|(pid, def)| *def && tree.contains(pid));
        let off = !on && seen.iter().any(|(pid, def)| !*def && tree.contains(pid));
        if on || off {
            last.insert(*root, off);
        }
    }
    (!last.is_empty()).then(|| last.values().any(|off| *off))
}

/// The same by the name an app gives its sound stream (Flatpak and Wine programs often hide their file name).
#[allow(dead_code)]
fn is_call_name(name: &str) -> bool {
    let n = name.to_lowercase();
    ["discord", "teamspeak", "ts3client", "mumble", "vesktop"].iter().any(|x| n.contains(x)) || ["stoat", "revolt", "fluxer", "element", "kook"].iter().any(|x| n == *x)
}

#[cfg(target_os = "linux")]
fn parse_sink_inputs(text: &str) -> Vec<LinuxStream> {
    let mut out: Vec<LinuxStream> = Vec::new();
    // properties look like:   application.process.binary = "firefox"
    let prop = |l: &str, key: &str| -> Option<String> {
        let rest = l.trim().strip_prefix(key)?.trim_start().strip_prefix('=')?.trim();
        Some(rest.trim_matches('"').to_string())
    };
    for l in text.lines() {
        // also reads `pactl list source-outputs` (programs using a mic: Discord in a call)
        if let Some(n) = l.trim().strip_prefix("Sink Input #").or_else(|| l.trim().strip_prefix("Source Output #")) {
            if let Ok(index) = n.trim().parse() { out.push(LinuxStream { index, pid: None, binary: String::new(), name: String::new(), node: String::new() }); }
            continue;
        }
        let Some(s) = out.last_mut() else { continue };
        if let Some(v) = prop(l, "application.process.id") { s.pid = v.parse().ok(); }
        else if let Some(v) = prop(l, "application.process.binary") { s.binary = v; }
        else if let Some(v) = prop(l, "application.name") { s.name = v; }
        else if let Some(v) = prop(l, "node.name") { s.node = v; }
    }
    // Echo's own sounds (save / bookmark beeps) and capture helpers are never an app track
    out.retain(|s| !matches!(s.binary.as_str(), "echo" | "echo-clips" | "parec" | "pw-play" | "paplay"));
    out
}

/// Which app track a stream belongs on (1 voice chat, 2 browsers, 3 music), from its binary or app name.
#[cfg(target_os = "linux")]
pub(super) fn linux_app_group(binary: &str, name: &str) -> Option<usize> {
    if let Some(k) = super::myapps::my_stream(binary, name) { return Some(k); }
    let n = name.to_lowercase();
    if is_call_app(binary) || is_call_name(&n) || call_only_app(binary, &n).is_some() {
        return Some(1);
    }
    if let Some(k) = app_group(binary) {
        return Some(k);
    }
    if ["firefox", "chromium", "google chrome", "brave", "microsoft edge", "vivaldi", "librewolf", "zen"].iter().any(|x| n == *x) { return Some(2); }
    if ["spotify", "vlc media player", "rhythmbox", "elisa", "strawberry", "tidal", "deezer", "cider", "amberol"].iter().any(|x| n == *x) { return Some(3); }
    super::myapps::alsa_app(name).and_then(app_group) // "PipeWire ALSA [spotify]" names the program
}

/// `pid` and all its child processes (from /proc/<pid>/stat parent ids).
#[cfg(target_os = "linux")]
pub(super) fn linux_process_tree(pid: u32) -> Vec<u32> {
    let mut parent: Vec<(u32, u32)> = Vec::new();
    if let Ok(rd) = fs::read_dir("/proc") {
        for e in rd.flatten() {
            let Ok(p) = e.file_name().to_string_lossy().parse::<u32>() else { continue };
            let Ok(st) = fs::read_to_string(e.path().join("stat")) else { continue };
            // "pid (comm) state ppid ..." - comm can contain spaces / brackets: read after the last ')'
            let Some(rest) = st.rfind(')').map(|i| &st[i + 1..]) else { continue };
            if let Some(pp) = rest.split_whitespace().nth(1).and_then(|x| x.parse().ok()) { parent.push((p, pp)); }
        }
    }
    let mut tree = vec![pid];
    let mut i = 0;
    while i < tree.len() && tree.len() < 4096 {
        let p = tree[i];
        for &(c, pp) in &parent { if pp == p && !tree.contains(&c) { tree.push(c); } }
        i += 1;
    }
    tree
}

/// Records one playback stream (sink input) into `buf` until it's not wanted or the stream ends.
#[cfg(target_os = "linux")]
fn linux_stream_capture(idx: u32, buf: Buf, st: Arc<AtomicBool>, all: Arc<AtomicBool>, rate: u32, ch: u16) {
    use std::io::Read;
    let mut child = match sys_cmd("parec")
        .args([&format!("--monitor-stream={idx}"), "--format=float32le", &format!("--rate={rate}"), &format!("--channels={ch}"), "--raw", "--latency-msec=20",
            "--client-name=Echo", "--stream-name=Echo app track"])
        .stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn()
    {
        Ok(c) => c,
        Err(e) => { log_line(&format!("audio: could not record stream {idx}: {e}")); st.store(true, Ordering::Relaxed); return; }
    };
    let mut out = child.stdout.take().unwrap();
    // a reader thread, so a quiet stream (no data) can still be stopped at once
    let (b2, st2) = (buf.clone(), st.clone());
    let reader = std::thread::spawn(move || {
        let mut b = vec![0u8; 4096 * 4];
        let mut rest: Vec<u8> = Vec::new();
        loop {
            let n = match out.read(&mut b) { Ok(0) | Err(_) => break, Ok(n) => n };
            rest.extend_from_slice(&b[..n]);
            let whole = rest.len() / 4 * 4;
            {
                let mut q = b2.lock().unwrap();
                for c in rest[..whole].chunks_exact(4) { q.push_back(f32::from_le_bytes([c[0], c[1], c[2], c[3]])); }
                cap_queue(&mut q, rate, ch as usize);
            }
            rest.drain(..whole);
        }
        st2.store(true, Ordering::Relaxed);   // stream ended: the supervisor drops it
    });
    while !st.load(Ordering::Relaxed) && !all.load(Ordering::Relaxed) {
        std::thread::sleep(Duration::from_millis(100));
    }
    st.store(true, Ordering::Relaxed);
    let _ = child.kill();
    let _ = child.wait();
    let _ = reader.join();
}

/// live mixer settings: per-app volume (f32 bits) and "mix only these apps"
static APP_VOL: [AtomicU32; 4] = [AtomicU32::new(0x3f80_0000), AtomicU32::new(0x3f80_0000), AtomicU32::new(0x3f80_0000), AtomicU32::new(0x3f80_0000)];

static MIX_APPS: AtomicBool = AtomicBool::new(false);

static MIX_INC: [AtomicBool; 4] = [AtomicBool::new(true), AtomicBool::new(true), AtomicBool::new(false), AtomicBool::new(false)];

static MIC_MONO: AtomicBool = AtomicBool::new(false);

/// clip track numbers (a:3 game .. a:6 music) of the apps playing to another device than the recorded one
pub(super) fn off_device_tracks() -> Vec<u32> {
    if MIX_APPS.load(Ordering::Relaxed) {
        return vec![]; // "only these apps" mixes from the app tracks already
    }
    super::appmarks::off_tracks()
}

/// the mic is added to the mix by ffmpeg (after the noise filter), not here
pub(super) static MIX_NO_MIC: AtomicBool = AtomicBool::new(false);

/// The recorder ffmpeg's audio work, for the perf numbers (prototype specs.rs "aud"): "48000 Hz, 2 ch, 3 tracks, no
/// mic filter". 22 Nov 2026: one PC (RTX 4070 SUPER) had ~10 % CPU + ~500 MB in this ffmpeg, while copying the video
/// costs almost nothing - its audio graph (mic filter per sample, 7 tracks, a 7.1 / 192 kHz device) is the suspect.
pub static AUDIO_SETUP: Mutex<String> = Mutex::new(String::new());

pub(super) fn set_mixer(c: &Settings) {
    *NOT_GAMES.lock().unwrap() = c.not_games.iter().map(|n| n.to_lowercase()).collect();
    super::mygames::set_my_games(c);
    super::myapps::set_my_apps(c);
    for (i, v) in [c.vol_game, c.vol_discord, c.vol_browser, c.vol_music].iter().enumerate() {
        APP_VOL[i].store(v.clamp(0.0, 2.0).to_bits(), Ordering::Relaxed);
    }
    MIX_APPS.store(c.mix_mode == "apps" && c.app_tracks, Ordering::Relaxed);
    for (i, b) in [c.mix_game, c.mix_discord, c.mix_browser, c.mix_music].iter().enumerate() {
        MIX_INC[i].store(*b, Ordering::Relaxed);
    }
    MIC_MONO.store(c.mic_mono, Ordering::Relaxed);
}

pub static PTT_ON: AtomicBool = AtomicBool::new(false);

pub static PTT_HELD: AtomicBool = AtomicBool::new(false);

/// push-to-talk key `i` went down (true) / up: its bit in `bits` (the hotkey files keep one per key); true while any
/// of them is held - letting go of one key while another is still down keeps the mic open (8 Dec 2026)
pub fn ptt_bit(bits: &std::sync::atomic::AtomicU8, i: usize, down: bool) -> bool {
    let bit = 1u8 << i;
    let now = if down { bits.fetch_or(bit, Ordering::Relaxed) | bit } else { bits.fetch_and(!bit, Ordering::Relaxed) & !bit };
    now != 0
}

/// RNNoise model for the mic noise filter (downloaded once); None = use ffmpeg's afftdn instead.
pub(super) fn denoise_model() -> Option<PathBuf> {
    let p = app_dir().join("rnnoise-sh.rnnn");
    if fs::metadata(&p).map_or(false, |m| m.len() > 1000) {
        return Some(p);
    }
    let _ = fs::create_dir_all(app_dir());
    match download_checked("https://raw.githubusercontent.com/GregorR/rnnoise-models/master/somnolent-hogwash-2018-09-01/sh.rnnn", &p,
        "sha256:70bb6685eb0c2a1d18e2918dca3fbfbd39317010b1802eb1b6ea73a92f3fdec0") {
        Ok(()) => Some(p),
        Err(e) => { log_line(&format!("audio: noise model download failed ({e}), using afftdn")); None }
    }
}

/// Hands the sound to ffmpeg on its own thread. Before, the loop that collects the sound also wrote it, so when ffmpeg
/// read slowly for a moment (a log from 1 Dec 2026, RTX 4060: up to 4 s, over 300 times in an hour) the loop stood
/// still, its 0.3 s queues overflowed and the clips got gaps. Now up to MAX_WAIT seconds wait here and nothing is lost.
struct Writer {
    q: Arc<(Mutex<(VecDeque<Vec<u8>>, usize, bool)>, std::sync::Condvar)>,
    cap: usize,
    bps: usize,
}

impl Writer {
    const MAX_WAIT: usize = 8;

    fn new(mut out: ChildStdin, bytes_per_sec: usize) -> Writer {
        let q: Arc<(Mutex<(VecDeque<Vec<u8>>, usize, bool)>, std::sync::Condvar)> = Arc::new((Mutex::new((VecDeque::new(), 0, false)), std::sync::Condvar::new()));
        let q2 = q.clone();
        std::thread::spawn(move || {
            let (m, cv) = &*q2;
            let mut slow_since: Option<Instant> = None;
            let mut worst = 0usize;
            let mut last_log = Instant::now() - Duration::from_secs(60);
            loop {
                let chunk = {
                    let mut g = m.lock().unwrap();
                    while g.0.is_empty() && !g.2 {
                        g = cv.wait(g).unwrap();
                    }
                    if g.2 && g.0.is_empty() {
                        return;
                    }
                    let waiting = g.1;
                    worst = worst.max(waiting);
                    let c = g.0.pop_front().unwrap();
                    g.1 -= c.len();
                    // more than half a second waiting = ffmpeg reads slowly; said once per 10 s with the worst wait
                    if waiting > bytes_per_sec / 2 {
                        slow_since.get_or_insert_with(Instant::now);
                    } else if let Some(t) = slow_since.take() {
                        if last_log.elapsed() > Duration::from_secs(10) {
                            log_line(&format!("audio: ffmpeg read the sound slowly for {:.1} s (up to {} ms waiting, kept - nothing lost)",
                                t.elapsed().as_secs_f64(), worst * 1000 / bytes_per_sec.max(1)));
                            last_log = Instant::now();
                        }
                        worst = 0;
                    }
                    c
                };
                let t = Instant::now();
                if out.write_all(&chunk).is_err() {
                    let mut g = m.lock().unwrap();
                    g.2 = true; // ffmpeg exited
                    return;
                }
                // one write stuck for a second or more = ffmpeg stopped reading (disk, a busy PC); counted in hiccups.rs
                let ms = t.elapsed().as_millis() as u64;
                crate::hiccups::note("audio-pipe", ms, 1000, log_line, || format!("audio: one write of sound to ffmpeg took {ms} ms (ffmpeg stopped reading for a moment; the sound waited in memory)"));
                AUDIO_WROTE_AT.store(now_ms(), Ordering::Relaxed);
            }
        });
        Writer { q, cap: bytes_per_sec * Self::MAX_WAIT, bps: bytes_per_sec.max(1) }
    }

    /// false once ffmpeg is gone
    fn push(&mut self, chunk: Vec<u8>) -> bool {
        let (m, cv) = &*self.q;
        let mut g = m.lock().unwrap();
        if g.2 {
            return false;
        }
        g.1 += chunk.len();
        g.0.push_back(chunk);
        // ffmpeg stuck for longer than MAX_WAIT: the oldest sound goes, so memory stays small (the restart check
        // in the recorder notices a real hang)
        let (q, n, _) = &mut *g;
        let gone = super::sounddrop::drop_oldest(q, n, self.cap); // + asks for a restart (sounddrop.rs)
        drop(g);
        cv.notify_one();
        // once a minute with the total: a stuck ffmpeg wrote this line every few ms, and it pushed everything else
        // out of a sent log (Dec 2026)
        if gone > 0 {
            static DROPPED: (std::sync::atomic::AtomicU64, std::sync::atomic::AtomicU64) = (std::sync::atomic::AtomicU64::new(0), std::sync::atomic::AtomicU64::new(0));
            let ms = DROPPED.0.fetch_add((gone * 1000 / self.bps) as u64, Ordering::Relaxed) + (gone * 1000 / self.bps) as u64;
            if now_ms().saturating_sub(DROPPED.1.load(Ordering::Relaxed)) >= 60_000 {
                DROPPED.1.store(now_ms(), Ordering::Relaxed);
                DROPPED.0.store(0, Ordering::Relaxed);
                log_line(&format!("audio: ffmpeg didn't read the sound for over {} s - {ms} ms dropped (written once a minute)", Self::MAX_WAIT));
            }
        }
        true
    }
}

impl Drop for Writer {
    fn drop(&mut self) {
        let (m, cv) = &*self.q;
        m.lock().unwrap().2 = true;
        cv.notify_one();
    }
}

pub(super) fn audio_thread(out: ChildStdin, stop: Arc<AtomicBool>, rate: u32, ch: u16, start: Instant, wall_paced: bool,
                desktop: bool, mic: bool, mic_name: String, vols: Arc<[AtomicU32; 2]>, apps: bool) {
    PERF_TIDS[1].store(os_thread_id(), Ordering::Relaxed);
    let bd: Buf = Arc::new(Mutex::new(VecDeque::new()));
    let bm: Buf = Arc::new(Mutex::new(VecDeque::new()));
    if desktop {
        spawn_capture(0, super::outdev::desktop(), bd.clone(), stop.clone(), rate, ch);
    }
    if mic {
        spawn_capture(1, mic_name.clone(), bm.clone(), stop.clone(), rate, ch);
    }
    let groups: [Group; 4] = Default::default();
    if super::outdev::voice().is_empty() { super::appmarks::forget_voice_device(); }
    if apps {
        app_supervisor(groups.clone(), stop.clone(), rate, ch);
        // GitHub #6: a voice chat device (outdev.rs) is the whole Voice chat track; the supervisor leaves track 4 alone
        let dev = super::outdev::voice();
        if !dev.is_empty() {
            let src = AppSrc { pid: 0, buf: Arc::new(Mutex::new(VecDeque::new())), stop: Arc::new(AtomicBool::new(false)), name: super::outdev::shown_name(&dev), heard: Default::default() };
            spawn_capture(2, dev, src.buf.clone(), stop.clone(), rate, ch);
            groups[1].lock().unwrap().push(src);
            if let Some(off) = super::outdev::voice_off() { super::appmarks::set_app_device(1, off, now_ms()); }
        }
    }
    let ch = ch as usize;
    // 16-bit samples: mix, desktop, mic, and the four app tracks when they're on
    let mut writer = Writer::new(out, rate as usize * ch * (3 + if apps { 4 } else { 0 }) * 2);
    let max_buffered = rate as usize * 3 / 10 * ch; // keep at most 300 ms queued (whole frames)
    let mut last_slow_log = Instant::now() - Duration::from_secs(60);
    let skipped = std::cell::Cell::new(0usize); // frames skipped by backlog_skip since the last log line
    let mut last_skip_log = Instant::now();
    let mut last_drift_log = Instant::now() - Duration::from_secs(600);
    let mut written: u64 = 0; // frames
    let mut gain = 1.0f32; // mic gate, ramped to avoid clicks
    let mut primed: std::collections::HashMap<usize, bool> = std::collections::HashMap::new();
    let prime = rate as usize * ch as usize * 40 / 1000; // 40 ms
    // ffmpeg starts the picture's clock at its first packet and the sound's at its first sample, so the sound counts
    // from that first packet. Before (up to 2.0.38-beta.3), the time the encoder took to start stayed in every clip as
    // sound after the picture until the next restart: ~0.3 s on most PCs, a whole second on a GTX 1660 Super.
    let mut start = start;
    if wall_paced {
        let waited = Instant::now();
        start = loop {
            if stop.load(Ordering::Relaxed) { return; }
            if let Some(t) = *super::FIRST_PICTURE.lock().unwrap() { break t; }
            if waited.elapsed() > Duration::from_secs(15) {
                log_line("audio: no picture after 15 s - the sound starts without it");
                break Instant::now();
            }
            std::thread::sleep(Duration::from_millis(5));
        };
        // what the sources caught before that is older than the first picture
        bd.lock().unwrap().clear();
        bm.lock().unwrap().clear();
        for g in &groups { for s in g.lock().unwrap().iter() { s.buf.lock().unwrap().clear(); } }
        log_line(&format!("audio: first picture {} ms after the recorder started - the sound counts from there",
            start.saturating_duration_since(waited).as_millis()));
    }
    // video is stamped with the wall clock, audio is paced by `start` (monotonic): they must stay together
    let wall0 = SystemTime::now();
    let mono0 = Instant::now();
    while !stop.load(Ordering::Relaxed) {
        std::thread::sleep(Duration::from_millis(10));
        crate::hiccups::tick(log_line); // the 10-minute summaries of rare problems (cheap, checks once a second)
        let wall = SystemTime::now().duration_since(wall0).map(|d| d.as_secs_f64()).unwrap_or(-1e9);
        let drift = wall - mono0.elapsed().as_secs_f64();
        let target = sound_target(start.elapsed().as_secs_f64(), if wall_paced { drift } else { 0.0 }, rate);
        let behind = target.saturating_sub(written);
        if wall_paced && drift.abs() > 0.1 && last_drift_log.elapsed() > Duration::from_secs(600) {
            log_line(&format!("audio: the time of day is {drift:+.2} s off the PC's timer since the start - the sound follows the time of day, like the picture"));
            last_drift_log = Instant::now();
        }
        // A real clock jump / PC sleep: wall clock and monotonic clock disagree, or we're absurdly far behind
        // (sleep). ffmpeg only being busy for a few seconds (heavy game on a mid-range PC: 2-9 s stalls
        // on a GTX 1660 Super) is NOT one: restarting threw the replay buffer away every minute. Then
        // the catch-up below writes the missed time (silence) so audio stays in sync with the video.
        if drift.abs() > 3.0 || behind > rate as u64 * 30 {
            log_line(&format!("audio: clock jump (PC sleep / clock change?): wall clock {drift:+.1} s, audio {:.1} s behind - restarting the recorder",
                behind as f64 / rate as f64));
            RESTART_REC.store(true, Ordering::Relaxed);
            return;
        }
        let n = (behind as usize) * ch;
        if n > rate as usize * ch / 6 && last_slow_log.elapsed() > Duration::from_secs(10) {
            // writing to ffmpeg took long (it read our audio slowly) - only logged, handled below
            log_line(&format!("audio: writer fell behind by {} ms", n / ch * 1000 / rate as usize));
            last_slow_log = Instant::now();
        }
        if last_skip_log.elapsed() > Duration::from_secs(300) {
            if skipped.get() > 0 {
                log_line(&format!("audio: sound was waiting too long, caught up {} ms in 5 min", skipped.get() * 1000 / rate as usize));
            }
            skipped.set(0);
            last_skip_log = Instant::now();
        }
        let vd = f32::from_bits(vols[0].load(Ordering::Relaxed));
        let vm = f32::from_bits(vols[1].load(Ordering::Relaxed));
        // jitter buffer: Windows hands audio over in bursts. Reading it the moment it arrives left tiny gaps
        // (choppy sound right after a start until it settled). A source plays once ~40 ms are queued;
        // if it runs dry it waits for 40 ms again instead of stuttering sample by sample.
        let take = |q: &Buf, v: f32, into: &mut [f32], primed: &mut std::collections::HashMap<usize, bool>| {
            let key = Arc::as_ptr(q) as usize;
            let mut q = q.lock().unwrap();
            while q.len() > max_buffered { q.pop_front(); }
            let p = primed.entry(key).or_insert(false);
            if !*p {
                if q.len() < prime.min(max_buffered / 2) {
                    return; // still filling: silence
                }
                *p = true;
            }
            // A sound card whose clock runs a little fast fills this queue up to the 300 ms limit within minutes,
            // and from then on every clip had its sound that much after the picture (Windows, Dec 2026). Sound
            // waiting longer than needed is skipped a few samples at a time, too little to hear.
            let skip = backlog_skip(q.len(), into.len(), prime, ch);
            q.drain(..skip);
            skipped.set(skipped.get() + skip / ch);
            // play what is queued (a big catch-up after a slow write is filled at its end, so the newest
            // sound lines up with "now"); only when the queue runs completely dry wait for 40 ms again
            let k = q.len().min(into.len());
            let at = into.len() - k;
            for x in into[at..].iter_mut() { *x += q.pop_front().unwrap_or(0.0) * v; }
            if q.is_empty() {
                *p = false;
            }
        };
        let mut d = vec![0.0f32; n];
        let mut m = vec![0.0f32; n];
        take(&bd, vd, &mut d, &mut primed);
        take(&bm, vm, &mut m, &mut primed);
        let open = !MIC_MUTED.load(Ordering::Relaxed) && (!PTT_ON.load(Ordering::Relaxed) || PTT_HELD.load(Ordering::Relaxed));
        let want = if open { 1.0f32 } else { 0.0 };
        let step = 50.0 / rate as f32; // ~20 ms ramp
        for f in 0..(n / ch) {
            gain = if gain < want { (gain + step).min(want) } else { (gain - step).max(want) };
            if gain < 1.0 {
                for i in f * ch..f * ch + ch { m[i] *= gain; }
            }
        }
        if MIC_MONO.load(Ordering::Relaxed) && ch == 2 {
            for f in m.chunks_exact_mut(2) {
                let v = (f[0] + f[1]).clamp(-1.0, 1.0);
                f[0] = v;
                f[1] = v;
            }
        }
        // the "When you shout" auto-clip reads how loud this was (after mute / push-to-talk). voicecmd::feed is only
        // the fallback where Echo Clip It's own raw mic capture isn't running (it ignores this while its capture is live)
        if mic { crate::loudness::feed_mic(&m); crate::voicecmd::feed(&m, rate, ch); }
        let mut g: Vec<Vec<f32>> = Vec::new();
        if apps {
            let now_s = unix_secs(SystemTime::now());
            for (gi, grp) in groups.iter().enumerate() {
                let mut a = vec![0.0f32; n];
                let av = vd * f32::from_bits(APP_VOL[gi].load(Ordering::Relaxed));
                for src in grp.lock().unwrap().iter() {
                    // voice chat, browsers and music: remember which app was heard (one look a second is enough)
                    if gi > 0 && src.heard.load(Ordering::Relaxed) != now_s && src.buf.lock().unwrap().iter().take(n).any(|x| x.abs() > 0.004) {
                        src.heard.store(now_s, Ordering::Relaxed);
                        note_heard(now_s, gi, &src.name);
                    }
                    take(&src.buf, av, &mut a, &mut primed);
                }
                g.push(a);
            }
        }
        let tracks = 3 + g.len();
        let mut chunk = Vec::with_capacity(n * tracks * 2);
        // NaN/Inf from a capture source must never reach ffmpeg: its AAC encoder stops for good on them
        // ("Input contains (near) NaN/+-Inf", the whole recording dies). clamp() lets NaN through.
        // 16-bit on the pipe (9 Nov 2026, was f32): half the bytes for both sides; samples were already clamped
        // to -1..1 here, so nothing above 16 bits reaches the 160k AAC tracks anyway.
        let put = |chunk: &mut Vec<u8>, x: f32| {
            let x = if x.is_finite() { x.clamp(-1.0, 1.0) } else { 0.0 };
            chunk.extend_from_slice(&((x * 32767.0).round() as i16).to_le_bytes());
        };
        let mix_apps = MIX_APPS.load(Ordering::Relaxed);
        let no_mic = MIX_NO_MIC.load(Ordering::Relaxed);
        let inc = [MIX_INC[0].load(Ordering::Relaxed), MIX_INC[1].load(Ordering::Relaxed), MIX_INC[2].load(Ordering::Relaxed), MIX_INC[3].load(Ordering::Relaxed)];
        let game_d = super::gamevoice::from_desktop(); // the game plays on the voice device too: take it from desktop (gamevoice.rs)
        let gv = f32::from_bits(APP_VOL[0].load(Ordering::Relaxed));
        for f in 0..(n / ch) {
            let r = f * ch..f * ch + ch;
            // mix: everything, or only the apps ticked in Settings > Audio (+ mic)
            if mix_apps && g.len() == 4 {
                for i in r.clone() {
                    let mut x = if no_mic { 0.0 } else { m[i] };
                    for (gi, a) in g.iter().enumerate() {
                        if inc[gi] { x += if gi == 0 { super::gamevoice::game_sample(d[i], a[i], game_d, gv) } else { a[i] }; }
                    }
                    put(&mut chunk, x);
                }
            } else {
                for i in r.clone() { put(&mut chunk, if no_mic { d[i] } else { d[i] + m[i] }); }
            }
            for i in r.clone() { put(&mut chunk, d[i]); }
            for i in r.clone() { put(&mut chunk, m[i]); }
            for a in &g {
                for i in r.clone() { put(&mut chunk, a[i]); }
            }
        }
        if !writer.push(chunk) {
            break; // ffmpeg exited
        }
        written = target;
    }
    crate::hiccups::flush(log_line); // what was counted and not said yet goes in the log before the recorder stops
}

/// Frames of sound that should be written by now. The picture on Windows carries the time of day, which Windows
/// keeps nudging (time sync) while the PC's timer runs on: counted by the timer alone, the sound slid up to 3 s away
/// from the picture over a long session (4 h on a tester's PC, Dec 2026). `drift` = time of day minus timer.
fn sound_target(elapsed: f64, drift: f64, rate: u32) -> u64 {
    ((elapsed + drift).max(0.0) * rate as f64) as u64
}

/// How many of the oldest samples to skip from a queue holding `queued` samples, when `want` are played now and
/// `keep` may stay waiting (the jitter buffer). At most 1 % of `want` per call, in whole frames of `ch` samples:
/// a speed-up nobody hears instead of a jump.
fn backlog_skip(queued: usize, want: usize, keep: usize, ch: usize) -> usize {
    let ch = ch.max(1);
    let over = queued.saturating_sub(want + keep);
    let most = (want / 100 / ch).max(1) * ch;
    over.min(most) / ch * ch
}

#[cfg(test)]
mod backlog_tests {
    use super::backlog_skip;

    #[test]
    fn only_the_extra_wait_goes_a_little_at_a_time() {
        assert_eq!(backlog_skip(960 + 3840, 960, 3840, 2), 0, "the jitter buffer itself stays");
        assert_eq!(backlog_skip(960 + 3840 + 2, 960, 3840, 2), 2);
        assert_eq!(backlog_skip(28800, 960, 3840, 2), 8, "1 % of 960 samples, whole frames");
        assert_eq!(backlog_skip(28800, 96000, 3840, 2), 0, "a big catch-up has nothing extra waiting");
        assert_eq!(backlog_skip(5000, 960, 3840, 1), 9);
        assert_eq!(backlog_skip(5000, 960, 3840, 2) % 2, 0);
    }
    #[test]
    fn the_sound_follows_the_time_of_day() {
        use super::sound_target;
        assert_eq!(sound_target(10.0, 0.0, 48000), 480000);
        assert_eq!(sound_target(10.0, -0.5, 48000), 456000, "a clock that runs behind holds the sound back too");
        assert_eq!(sound_target(10.0, 0.25, 48000), 492000);
        assert_eq!(sound_target(0.1, -1.0, 48000), 0);
    }
    #[test]
    fn a_full_queue_is_back_to_normal_within_a_minute() {
        // 300 ms queued at 48 kHz stereo, 10 ms played per round, the card 0.1 % fast (1 frame more per round)
        let (want, keep) = (960, 3840);
        let mut q = 28800usize;
        for _ in 0..6000 {
            q += want + 2;
            q -= backlog_skip(q, want, keep, 2);
            q -= want.min(q);
        }
        assert!(q <= keep + 2, "{q} samples still waiting");
    }
}

#[cfg(all(test, target_os = "linux"))]
mod discord_call_tests {
    use super::*;
    #[test]
    fn discord_mic_stream_counts_as_a_call() {
        let txt = "Source Output #77\n\tDriver: PipeWire\n\tProperties:\n\t\tapplication.name = \"WEBRTC VoiceEngine\"\n\t\tapplication.process.binary = \"Discord\"\n\
                   Source Output #78\n\tProperties:\n\t\tapplication.process.binary = \"parec\"\n";
        let s = parse_sink_inputs(txt);
        assert_eq!(s.len(), 1, "Echo's own parec isn't an app");
        assert_eq!(linux_app_group(&s[0].binary, &s[0].name), Some(1));
        assert!(is_call_app("DiscordCanary.exe") && is_call_app("vesktop") && !is_call_app("steam.exe"));
    }
    /// Real streams on this PC, by hand (the "Sound tracks" checklist): start some players, then
    /// `cargo test live_tracks -- --ignored --nocapture`. Prints each track's loudness every second.
    #[test]
    #[ignore]
    fn live_tracks() {
        // ECHO_LIVE_MINE=<program>: as if added to the Music track under Settings > Audio
        if let Ok(exe) = std::env::var("ECHO_LIVE_MINE") { super::super::myapps::set_my_apps(&Settings { my_apps: vec![crate::settings::MyApp { name: exe.clone(), exe, track: "music".into() }], ..Default::default() }); }
        let groups: [Group; 4] = Default::default();
        let stop = Arc::new(AtomicBool::new(false));
        app_supervisor(groups.clone(), stop.clone(), 48000, 2);
        for t in 1..=std::env::var("ECHO_LIVE_SECS").ok().and_then(|s| s.parse().ok()).unwrap_or(14) {
            std::thread::sleep(Duration::from_secs(1));
            let peaks: Vec<String> = groups.iter().enumerate().map(|(k, g)| {
                let mut p = 0.0f32;
                for s in g.lock().unwrap().iter() { for x in s.buf.lock().unwrap().drain(..) { p = p.max(x.abs()); } }
                format!("{} {p:.2}", APP_TRACKS[k])
            }).collect();
            println!("{t:2} s  {}  call {}", peaks.join("  "), discord_call());
        }
        stop.store(true, Ordering::Relaxed);
        std::thread::sleep(Duration::from_millis(400));
    }
    #[test]
    fn calls_are_found_in_helpers_too() {
        let p: Vec<(u32, u32, String)> = [(10, 1, "ms-teams.exe"), (11, 10, "msedgewebview2.exe"), (12, 11, "msedgewebview2.exe"), (20, 1, "discord.exe"), (21, 20, "discord.exe"),
            (22, 20, "somegame.exe"), (30, 1, "chrome.exe"), (40, 1, "msedgewebview2.exe"), (50, 1, "cs2.exe")].into_iter().map(|(a, b, n)| (a, b, n.to_string())).collect();
        assert!(call_in(&p, &[12]), "Teams' microphone is in its web view");
        assert!(call_in(&p, &[21]) && !call_in(&p, &[22]), "a game started from Discord is not a call");
        assert!(!call_in(&p, &[30]) && !call_in(&p, &[40]) && !call_in(&p, &[50]) && !call_in(&p, &[999]) && !call_in(&p, &[]));
        assert_eq!(process_tree(&p, 10), vec![10, 11, 12]);
        // a loop in the process list (ids get reused) ends
        let l: Vec<(u32, u32, String)> = vec![(1, 2, "a".into()), (2, 1, "b".into())];
        assert_eq!(process_tree(&l, 1), vec![1, 2]);
    }
    #[test]
    fn another_voice_app_never_takes_discord_out_of_the_clip() {
        let mut last = Default::default();
        let (discord, steam) = ((20, vec![20, 21]), (60, vec![60]));
        let both = [discord.clone(), steam.clone()];
        assert_eq!(voice_off_device(&both, &[], &mut last), None, "nothing heard yet");
        assert_eq!(voice_off_device(&both, &[(21, false)], &mut last), Some(true), "Discord on the headset");
        assert_eq!(voice_off_device(&both, &[(60, true)], &mut last), Some(true), "Discord quiet, Steam on the speakers");
        assert_eq!(voice_off_device(&both, &[(21, false), (60, true)], &mut last), Some(true));
        assert_eq!(voice_off_device(&both, &[(21, true), (60, true)], &mut last), Some(false), "Discord moved to the recorded device");
        assert_eq!(voice_off_device(&both, &[(21, false)], &mut last), Some(true));
        assert_eq!(voice_off_device(&[steam], &[(60, true)], &mut last), Some(false), "Discord closed");
        assert_eq!(voice_off_device(&[discord], &[], &mut last), None);
    }
    #[test]
    fn other_voice_apps() {
        for a in ["ts3client_win64.exe", "TeamSpeak.exe", "TeamSpeak", "ts3client_linux_amd64", "mumble.exe", "stoat-desktop", "Fluxer.exe", "KOOK.exe", "Element.exe"] {
            assert!(is_call_app(a) && app_group(a) == Some(1) && linux_app_group(a, "") == Some(1), "{a}");
            assert_eq!(game_name_raw(a.trim_end_matches(".exe"), "x", true), None, "{a} is not a game");
        }
        for a in ["zoom.exe", "ms-teams.exe", "WhatsApp.Root.exe", "telegram-desktop"] {
            assert!(!is_call_app(a) && app_group(a) == Some(1) && call_only_app(a, "").is_some(), "{a}: on the track while it uses the mic");
        }
        assert_eq!(linux_app_group("wine64-preloader", "TeamSpeak 3 Client"), Some(1));
        assert_eq!(linux_app_group("chrome", "Google Chrome"), Some(2));
        assert_eq!(app_group("Spotify.exe"), Some(3));
        // what was on a track before still is
        for (k, old) in [(1, "discord discordcanary discordptb discord-canary discord-ptb vesktop webcord legcord armcord equibop"),
            (2, "chrome brave msedge firefox opera opera_gx vivaldi librewolf zen firefox-bin firefox-esr google-chrome chromium chromium-browser brave-browser microsoft-edge vivaldi-bin zen-bin floorp waterfox thorium"),
            (3, "spotify applemusic itunes tidal deezer musicbee foobar2000 aimp winamp vlc tidal-hifi rhythmbox elisa strawberry clementine audacious amberol lollypop youtube-music youtube-music-desktop-app cider feishin spotube tauon quodlibet")] {
            for a in old.split(' ') {
                assert_eq!(app_group(a), Some(k), "{a}");
                assert!(call_only_app(a, "").is_none(), "{a} never waits for a call");
            }
        }
        for a in ["amazon music.exe", "youtube music.exe", "youtube music desktop app.exe"] { assert_eq!(app_group(a), Some(3)); }
        // every app is on one track only
        for a in VOICE_GAMING.iter().chain(VOICE_OTHER) { assert!(!BROWSER_APPS.contains(a) && !MUSIC_APPS.contains(a), "{a}"); }
        for (p, n) in [("Discord.exe", "Discord"), ("DiscordCanary.exe", "Discord"), ("vesktop", "Vesktop"), ("ts3client_win64.exe", "TeamSpeak"), ("ms-teams.exe", "Teams"), ("chrome.exe", "Chrome"),
            ("chromium-browser", "Chromium"), ("opera_gx", "Opera"), ("Spotify.exe", "Spotify"), ("WhatsApp.Root.exe", "WhatsApp"), ("zen-bin", "Zen"), ("deezer", "Deezer")] {
            assert_eq!(app_shown(p), n);
        }
        note_heard(1000, 1, "Discord");
        note_heard(1015, 1, "Discord");
        note_heard(1200, 1, "TeamSpeak");
        note_heard(1300, 2, "Firefox");
        assert_eq!(heard_names(1, 990, 1010), ["Discord"]);
        assert_eq!(heard_names(1, 990, 1210), ["Discord", "TeamSpeak"]);
        assert!(heard_names(1, 1030, 1190).is_empty());
        assert_eq!(app_group("Root.exe"), None);
        assert_eq!(app_group("steam.exe"), None, "Steam itself starts the games: only its web helper is on the track");
        assert!(game_name_raw("cs2", "Counter-Strike 2", true).is_some());
    }
}

#[cfg(test)]
mod queue_tests {
    use super::*;

    #[test]
    fn nobody_reads_the_microphone_and_it_stays_small() {
        let mut q = VecDeque::new();
        let mut rs = Resampler::new(44_100, 48_000, 1, 2);
        for _ in 0..600 { rs.push(&vec![0.1; 44_100], &mut q); }
        assert_eq!(q.len(), 48_000 * 2 * 2);
    }
}

#[cfg(test)]
mod ptt_tests {
    use super::ptt_bit;
    use std::sync::atomic::AtomicU8;

    #[test]
    fn the_mic_stays_open_while_any_push_to_talk_key_is_held() {
        let bits = AtomicU8::new(0);
        assert!(ptt_bit(&bits, 0, true), "game voice key down");
        assert!(ptt_bit(&bits, 1, true), "radio key down too");
        assert!(ptt_bit(&bits, 0, false), "game key up, radio still held");
        assert!(!ptt_bit(&bits, 1, false), "both up");
        assert!(!ptt_bit(&bits, 2, false), "a key-up never seen down changes nothing");
    }
}
