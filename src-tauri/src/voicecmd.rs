//! "Echo Clip It" (GitHub #9, 18 Dec 2026): saying "Echo clip it" / "Echo clip that" while Echo runs in the
//! background saves a clip, like pressing the first clip key. Useful for VR players and when every key is taken.
//!
//! The recorder's audio thread hands over each piece of mic sound (after mute and push-to-talk, like loudness.rs).
//! A worker cuts it into 20 ms frames, resamples them to 16 kHz (the speech model's rate), and a small loudness VAD
//! (noise floor from the last 3 s, 0.32 s pre-roll, 0.4 s hang-up, 0.24-5 s utterances) sends what sounds like
//! someone talking to whisper.cpp with the tiny.en model (recorder/captions.rs). The text never gets logged: only a
//! short "echo clip it / echo clip that" phrase fires the callback. Everything stays on this PC.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

/// on / off (Settings > Capture Hotkeys > Echo Clip It)
static ON: AtomicBool = AtomicBool::new(false);
/// sample rate of the mic audio coming in (set by `feed`)
static RATE: AtomicU32 = AtomicU32::new(0);
/// mono 32-bit mic samples not looked at yet (capped at 4 s)
static INPUT: Mutex<Vec<f32>> = Mutex::new(Vec::new());
/// the action for a matched command (saving a clip, set by rec_core::start_hotkeys)
static CALLBACK: OnceLock<Box<dyn Fn() + Send + Sync>> = OnceLock::new();
/// the newest finished utterance waiting for whisper: an older one whisper hasn't started yet is replaced, so
/// talking never piles up work
static PENDING: Mutex<Option<Vec<i16>>> = Mutex::new(None);
static PENDING_READY: Condvar = Condvar::new();
/// threads started once
static STARTED: AtomicBool = AtomicBool::new(false);
static PREPARING: AtomicBool = AtomicBool::new(false);
/// when a command last fired (don't save two clips from one phrase)
static LAST_FIRE: Mutex<Option<Instant>> = Mutex::new(None);

/// the clip-saving action, registered once at start
pub fn on_command(cb: Box<dyn Fn() + Send + Sync>) {
    let _ = CALLBACK.set(cb);
}

/// Settings > Capture Hotkeys > "Test Echo Clip It" (18 Dec 2026): one short listening window that reports what was
/// heard instead of saving a clip. Runs even while the switch is off.
struct Test {
    deadline: Instant,
    heard: bool,
    done: Option<Result<String, String>>,
}
static TEST: Mutex<Option<Test>> = Mutex::new(None);
static TESTING: AtomicBool = AtomicBool::new(false);
/// the listen thread starts the test with a clear buffer: an utterance from before the test doesn't count
static TEST_RESET: AtomicBool = AtomicBool::new(false);
/// the microphone chosen in Settings ("" = system default) that our own capture listens to
static MIC_NAME: Mutex<String> = Mutex::new(String::new());
/// Echo Clip It's own mic capture is open and feeding the VAD. It takes the raw mic, so it hears the command even
/// while the recorder's mic track is muted, on push-to-talk, at 0 volume, off in Settings, or paused (no game open).
static OWN_MIC_ON: AtomicBool = AtomicBool::new(false);
/// the open stream reported an error (mic unplugged, device gone): reopen it
static OWN_MIC_ERR: AtomicBool = AtomicBool::new(false);

/// listening for the switch, or for a test while the switch is off
fn active() -> bool {
    ON.load(Ordering::Relaxed) || TESTING.load(Ordering::Relaxed)
}

/// Settings > Capture Hotkeys > "Echo Clip It": start listening (and fetching the speech model the first time),
/// or go quiet. Called whenever the settings change (rec_core::register_hotkeys). `mic_name` is the microphone chosen
/// in Settings ("" = system default); the switch no longer depends on the mic being recorded in clips.
pub fn configure(on: bool, mic_name: &str) {
    *MIC_NAME.lock().unwrap_or_else(|e| e.into_inner()) = mic_name.to_string();
    ON.store(on, Ordering::Relaxed);
    if !on {
        INPUT.lock().unwrap_or_else(|e| e.into_inner()).clear();
        *PENDING.lock().unwrap_or_else(|e| e.into_inner()) = None;
        return;
    }
    ensure_started();
    if !crate::recorder::voice_ready() {
        ensure_prepare();
    }
}

/// Fallback mic source for platforms where our own capture isn't running (on Linux the recorder takes the mic through
/// `parec`): the recorder's audio thread hands over each piece of mic sound, interleaved f32 at `rate`, `ch` channels
/// (after mute / push-to-talk, so there a muted mic is silence). Ignored while Echo Clip It's own capture is live, so
/// the two streams never mix.
pub fn feed(samples: &[f32], rate: u32, ch: usize) {
    if samples.is_empty() || rate == 0 || ch == 0 || !active() || OWN_MIC_ON.load(Ordering::Relaxed) {
        return;
    }
    push_mono(samples, rate, ch);
}

/// interleaved f32 at `rate`, `ch` channels -> mono samples for the listening worker
fn push_mono(samples: &[f32], rate: u32, ch: usize) {
    let mono: Vec<f32> = samples.chunks_exact(ch).map(|c| c.iter().sum::<f32>() / ch as f32).collect();
    if mono.is_empty() {
        return;
    }
    RATE.store(rate, Ordering::Relaxed);
    let cap = rate as usize * 4; // never hold more than 4 s: the worker catches up every 20 ms
    let mut g = INPUT.lock().unwrap_or_else(|e| e.into_inner());
    if mono.len() >= cap {
        g.clear();
        g.extend_from_slice(&mono[mono.len() - cap..]);
    } else {
        let over = (g.len() + mono.len()).saturating_sub(cap);
        if over > 0 {
            let n = over.min(g.len());
            g.drain(..n);
        }
        g.extend_from_slice(&mono);
    }
}

fn ensure_started() {
    if STARTED.swap(true, Ordering::SeqCst) {
        return;
    }
    let listen = std::thread::Builder::new().name("echo-voice-listen".into()).spawn(listen_loop);
    let hear = std::thread::Builder::new().name("echo-voice-hear".into()).spawn(hear_loop);
    let mic = std::thread::Builder::new().name("echo-voice-mic".into()).spawn(mic_loop);
    if listen.is_err() || hear.is_err() || mic.is_err() {
        STARTED.store(false, Ordering::SeqCst);
        crate::recorder::log_line("voice: couldn't start the listening threads");
    }
}

// ---------- listening: 20 ms frames -> 16 kHz -> VAD ----------

/// 20 ms source frames to 16 kHz mono: `block` has `rate / 50` samples, box-averaged down to 320 samples (the
/// average also keeps higher frequencies from folding back into speech).
fn frame16(block: &[f32], rate: u32) -> Vec<i16> {
    const OUT: u32 = 16000;
    if block.is_empty() || rate == 0 {
        return Vec::new();
    }
    let n_out = (((block.len() as u64 * OUT as u64 + rate as u64 / 2) / rate as u64) as usize).max(1);
    let step = block.len() as f64 / n_out as f64;
    let mut out = Vec::with_capacity(n_out);
    for k in 0..n_out {
        let a = ((k as f64 * step).floor() as usize).min(block.len() - 1);
        let b = (((k + 1) as f64 * step).ceil() as usize).clamp(a + 1, block.len());
        let v = block[a..b].iter().sum::<f32>() / (b - a) as f32;
        out.push((v.clamp(-1.0, 1.0) * 32767.0).round() as i16);
    }
    out
}

/// Level of one 20 ms frame in dB below full scale (silence = about -120).
fn level_db(frame: &[i16]) -> f32 {
    if frame.is_empty() {
        return -120.0;
    }
    let e = frame.iter().map(|&s| (s as f64 / 32768.0).powi(2)).sum::<f64>() / frame.len() as f64;
    (10.0 * (e + 1e-12).log10()) as f32
}

const PREROLL: usize = 16; // 0.32 s kept before someone starts talking
const TRIGGER: u32 = 2; // this many loud frames in a row start an utterance
const HANGOVER: usize = 20; // 0.4 s of quiet ends it
/// speech frames (above the hang-up level) an utterance needs: a click or a tap (a frame or two) never reaches
/// whisper, which saves CPU while typing or moving the mouse
const MIN_VOICED: usize = 8; // 0.16 s
const MAX_FRAMES: usize = 250; // 5 s at most per whisper run

/// Loudness VAD for 16 kHz frames: the noise floor is the quiet 15% of the last 3 s (so talking or a burst doesn't
/// move it, a fan barely does); speech is 8 dB above it (never below -50 dB) and hangs on 4 dB quieter until 0.4 s
/// of silence. The frames kept before the trigger (pre-roll) catch the first syllable.
struct Vad {
    hist: VecDeque<f32>,
    preroll: VecDeque<Vec<i16>>,
    above: u32,
    active: Vec<Vec<i16>>,
    silent: usize,
    last_loud: usize,
    voiced: usize,
    /// the start / end thresholds while an utterance is running: frozen, so a long shout can't raise its own floor
    cuts: (f32, f32),
}

impl Default for Vad {
    fn default() -> Self {
        Vad {
            hist: VecDeque::with_capacity(150),
            preroll: VecDeque::with_capacity(PREROLL),
            above: 0,
            active: Vec::new(),
            silent: 0,
            last_loud: 0,
            voiced: 0,
            cuts: (-50.0, -54.0),
        }
    }
}

impl Vad {
    fn thresholds(&mut self, db: f32) -> (f32, f32) {
        self.hist.push_back(db);
        while self.hist.len() > 150 {
            self.hist.pop_front(); // 3 s
        }
        let mut sorted: Vec<f32> = self.hist.iter().copied().collect();
        sorted.sort_by(f32::total_cmp);
        let floor = sorted[(sorted.len() - 1) * 15 / 100];
        let start = (floor + 8.0).max(-50.0);
        (start, start - 4.0)
    }

    /// One 20 ms frame: its level in dB and the frame itself. Some(utterance) when speech just ended (or hit 5 s).
    fn step(&mut self, db: f32, frame: &[i16]) -> Option<Vec<i16>> {
        let (start, end) = if self.active.is_empty() {
            // the noise floor only follows the room while nobody is talking
            self.cuts = self.thresholds(db);
            self.cuts
        } else {
            self.cuts
        };
        if self.active.is_empty() {
            self.preroll.push_back(frame.to_vec());
            while self.preroll.len() > PREROLL {
                self.preroll.pop_front();
            }
            if db >= start {
                self.above += 1;
                if self.above >= TRIGGER {
                    self.active = self.preroll.drain(..).collect();
                    self.silent = 0;
                    self.last_loud = self.active.len();
                    self.voiced = TRIGGER as usize; // the loud frames that started it
                    self.above = 0;
                }
            } else {
                self.above = 0;
            }
            return None;
        }
        self.active.push(frame.to_vec());
        if db >= end {
            self.silent = 0;
            self.last_loud = self.active.len();
            self.voiced += 1;
        } else {
            self.silent += 1;
        }
        if self.silent > HANGOVER {
            let keep = self.last_loud.min(self.active.len());
            let frames: Vec<Vec<i16>> = self.active.drain(..).collect();
            let voiced = self.voiced;
            self.silent = 0;
            self.last_loud = 0;
            self.voiced = 0;
            self.above = 0;
            if voiced >= MIN_VOICED {
                return Some(frames[..keep].concat());
            }
            None
        } else if self.active.len() >= MAX_FRAMES {
            let frames = std::mem::take(&mut self.active);
            self.silent = 0;
            self.last_loud = 0;
            self.voiced = 0;
            self.above = 0;
            self.preroll.clear();
            Some(frames.concat())
        } else {
            None
        }
    }
}

fn listen_loop() {
    let mut rate = 0u32;
    let mut pending: Vec<f32> = Vec::new();
    let mut vad = Vad::default();
    loop {
        std::thread::sleep(Duration::from_millis(20));
        if !active() {
            pending.clear();
            std::thread::sleep(Duration::from_millis(100)); // off: almost no wakeups
            continue;
        }
        std::thread::sleep(Duration::from_millis(20));
        test_tick();
        if TEST_RESET.swap(false, Ordering::Relaxed) {
            pending.clear();
            vad = Vad::default();
        }
        let r = RATE.load(Ordering::Relaxed);
        if r == 0 {
            continue;
        }
        let samples = {
            let mut g = INPUT.lock().unwrap_or_else(|e| e.into_inner());
            if g.is_empty() {
                continue;
            }
            std::mem::take(&mut *g)
        };
        if r != rate {
            rate = r;
            pending.clear();
            vad = Vad::default();
        }
        pending.extend(samples);
        let frame_len = ((rate as usize * 20) / 1000).max(1);
        let mut off = 0;
        while pending.len() - off >= frame_len {
            let block = &pending[off..off + frame_len];
            let f16 = frame16(block, rate);
            off += frame_len;
            let db = level_db(&f16);
            if let Some(utt) = vad.step(db, &f16) {
                // while a test runs, only its first utterance goes on (no clip is saved from a test)
                let send = if TESTING.load(Ordering::Relaxed) { test_claim() } else { ON.load(Ordering::Relaxed) };
                if send {
                    // only the newest utterance waits for whisper (an older one it hasn't started is replaced)
                    *PENDING.lock().unwrap_or_else(|e| e.into_inner()) = Some(utt);
                    PENDING_READY.notify_one();
                }
            }
        }
        if off > 0 {
            pending.drain(..off);
        }
        if pending.len() > frame_len * 100 {
            let cut = pending.len() - frame_len; // a long stall: don't grow forever
            pending.drain(..cut);
        }
    }
}

// ---------- hearing: whisper -> the clip command ----------

fn hear_loop() {
    loop {
        let pcm = {
            let mut g = PENDING.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if let Some(p) = g.take() {
                    break p;
                }
                g = PENDING_READY.wait(g).unwrap_or_else(|e| e.into_inner());
            }
        };
        if !active() || !crate::recorder::voice_ready() {
            continue;
        }
        match crate::recorder::voice_hear(&pcm) {
            Ok(text) => {
                if test_report(Ok(&text)) {
                    continue;
                }
                if let Some(phrase) = clip_command(&text) {
                    fire(&phrase);
                }
            }
            Err(e) => {
                if test_report(Err(&e)) {
                    continue;
                }
                crate::recorder::log_line(&format!("voice: {e}"));
            }
        }
    }
}

// ---------- test mode: Settings > Capture Hotkeys > Test Echo Clip It ----------

/// the test's listening time ran out before anything was said
fn test_tick() {
    if !TESTING.load(Ordering::Relaxed) {
        return;
    }
    let mut g = TEST.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(t) = g.as_mut() {
        if t.done.is_none() && !t.heard && Instant::now() >= t.deadline {
            t.done = Some(Ok(String::new()));
            TESTING.store(false, Ordering::Relaxed);
        }
    }
}

/// the next utterance goes to the running test (true) - once one is on its way, later ones are dropped
fn test_claim() -> bool {
    let mut g = TEST.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(t) = g.as_mut() {
        if t.done.is_none() && !t.heard {
            t.heard = true;
            return true;
        }
    }
    false
}

/// whisper's answer for the running test; true = the test took it (never saves a clip)
fn test_report(res: Result<&str, &str>) -> bool {
    if !TESTING.load(Ordering::Relaxed) {
        return false;
    }
    let mut g = TEST.lock().unwrap_or_else(|e| e.into_inner());
    let Some(t) = g.as_mut() else { return false };
    if t.done.is_some() {
        return false;
    }
    t.done = Some(res.map(str::to_string).map_err(str::to_string));
    TESTING.store(false, Ordering::Relaxed);
    true
}

/// Settings > Test Echo Clip It: listen up to `seconds` for one utterance even while the switch is off; whisper's
/// text goes to `test_take` instead of saving a clip. `mic_name` is the microphone chosen in Settings ("" = default).
/// false = the speech model isn't downloaded yet.
pub fn test_start(seconds: u32, mic_name: &str) -> bool {
    if !crate::recorder::voice_ready() {
        return false;
    }
    ensure_started();
    *MIC_NAME.lock().unwrap_or_else(|e| e.into_inner()) = mic_name.to_string();
    INPUT.lock().unwrap_or_else(|e| e.into_inner()).clear();
    *PENDING.lock().unwrap_or_else(|e| e.into_inner()) = None;
    TEST_RESET.store(true, Ordering::Relaxed);
    let mut g = TEST.lock().unwrap_or_else(|e| e.into_inner());
    *g = Some(Test { deadline: Instant::now() + Duration::from_secs(seconds.max(1) as u64), heard: false, done: None });
    TESTING.store(true, Ordering::SeqCst);
    true
}

/// the test's outcome once there is one: Ok(text) ("" = nothing heard in time) or Err(why); None = still listening
pub fn test_take() -> Option<Result<String, String>> {
    let mut g = TEST.lock().unwrap_or_else(|e| e.into_inner());
    let res = g.as_ref().and_then(|t| t.done.clone());
    if res.is_some() {
        *g = None;
        TESTING.store(false, Ordering::SeqCst);
    }
    res
}

/// stop a test that is still listening (the UI stopped waiting)
pub fn test_cancel() {
    TESTING.store(false, Ordering::SeqCst);
    *TEST.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

// ---------- Echo Clip It's own mic capture (18 Dec 2026) ----------
// While the switch (or a test) is on, Echo Clip It opens the microphone itself and listens to the raw sound. So the
// clip can have no voice at all - mic muted with its hotkey, push-to-talk key not held, Microphone volume at 0, the
// Microphone switch off under Audio, or the recorder paused (no game open) - and saying "Echo clip it" still saves it.
// One input stream exists only while listening and the recorder's audio thread is ignored meanwhile (`feed`).

fn mic_push(d: &[f32], rate: u32, ch: usize) {
    if OWN_MIC_ON.load(Ordering::Relaxed) && active() {
        push_mono(d, rate, ch);
    }
}

/// keeps our mic stream open exactly while ON or a test is listening (and reopens it when the chosen mic changes)
fn mic_loop() {
    let mut last_err = String::new();
    loop {
        if !active() {
            std::thread::sleep(Duration::from_millis(100));
            continue;
        }
        let name = MIC_NAME.lock().unwrap_or_else(|e| e.into_inner()).clone();
        match mic_run(name) {
            Ok(()) => last_err.clear(),
            Err(e) => {
                if last_err != e {
                    let tag = if ON.load(Ordering::Relaxed) { "voice" } else { "voice-test" };
                    crate::recorder::log_line(&format!("{tag}: couldn't open the mic: {e}"));
                    last_err = e.clone();
                }
                if TESTING.load(Ordering::Relaxed) {
                    test_report(Err(e.as_str()));
                }
                // not plugged in yet, driver still starting...: try again in a moment
                std::thread::sleep(Duration::from_millis(1000));
            }
        }
    }
}

/// opens the chosen mic (same pick as the recorder, audio.rs: the chosen device, else the system default) and feeds
/// the VAD until the switch and any test are off, the chosen mic changes, or the stream breaks
fn mic_run(mic_name: String) -> Result<(), String> {
    use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
    let host = cpal::default_host();
    let chosen = if mic_name.is_empty() {
        None
    } else {
        let hit = |d: &cpal::Device| d.name().map_or(false, |n| n == mic_name);
        host.input_devices().ok().and_then(|mut it| it.find(hit))
    };
    if chosen.is_none() && !mic_name.is_empty() {
        crate::recorder::log_line(&format!("voice: mic '{mic_name}' not found - using the default"));
    }
    let dev = chosen.or_else(|| host.default_input_device()).ok_or("no microphone found")?;
    let cfg = dev.default_input_config().map_err(|e| e.to_string())?;
    let (rate, ch) = (cfg.sample_rate().0, cfg.channels() as usize);
    let errf = |e: cpal::StreamError| {
        crate::recorder::log_line(&format!("voice: mic stream error: {e}"));
        OWN_MIC_ERR.store(true, Ordering::Relaxed);
    };
    let s = match cfg.sample_format() {
        cpal::SampleFormat::F32 => dev.build_input_stream(
            &cfg.config(),
            move |d: &[f32], _: &cpal::InputCallbackInfo| mic_push(d, rate, ch),
            errf, None),
        cpal::SampleFormat::I16 => dev.build_input_stream(
            &cfg.config(),
            {
                let mut tmp: Vec<f32> = Vec::new();
                move |d: &[i16], _: &cpal::InputCallbackInfo| {
                    tmp.clear();
                    tmp.extend(d.iter().map(|s| *s as f32 / 32768.0));
                    mic_push(&tmp, rate, ch);
                }
            },
            errf, None),
        cpal::SampleFormat::I32 => dev.build_input_stream(
            &cfg.config(),
            {
                let mut tmp: Vec<f32> = Vec::new();
                move |d: &[i32], _: &cpal::InputCallbackInfo| {
                    tmp.clear();
                    tmp.extend(d.iter().map(|s| *s as f32 / 2147483648.0));
                    mic_push(&tmp, rate, ch);
                }
            },
            errf, None),
        f => return Err(format!("unsupported sample format {f:?}")),
    }
    .map_err(|e| e.to_string())?;
    s.play().map_err(|e| e.to_string())?;
    OWN_MIC_ERR.store(false, Ordering::Relaxed);
    OWN_MIC_ON.store(true, Ordering::SeqCst);
    let tag = if ON.load(Ordering::Relaxed) { "voice" } else { "voice-test" };
    crate::recorder::log_line(&format!("{tag}: listening through '{}' ({:?} {} Hz {} ch)", dev.name().unwrap_or_default(), cfg.sample_format(), rate, ch));
    while active()
        && !OWN_MIC_ERR.load(Ordering::Relaxed)
        && *MIC_NAME.lock().unwrap_or_else(|e| e.into_inner()) == mic_name
    {
        std::thread::sleep(Duration::from_millis(20));
    }
    OWN_MIC_ON.store(false, Ordering::SeqCst);
    drop(s);
    if OWN_MIC_ERR.swap(false, Ordering::Relaxed) {
        Err("the mic stopped (unplugged?)".into())
    } else {
        Ok(())
    }
}

fn fire(phrase: &str) {
    if !ON.load(Ordering::Relaxed) {
        return;
    }
    let mut last = LAST_FIRE.lock().unwrap_or_else(|e| e.into_inner());
    if last.is_some_and(|t| t.elapsed() < Duration::from_millis(1500)) {
        return; // one phrase, one clip
    }
    *last = Some(Instant::now());
    drop(last);
    crate::recorder::log_line(&format!("voice: heard \"{phrase}\" - saving a clip"));
    if let Some(cb) = CALLBACK.get() {
        cb();
    }
}

/// Split into lowercase alphanumeric words: "Echo, clip it!" -> ["echo", "clip", "it"].
fn words(text: &str) -> Vec<String> {
    text.to_lowercase().split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).map(String::from).collect()
}

/// The clip command in what was said, if any: "echo clip it" / "echo clip that" / "echo clip this" (up to two words
/// may sit between "echo" and "clip"; whisper often glues them into "echoclipit" / "clipthat"). Returns the matched
/// words joined, so logging it never logs the rest of what was said.
fn clip_command(text: &str) -> Option<String> {
    const END: [&str; 3] = ["it", "that", "this"];
    let w = words(text);
    for i in 0..w.len() {
        let t = w[i].as_str();
        if t == "echoclip" {
            if w.get(i + 1).is_some_and(|n| END.contains(&n.as_str())) {
                return Some(w[i..=i + 1].join(" "));
            }
        } else if t == "echo" {
            for gap in 0..=2 {
                let j = i + 1 + gap;
                if j >= w.len() {
                    break;
                }
                let c = w[j].as_str();
                let end_at = if c == "clip" || c == "clips" {
                    w.get(j + 1).is_some_and(|n| END.contains(&n.as_str())).then_some(j + 1)
                } else if let Some(rest) = c.strip_prefix("clip") {
                    END.contains(&rest).then_some(j) // glued "clipit" / "clipthat" / "clipthis"
                } else {
                    None
                };
                if let Some(e) = end_at {
                    return Some(w[i..=e].join(" "));
                }
            }
        }
        if let Some(rest) = t.strip_prefix("echoclip") {
            if END.contains(&rest) {
                return Some(t.to_string()); // glued "echoclipit" / "echoclipthat" / "echoclipthis"
            }
        }
    }
    None
}

/// Does this text say "Echo clip it" / "Echo clip that" (or "this")?
pub fn is_clip_command(text: &str) -> bool {
    clip_command(text).is_some()
}

// ---------- getting the speech model the first time ----------

fn ensure_prepare() {
    if PREPARING.swap(true, Ordering::SeqCst) {
        return;
    }
    let ok = std::thread::Builder::new().name("echo-voice-prepare".into()).spawn(|| {
        prepare_loop();
        PREPARING.store(false, Ordering::SeqCst);
        // switched on again while the last attempt was ending: keep trying
        if ON.load(Ordering::Relaxed) && !crate::recorder::voice_ready() {
            ensure_prepare();
        }
    });
    if ok.is_err() {
        PREPARING.store(false, Ordering::SeqCst);
        crate::recorder::log_line("voice: couldn't start the model download thread");
    }
}

fn prepare_loop() {
    while ON.load(Ordering::Relaxed) {
        if crate::recorder::voice_ready() {
            return;
        }
        match crate::recorder::voice_prepare() {
            Ok(()) => {
                crate::recorder::log_line("voice: speech model ready - Echo Clip It listens");
                return;
            }
            Err(e) => crate::recorder::log_line(&format!("voice: speech model not here yet - {e}")),
        }
        for _ in 0..600 {
            if !ON.load(Ordering::Relaxed) {
                return;
            }
            std::thread::sleep(Duration::from_millis(200));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hears_the_clip_command() {
        for s in [
            "Echo clip it", "echo clip that", "Echo, clip this!", "ECHO CLIP IT.", "Echo go clip it",
            "echo oh no clip that", "echoclipit", "EchoClip that", "echoclip this", "Echo clipthat",
            "echo clipit", "Okay Echo, clip it.", "echo clips that",
        ] {
            assert!(is_clip_command(s), "should match: {s}");
        }
        for s in [
            "", "echo", "echo clip", "clip it", "echo clip them", "echo one two three clip it", "echo clicked it",
            "echo clipped it", "please clip that", "the echo clipped it",
        ] {
            assert!(!is_clip_command(s), "should not match: {s}");
        }
        assert_eq!(clip_command("Okay, Echo, go clip that now!").as_deref(), Some("echo go clip that"));
        assert_eq!(clip_command("EchoClipIt").as_deref(), Some("echoclipit"));
    }

    fn sine(rate: u32, ms: usize, amp: f32) -> Vec<f32> {
        (0..(rate as usize * ms / 1000))
            .map(|i| (i as f32 * 2.0 * std::f32::consts::PI * 440.0 / rate as f32).sin() * amp)
            .collect()
    }

    #[test]
    fn resamples_a_20ms_block_to_320_samples() {
        for rate in [48000u32, 44100, 32000, 16000] {
            let block = sine(rate, 20, 0.5);
            let f = frame16(&block, rate);
            assert_eq!(f.len(), 320, "rate {rate}");
            assert!(f.iter().any(|&s| s > 5000), "rate {rate}: loud enough ({:?})", &f[..8]);
        }
    }

    fn run(vad: &mut Vad, out: &mut Vec<Vec<i16>>, frame: &[i16], n: usize) {
        let db = level_db(frame);
        for _ in 0..n {
            if let Some(u) = vad.step(db, frame) {
                out.push(u);
            }
        }
    }

    #[test]
    fn vad_finds_speech_between_silence_and_ignores_a_click() {
        let mut vad = Vad::default();
        let silence = vec![0i16; 320];
        let loud: Vec<i16> = (0..320)
            .map(|i| ((i as f32 * 2.0 * std::f32::consts::PI * 300.0 / 16000.0).sin() * 6000.0) as i16)
            .collect();
        let mut out = Vec::new();
        run(&mut vad, &mut out, &silence, 50); // 1 s room tone
        run(&mut vad, &mut out, &loud, 1); // a single click: not speech
        run(&mut vad, &mut out, &silence, 50);
        assert!(out.is_empty(), "a single loud frame is not speech");
        run(&mut vad, &mut out, &loud, 40); // 0.8 s "speech"
        run(&mut vad, &mut out, &silence, 40); // 0.8 s quiet
        assert_eq!(out.len(), 1, "one utterance");
        let frames = out[0].len() / 320;
        assert!((40..=60).contains(&frames), "the speech plus pre-roll, got {frames} frames");
    }

    #[test]
    fn test_mode_hears_one_utterance_and_reports_it() {
        let arm = |heard: bool, secs: i64| {
            *TEST.lock().unwrap_or_else(|e| e.into_inner()) =
                Some(Test { deadline: Instant::now() + Duration::from_secs(secs.unsigned_abs()), heard, done: None });
            TESTING.store(true, Ordering::SeqCst);
        };
        // nothing said before the deadline: ends with an empty transcript
        arm(false, 5);
        test_tick();
        assert!(TESTING.load(Ordering::SeqCst), "still listening before the deadline");
        assert!(test_take().is_none());
        {
            let mut g = TEST.lock().unwrap();
            g.as_mut().unwrap().deadline = Instant::now() - Duration::from_millis(1);
        }
        test_tick();
        assert!(!TESTING.load(Ordering::SeqCst));
        assert_eq!(test_take(), Some(Ok(String::new())));
        assert!(test_take().is_none());

        // the first utterance is the test's; once it's on its way to whisper the deadline doesn't cut it off
        arm(false, 5);
        assert!(test_claim());
        assert!(!test_claim(), "a second utterance during the test is dropped");
        assert!(TESTING.load(Ordering::SeqCst));
        {
            let mut g = TEST.lock().unwrap();
            g.as_mut().unwrap().deadline = Instant::now() - Duration::from_millis(1);
        }
        test_tick();
        assert!(TESTING.load(Ordering::SeqCst), "waiting for whisper's answer");
        assert!(test_report(Ok("Okay Echo, clip it.")));
        assert!(!test_report(Ok("echo clip that")), "only the first answer belongs to the test");
        let got = test_take().unwrap().unwrap();
        assert_eq!(got, "Okay Echo, clip it.");
        assert!(is_clip_command(&got));
        assert!(!TESTING.load(Ordering::SeqCst));
        assert!(test_take().is_none());

        // whisper's error comes back as the test's answer, not as a normal log line
        arm(false, 5);
        assert!(test_claim());
        assert!(test_report(Err::<&str, &str>("speech recognition failed - see the log")));
        assert_eq!(test_take(), Some(Err("speech recognition failed - see the log".into())));
        assert!(test_take().is_none());
        test_cancel();
    }

    #[test]
    fn a_short_tap_does_not_reach_whisper() {
        let mut vad = Vad::default();
        let silence = vec![0i16; 320];
        let loud = vec![9000i16; 320];
        let mut out = Vec::new();
        run(&mut vad, &mut out, &silence, 50);
        run(&mut vad, &mut out, &loud, 2); // 40 ms: a click, a keyboard tap or a mouse button
        run(&mut vad, &mut out, &silence, 40);
        assert!(out.is_empty(), "a 40 ms tap is not speech");
        // and the next real utterance still comes through
        run(&mut vad, &mut out, &loud, 40);
        run(&mut vad, &mut out, &silence, 40);
        assert_eq!(out.len(), 1, "speech after the tap");
    }

    #[test]
    fn vad_cuts_at_five_seconds() {
        let mut vad = Vad::default();
        let silence = vec![0i16; 320];
        let loud = vec![9000i16; 320];
        let mut out = Vec::new();
        run(&mut vad, &mut out, &silence, 30);
        run(&mut vad, &mut out, &loud, MAX_FRAMES + 10);
        assert_eq!(out.len(), 1, "a long loud stretch is sent at the 5 s cap");
        assert_eq!(out[0].len(), MAX_FRAMES * 320);
    }
}
