//! "Echo Clip It" (GitHub #9, 18 Dec 2026): saying "Echo clip it" / "Echo clip that" while Echo runs in the
//! background saves a clip, like pressing the first clip key. Useful for VR players and when every key is taken.
//!
//! The recorder's audio thread hands over each piece of mic sound (after mute and push-to-talk, like loudness.rs).
//! A worker cuts it into 20 ms frames, resamples them to 16 kHz (the speech model's rate), and a small loudness VAD
//! (noise floor from the last 3 s, 0.32 s pre-roll, 0.4 s hang-up, 0.24-5 s utterances) sends what sounds like
//! someone talking to whisper.cpp with the model for Echo's UI language (recorder/captions.rs): tiny.en-q8_0 for
//! English (~45 MB), multilingual base-q8_0 for the other 20 languages (~82 MB), each with `-l <language>`. The
//! text never gets logged: only a short command (English "echo clip it" / "echo clip that" in every language, or
//! the language's localized phrase) fires the callback. Everything stays on this PC.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

/// on / off (Settings > Capture Hotkeys > Echo Clip It)
static ON: AtomicBool = AtomicBool::new(false);
/// Echo's UI language for the speech model and command phrase ("" = English): one of the 20 non-English codes
static LANG: Mutex<String> = Mutex::new(String::new());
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

/// the current speech/command language ("en" until set; unknown codes fall back to English)
fn lang_now() -> String {
    let g = LANG.lock().unwrap_or_else(|e| e.into_inner());
    if g.is_empty() { "en".to_string() } else { g.clone() }
}

/// Echo's UI language changed: whisper listens in that language (English keeps tiny.en-q8_0) and the matcher takes
/// its localized phrase. Clears sound heard in the old language and fetches the new model while the switch is on.
pub fn set_lang(lang: &str) {
    let used = crate::recorder::voice_lang(lang).to_string();
    let changed = {
        let mut g = LANG.lock().unwrap_or_else(|e| e.into_inner());
        if *g == used {
            false
        } else {
            *g = used;
            true
        }
    };
    if changed {
        INPUT.lock().unwrap_or_else(|e| e.into_inner()).clear();
        *PENDING.lock().unwrap_or_else(|e| e.into_inner()) = None;
        let cur = lang_now();
        if ON.load(Ordering::Relaxed) && !crate::recorder::voice_ready(&cur) {
            ensure_prepare();
        }
    }
}

/// Settings > Capture Hotkeys > "Echo Clip It": start listening (and fetching the speech model the first time),
/// or go quiet. Called whenever the settings change (rec_core::register_hotkeys). `mic_name` is the microphone chosen
/// in Settings ("" = system default); the switch no longer depends on the mic being recorded in clips. `lang` is
/// Echo's UI language ("" / unknown = English): it picks the speech model and the localized command phrase.
pub fn configure(on: bool, mic_name: &str, lang: &str) {
    *MIC_NAME.lock().unwrap_or_else(|e| e.into_inner()) = mic_name.to_string();
    ON.store(on, Ordering::Relaxed);
    if on {
        ensure_started();
    }
    set_lang(lang);
    if !on {
        INPUT.lock().unwrap_or_else(|e| e.into_inner()).clear();
        *PENDING.lock().unwrap_or_else(|e| e.into_inner()) = None;
        return;
    }
    if !crate::recorder::voice_ready(&lang_now()) {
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
        let lang = lang_now();
        if !active() || !crate::recorder::voice_ready(&lang) {
            continue;
        }
        match crate::recorder::voice_hear(&pcm, &lang) {
            Ok(text) => {
                if test_report(Ok(&text)) {
                    continue;
                }
                if let Some(phrase) = clip_command(&text, &lang) {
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
    if !crate::recorder::voice_ready(&lang_now()) {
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

/// Text folded for matching: lowercased, accents and other combining marks stripped (FOLD_MAP below), katakana
/// turned into hiragana, and the special letter maps (ß -> ss, æ -> ae, œ -> oe, ø -> o, đ/ð -> d, ł -> l,
/// ı -> i, ħ -> h, ŧ -> t, þ -> th, ŋ -> ng; Cyrillic і/ї -> и, є -> е, ґ -> г). Whisper's casing, accents and
/// punctuation then don't matter: "Echo, clipé a esto" folds to "echo clipe a esto".
fn fold_into(ch: char, out: &mut String) {
    let o = ch as u32;
    if o < 0x80 {
        out.push((o as u8).to_ascii_lowercase() as char);
        return;
    }
    if (0x30A1..=0x30F6).contains(&o) {
        if let Some(c) = char::from_u32(o - 0x60) {
            out.push(c);
        }
        return;
    }
    if (0x3040..=0x30FF).contains(&o) {
        out.push(ch); // kana: keep the precomposed character (NFD would split ぷ into ふ + mark)
        return;
    }
    if let Ok(i) = FOLD_MAP.binary_search_by_key(&ch, |&(c, _)| c) {
        out.push_str(FOLD_MAP[i].1);
        return;
    }
    for c in ch.to_lowercase() {
        out.push(c);
    }
}

fn fold_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        fold_into(ch, &mut out);
    }
    out
}

/// Folded text split into lowercase words (punctuation and spacing drop out): "Echo, clip it!" -> ["echo", "clip", "it"].
fn tokens(text: &str) -> Vec<String> {
    let f = fold_str(text);
    let mut out = Vec::new();
    let mut cur = String::new();
    for c in f.chars() {
        if c.is_alphanumeric() {
            cur.push(c);
        } else if !cur.is_empty() {
            out.push(std::mem::take(&mut cur));
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// English command words that may end "echo clip <end>" (whisper in other languages writes "clip that" as "klip
/// dat", "clip to", "клип that"...)
const EN_END: &[&str] = &["it", "that", "this", "to", "dat", "det", "id", "tat", "tad", "tis"];
/// "echo" as whisper hears it in any language
const EN_WAKE_EXACT: &[&str] = &[
    "echo", "eko", "ekko", "eco", "ecco", "eho", "ekho", "ego", "acho", "эко", "эхо", "еко", "ехо",
];
/// glued wake ("echoclipit", "ekoclipit"): split into wake + the rest
const EN_WAKE_PREFIX: &[&str] = &["echo", "eko", "ekko", "eco", "ecco", "eho", "эко", "еко"];

/// (is a clip verb, carries its object glued on: "clipit", "clipthat", "klippet", "клипет")
fn en_verb(tok: &str) -> (bool, bool) {
    if matches!(tok, "clip" | "clips" | "klip" | "klipp" | "клип") {
        return (true, false);
    }
    if let Some(r) = tok.strip_prefix("clipp") {
        if EN_END.contains(&r) || r == "et" {
            return (true, true);
        }
    }
    if let Some(r) = tok.strip_prefix("clip") {
        if EN_END.contains(&r) {
            return (true, true);
        }
    }
    if let Some(r) = tok.strip_prefix("klipp") {
        if EN_END.contains(&r) {
            return (true, true); // no bare "et": klippet is a Scandinavian noun
        }
    }
    if let Some(r) = tok.strip_prefix("klip") {
        if EN_END.contains(&r) {
            return (true, true);
        }
    }
    if let Some(r) = tok.strip_prefix("клип") {
        if EN_END.contains(&r) || r == "ет" || r == "ит" {
            return (true, true);
        }
    }
    (false, false)
}

/// The English command in any language: a wake word, up to two words in between ("echo go clip it", "echo oh no
/// clip that"), then a clip verb and optionally "it / that / this" (also glued: "echoclipit", "clipthat"). English
/// counts in every language, so a player with Echo in Spanish can still say "Echo clip it".
fn match_english(w: &[String]) -> Option<String> {
    let n = w.len();
    for i in 0..n {
        let tok = w[i].as_str();
        if EN_WAKE_EXACT.contains(&tok) {
            for gap in 0..3usize {
                let j = i + 1 + gap;
                if j >= n {
                    break;
                }
                let (is_v, fused) = en_verb(w[j].as_str());
                if !is_v {
                    continue;
                }
                if fused {
                    return Some(w[i..=j].join(" "));
                }
                if j + 1 < n && EN_END.contains(&w[j + 1].as_str()) {
                    return Some(w[i..=j + 1].join(" "));
                }
            }
        }
        for p in EN_WAKE_PREFIX {
            if tok.starts_with(p) && tok.len() > p.len() {
                let rest = &tok[p.len()..];
                let (is_v, fused) = en_verb(rest);
                if is_v {
                    if fused {
                        return Some(w[i].clone());
                    }
                    if i + 1 < n && EN_END.contains(&w[i + 1].as_str()) {
                        return Some(format!("{} {}", w[i], w[i + 1]));
                    }
                }
                break;
            }
        }
    }
    None
}

/// One UI language's localized phrase: wake word(s), clip verb(s), object word(s) and optional articles (dets:
/// "save the clip" = det + clip noun) or filler words (fillers, at most two, between verb and object).
#[derive(Clone, Copy)]
struct Rule {
    wake: &'static [&'static str],
    wake_pairs: &'static [(&'static str, &'static str)],
    wake_prefixes: &'static [&'static str],
    verbs: &'static [&'static str],
    verbs_two: &'static [(&'static str, &'static str)],
    /// longest first, so "izveido" is tried before "izved"
    verb_prefixes: &'static [&'static str],
    /// how many letters a verb word may be heard wrong (5+ letters, same ending): "blipé" -> "clipe", "glipera" ->
    /// "clipea"; 0 = exact words only
    verb_fuzzy: u8,
    objects: &'static [&'static str],
    obj_prefixes: &'static [&'static str],
    obj_suffixes: &'static [&'static str],
    dets: &'static [&'static str],
    fillers: &'static [&'static str],
    clip_nouns: &'static [&'static str],
    object_first: bool,
}

impl Rule {
    const DEFAULT: Rule = Rule {
        wake: &[], wake_pairs: &[], wake_prefixes: &[], verbs: &[], verbs_two: &[], verb_prefixes: &[],
        verb_fuzzy: 0,
        objects: &[], obj_prefixes: &[], obj_suffixes: &[], dets: &[], fillers: &[],
        clip_nouns: &["clip", "klip"], object_first: false,
    };
}

static RULE_ES: Rule = Rule {
    wake: &["echo", "hecho", "eco", "eho", "ecco", "eclo"],
    wake_prefixes: &["echo", "eco"],
    verbs: &["clip", "clips", "clipe", "clipea", "clipei", "clipa", "cliper", "clipear", "clipar"],
    verb_prefixes: &["clip"],
    verb_fuzzy: 2,
    objects: &["eso", "esto", "ese", "esa", "aquel", "it", "that", "this"],
    dets: &["el", "la", "un", "una", "este", "ese", "aquel"],
    fillers: &["a", "al"],
    ..Rule::DEFAULT
};

static RULE_PT: Rule = Rule {
    wake: &["echo", "eco", "ecco", "eko"],
    wake_pairs: &[("e", "aku"), ("e", "acuo"), ("e", "aco"), ("e", "acu"), ("e", "co"), ("e", "ko")],
    wake_prefixes: &["echo", "eco"],
    verbs: &[
        "clip", "clips", "clipe", "clipei", "clipeia", "clipea", "salva", "salvo", "salve", "grava", "gravo", "grave",
    ],
    verb_prefixes: &["clip"],
    objects: &["isso", "isto", "it", "that", "this"],
    dets: &["o", "a", "os", "as", "um", "uma", "esse", "essa", "este", "esta"],
    fillers: &["ai", "a"],
    ..Rule::DEFAULT
};

static RULE_FR: Rule = Rule {
    wake: &["echo", "eco", "ecco"],
    wake_prefixes: &["echo", "eco"],
    verbs: &["clip", "clips", "enregistre", "enregistres", "sauvegarde", "sauvegardes"],
    verb_prefixes: &["clip"],
    objects: &["ca", "sa", "it", "that", "this"],
    dets: &["le", "la", "les", "un", "une", "ce", "cet", "cette", "mon", "ton"],
    ..Rule::DEFAULT
};

static RULE_DE: Rule = Rule {
    wake: &["echo", "eko", "ekko"],
    wake_prefixes: &["echo", "eko"],
    verbs: &["klipp", "klippt", "clipp", "mach", "mache", "speichere", "speicher", "clip", "clips"],
    verb_prefixes: &["clip"],
    objects: &["das", "it", "that", "this"],
    dets: &["der", "die", "das", "den", "dem", "ein", "eine", "einen", "einem", "einer"],
    ..Rule::DEFAULT
};

static RULE_IT: Rule = Rule {
    wake: &["ecco", "eco", "echo"],
    wake_prefixes: &["ecco", "eco", "echo"],
    verbs: &["clippa", "clip", "clips", "salva", "salvo", "salvi", "registra", "fai"],
    verb_prefixes: &["clip"],
    objects: &["questo", "questa", "it", "that", "this"],
    dets: &["il", "lo", "la", "i", "gli", "le", "un", "uno", "una", "quel", "quello", "quella"],
    ..Rule::DEFAULT
};

static RULE_NL: Rule = Rule {
    wake: &["ego", "echo", "eko", "eco", "ecco"],
    wake_prefixes: &["echo", "eko", "eco"],
    verbs: &["klip", "clip", "clips", "sla", "bewaard", "bewaar", "maak"],
    verb_prefixes: &["clip"],
    objects: &["dit", "dat", "die", "deze", "it", "that", "this"],
    dets: &["de", "het", "een", "die", "deze", "dit"],
    ..Rule::DEFAULT
};

static RULE_PL: Rule = Rule {
    wake: &["echo", "eho", "eko", "ekko"],
    wake_prefixes: &["echo", "eko"],
    verbs: &["zapisz", "nagraj", "klip", "clip", "klips", "clips"],
    verb_prefixes: &["klip", "clip"],
    objects: &["to", "tamto", "te", "it", "that", "this"],
    dets: &["ten", "ta", "te", "to", "jeden", "jedna"],
    ..Rule::DEFAULT
};

static RULE_CS: Rule = Rule {
    wake: &["echo", "echou", "jeho", "hecho", "eho", "eko", "ekko"],
    wake_prefixes: &["echo", "eko"],
    verbs: &["uloz", "ulos"],
    verb_prefixes: &["uloz", "ulos"],
    objects: &["to", "tohle", "klip", "klipp", "it", "that", "this", "dat"],
    obj_prefixes: &["to", "tento", "klip", "klipp"],
    dets: &["ten", "tenhle", "ta", "tu", "to", "tohle", "tento", "tuto"],
    ..Rule::DEFAULT
};

static RULE_DA: Rule = Rule {
    wake: &["ego", "echo", "eko", "ekko", "eku"],
    wake_prefixes: &["echo", "eko"],
    verbs: &["klip", "clip", "optag", "optage", "optager"],
    verbs_two: &[("op", "til")],
    verb_prefixes: &["clip"],
    objects: &["det", "dig", "dette"],
    dets: &["et", "en", "det", "den", "de", "dette", "denne"],
    fillers: &["i"],
    ..Rule::DEFAULT
};

static RULE_NO: Rule = Rule {
    wake: &["echo", "eko", "ekko", "akku", "akkur", "akkurat"],
    wake_prefixes: &["echo", "eko", "ekko"],
    verbs: &["lagre", "lag", "ta", "tar"],
    objects: &["klippet", "dette", "datte", "det", "denne"],
    obj_suffixes: &["klippet", "clipet"],
    dets: &["et", "en", "dette", "denne", "det", "den"],
    fillers: &["opp", "op"],
    ..Rule::DEFAULT
};

static RULE_SV: Rule = Rule {
    wake: &["echo", "eko", "ekko"],
    wake_prefixes: &["echo", "eko"],
    verbs: &["spara", "spela", "gor", "klipp", "klip", "clip"],
    objects: &["klippet", "det", "detta", "den", "it", "that", "this"],
    dets: &["ett", "en", "det", "den", "detta"],
    fillers: &["in"],
    ..Rule::DEFAULT
};

static RULE_TR: Rule = Rule {
    wake: &["eko", "ekko", "echo", "ekork"],
    wake_prefixes: &["echo", "eko"],
    verbs: &["kaydet", "kayded"],
    objects: &["clip", "klip", "kilibi", "klibi", "bunu", "sunu", "klipp"],
    obj_prefixes: &["klip", "clip", "klib", "kil", "kli", "bun", "sun"],
    object_first: true,
    ..Rule::DEFAULT
};

static RULE_RU: Rule = Rule {
    wake: &["эхо", "эха", "эко"],
    verbs: &["сохраняи", "сохрани", "запиши", "сделаи"],
    objects: &["это"],
    dets: &["этот", "эту", "это", "эти"],
    clip_nouns: &["clip", "klip", "клип", "кліп"],
    ..Rule::DEFAULT
};

static RULE_UK: Rule = Rule {
    wake: &["ехо", "эхо", "еко"],
    verbs: &["запиши", "збережи", "зроби", "зборожи"],
    objects: &["це"],
    dets: &["цеи", "цю", "це", "ци"],
    clip_nouns: &["clip", "klip", "клип", "кліп"],
    ..Rule::DEFAULT
};

static RULE_LT: Rule = Rule {
    wake: &["eho", "echo", "acho", "eko"],
    wake_prefixes: &["echo", "eho"],
    verbs: &["issaugok", "isaugok", "saugok", "klip", "clip"],
    verbs_two: &[("is", "saugok")],
    objects: &["tai", "is"],
    ..Rule::DEFAULT
};

static RULE_LV: Rule = Rule {
    wake: &["eho", "peko", "eco", "echo", "eko"],
    wake_prefixes: &["echo", "eko"],
    verbs: &["uznem", "izvedo", "izveido", "saglaba", "ieraksti", "ierak"],
    verb_prefixes: &["izveido", "saglaba", "uznem", "izved", "ierak"],
    objects: &["tu", "to", "klipu"],
    ..Rule::DEFAULT
};

static RULE_VI: Rule = Rule {
    wake: &["ekko", "ego", "ecco", "echo", "eco"],
    wake_prefixes: &["echo", "eco"],
    verbs: &["luu", "quay", "giu", "tao"],
    objects: &["nay", "lai"],
    ..Rule::DEFAULT
};

static RULE_HU: Rule = Rule {
    wake: &["ekho", "eko", "ekko", "echo", "ekor", "erko"],
    wake_prefixes: &["echo", "eko"],
    verbs: &["menzdel", "mentsdel", "mentsd", "vagt", "vagd"],
    objects: &["ezt", "azt", "kieszt"],
    dets: &["a", "az"],
    fillers: &["el", "ki"],
    ..Rule::DEFAULT
};

static RULE_FO: Rule = Rule {
    wake: &["echo", "eko", "ekko"],
    wake_prefixes: &["echo", "eko"],
    verbs: &["goym", "klipp", "clip"],
    verb_prefixes: &["klipp", "clip"],
    objects: &["tad", "hetta", "klippid"],
    ..Rule::DEFAULT
};

fn rule_for(lang: &str) -> Option<&'static Rule> {
    Some(match lang {
        "es" => &RULE_ES,
        "pt" => &RULE_PT,
        "fr" => &RULE_FR,
        "de" => &RULE_DE,
        "it" => &RULE_IT,
        "nl" => &RULE_NL,
        "pl" => &RULE_PL,
        "cs" => &RULE_CS,
        "da" => &RULE_DA,
        "no" => &RULE_NO,
        "sv" => &RULE_SV,
        "tr" => &RULE_TR,
        "ru" => &RULE_RU,
        "uk" => &RULE_UK,
        "lt" => &RULE_LT,
        "lv" => &RULE_LV,
        "vi" => &RULE_VI,
        "hu" => &RULE_HU,
        "fo" => &RULE_FO,
        _ => return None,
    })
}

fn is_clip_noun(tok: &str, rule: &Rule) -> bool {
    rule.clip_nouns.iter().any(|p| tok.starts_with(p))
}

fn obj_token_ok(tok: &str, rule: &Rule) -> bool {
    rule.objects.contains(&tok)
        || rule.obj_prefixes.iter().any(|p| tok.starts_with(p))
        || rule.obj_suffixes.iter().any(|s| tok.ends_with(s))
        || is_clip_noun(tok, rule)
}

/// the object word(s) at `seq[p]`: 2 = article + clip noun ("el clip", "o clipe"), 1 = object word, 0 = none
fn obj_at(seq: &[&str], p: usize, rule: &Rule) -> usize {
    if p >= seq.len() {
        return 0;
    }
    let tok = seq[p];
    if rule.dets.contains(&tok) && p + 1 < seq.len() && is_clip_noun(seq[p + 1], rule) {
        return 2;
    }
    if obj_token_ok(tok, rule) {
        1
    } else {
        0
    }
}

/// Whether `a` and `b` are at most `max` single-letter edits apart (insert, delete, replace): whisper hears "clipea"
/// as "glipera" / "glepea" and "clipe" as "blipé" / "clave" (19 Dec 2026).
fn edit_close(a: &str, b: &str, max: usize) -> bool {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    if a.len().abs_diff(b.len()) > max {
        return false;
    }
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.iter().enumerate() {
        let mut cur = vec![i + 1];
        let mut row_min = i + 1;
        for (j, cb) in b.iter().enumerate() {
            let v = (prev[j] + if ca == cb { 0 } else { 1 }).min(prev[j + 1] + 1).min(cur[j] + 1);
            cur.push(v);
            row_min = row_min.min(v);
        }
        if row_min > max {
            return false;
        }
        prev = cur;
    }
    prev[b.len()] <= max
}

/// (tokens used, object already glued onto the verb) at `seq[p]`: "optag" = 1, "op til" = 2, "izveidoklipu" = 1 + glued
fn verb_at(seq: &[&str], p: usize, rule: &Rule) -> (usize, bool) {
    if p >= seq.len() {
        return (0, false);
    }
    let tok = seq[p];
    if p + 1 < seq.len() && rule.verbs_two.iter().any(|&(a, b)| a == tok && b == seq[p + 1]) {
        return (2, false);
    }
    if rule.verbs.contains(&tok) {
        return (1, false);
    }
    for pre in rule.verb_prefixes {
        if tok.starts_with(pre) && tok.len() > pre.len() {
            let rest = &tok[pre.len()..];
            if obj_token_ok(rest, rule) {
                return (1, true);
            }
        }
    }
    // a misheard verb word: 5+ letters, at most one letter more or less, keeping the same verb ending (so English
    // "clipped" is not "clipea")
    if rule.verb_fuzzy > 0 {
        let n = tok.chars().count();
        let last = tok.chars().last();
        if n >= 5 && rule.verbs.iter().any(|v| {
            v.chars().count() >= 5 && v.chars().count().abs_diff(n) <= 1 && v.chars().last() == last
                && edit_close(tok, v, rule.verb_fuzzy as usize)
        }) {
            return (1, false);
        }
    }
    (0, false)
}

/// a wake at `w[i]`: (words it takes, rest of a glued wake such as "echoclipit" -> "clipit")
fn wake_at<'a>(w: &'a [String], i: usize, rule: &Rule) -> Option<(usize, Option<&'a str>)> {
    let tok = w[i].as_str();
    if i + 1 < w.len() && rule.wake_pairs.iter().any(|&(a, b)| a == tok && b == w[i + 1].as_str()) {
        return Some((2, None));
    }
    if rule.wake.contains(&tok) {
        return Some((1, None));
    }
    for p in rule.wake_prefixes {
        if tok.starts_with(p) && tok.len() > p.len() {
            return Some((1, Some(&tok[p.len()..])));
        }
    }
    None
}

/// tokens used by "verb [up to two fillers] object" (or "object [fillers] verb" in Turkish) at the start of `seq`, or 0
fn command(seq: &[&str], rule: &Rule) -> usize {
    let (vc, fused) = verb_at(seq, 0, rule);
    if vc > 0 {
        if fused {
            return vc;
        }
        let mut p = vc;
        let mut skipped = 0;
        while p < seq.len() && skipped < 2 && rule.fillers.contains(&seq[p]) {
            p += 1;
            skipped += 1;
        }
        let olen = obj_at(seq, p, rule);
        if olen > 0 {
            return p + olen;
        }
    }
    if rule.object_first {
        let olen = obj_at(seq, 0, rule);
        if olen > 0 {
            let mut p = olen;
            let mut skipped = 0;
            while p < seq.len() && skipped < 2 && rule.fillers.contains(&seq[p]) {
                p += 1;
                skipped += 1;
            }
            let (vc, _) = verb_at(seq, p, rule);
            if vc > 0 {
                return p + vc;
            }
        }
    }
    0
}

fn match_lang(w: &[String], rule: &Rule) -> Option<String> {
    let n = w.len();
    for i in 0..n {
        let Some((wake_len, synth)) = wake_at(w, i, rule) else { continue };
        if let Some(s) = synth {
            // the rest of the glued wake counts as the wake word; the words after it follow as usual
            let mut seq: Vec<&str> = Vec::with_capacity(n - i);
            seq.push(s);
            seq.extend(w[i + 1..].iter().map(String::as_str));
            let consumed = command(&seq, rule);
            if consumed > 0 {
                return Some(w[i..=i + consumed - 1].join(" "));
            }
        } else {
            let seq: Vec<&str> = w[i + wake_len..].iter().map(String::as_str).collect();
            let consumed = command(&seq, rule);
            if consumed > 0 {
                return Some(w[i..=i + wake_len + consumed - 1].join(" "));
            }
        }
    }
    None
}

const JA_ACTIONS: &[&str] = &[
    "くりぷして", "くりぷしろ", "くりぷせよ", "くりぷと", "くりぷいと",
    "ほぞんして", "ほぞんしろ", "ほぞんせよ",
    "保存して", "保存しろ", "保存せよ",
    "clipit", "clipthat", "clipthis",
];

/// Japanese text folded and squeezed: punctuation, ー and small っ dropped, so エコー、クリップして -> えこくりぷして
fn ja_compact(text: &str) -> String {
    let f = fold_str(text);
    let mut out = String::new();
    for c in f.chars() {
        if c == 'ー' || c == 'っ' {
            continue;
        }
        if c.is_alphanumeric() {
            out.push(c);
        }
    }
    out
}

/// "えこ" / "えっこ" + an action ("くりぷして", "ほぞんして", "保存して", "clipit"...) within four spare characters
fn match_ja(text: &str) -> Option<String> {
    let c = ja_compact(text);
    for wake in ["えこ", "えっこ"] {
        if !c.starts_with(wake) {
            continue;
        }
        let mut rest = &c[wake.len()..];
        if rest.starts_with('う') || rest.starts_with('ー') {
            if let Some(ch) = rest.chars().next() {
                rest = &rest[ch.len_utf8()..];
            }
        }
        for act in JA_ACTIONS {
            if rest.ends_with(act) && rest.chars().count() - act.chars().count() <= 4 {
                return Some(c.clone());
            }
        }
    }
    None
}

/// The clip command in what was said, if any. English ("echo clip it" / "echo clip that" / "echo clip this",
/// "echoclipit"...) counts in every language; otherwise `lang` picks the localized phrase (the caller passes the
/// code already normalized by recorder::voice_lang; any unknown code still accepts English, as the prototype does).
/// Returns the matched words joined, so logging it never logs the rest of what was said.
pub fn clip_command(text: &str, lang: &str) -> Option<String> {
    let w = tokens(text);
    let en = match_english(&w);
    if lang == "en" {
        if en.is_some() {
            return en;
        }
        if text.chars().any(|c| ('\u{3040}'..='\u{30ff}').contains(&c)) {
            return match_ja(text);
        }
        return None;
    }
    if en.is_some() {
        return en;
    }
    if lang == "ja" {
        return match_ja(text);
    }
    let rule = rule_for(lang)?;
    match_lang(&w, rule)
}

/// Does this text say the clip command (English in any language, or `lang`'s localized phrase)?
pub fn is_clip_command(text: &str, lang: &str) -> bool {
    clip_command(text, lang).is_some()
}

// Generated by analysis/echoclip-features/gen_fold_table.py from matcher_proto.py: lowercase + strip marks
// + special maps (ß->ss, æ->ae, ø->o, ð/đ->d, ł->l, ı->i, þ->th, ŋ->ng, Cyrillic і/ї/є/ґ), sorted by code point.
static FOLD_MAP: &[(char, &str)] = &[
    ('\u{00c0}', "a"), ('\u{00c1}', "a"), ('\u{00c2}', "a"), ('\u{00c3}', "a"), ('\u{00c4}', "a"), ('\u{00c5}', "a"),
    ('\u{00c6}', "ae"), ('\u{00c7}', "c"), ('\u{00c8}', "e"), ('\u{00c9}', "e"), ('\u{00ca}', "e"), ('\u{00cb}', "e"),
    ('\u{00cc}', "i"), ('\u{00cd}', "i"), ('\u{00ce}', "i"), ('\u{00cf}', "i"), ('\u{00d0}', "d"), ('\u{00d1}', "n"),
    ('\u{00d2}', "o"), ('\u{00d3}', "o"), ('\u{00d4}', "o"), ('\u{00d5}', "o"), ('\u{00d6}', "o"), ('\u{00d8}', "o"),
    ('\u{00d9}', "u"), ('\u{00da}', "u"), ('\u{00db}', "u"), ('\u{00dc}', "u"), ('\u{00dd}', "y"), ('\u{00de}', "th"),
    ('\u{00df}', "ss"), ('\u{00e0}', "a"), ('\u{00e1}', "a"), ('\u{00e2}', "a"), ('\u{00e3}', "a"), ('\u{00e4}', "a"),
    ('\u{00e5}', "a"), ('\u{00e6}', "ae"), ('\u{00e7}', "c"), ('\u{00e8}', "e"), ('\u{00e9}', "e"), ('\u{00ea}', "e"),
    ('\u{00eb}', "e"), ('\u{00ec}', "i"), ('\u{00ed}', "i"), ('\u{00ee}', "i"), ('\u{00ef}', "i"), ('\u{00f0}', "d"),
    ('\u{00f1}', "n"), ('\u{00f2}', "o"), ('\u{00f3}', "o"), ('\u{00f4}', "o"), ('\u{00f5}', "o"), ('\u{00f6}', "o"),
    ('\u{00f8}', "o"), ('\u{00f9}', "u"), ('\u{00fa}', "u"), ('\u{00fb}', "u"), ('\u{00fc}', "u"), ('\u{00fd}', "y"),
    ('\u{00fe}', "th"), ('\u{00ff}', "y"), ('\u{0100}', "a"), ('\u{0101}', "a"), ('\u{0102}', "a"), ('\u{0103}', "a"),
    ('\u{0104}', "a"), ('\u{0105}', "a"), ('\u{0106}', "c"), ('\u{0107}', "c"), ('\u{0108}', "c"), ('\u{0109}', "c"),
    ('\u{010a}', "c"), ('\u{010b}', "c"), ('\u{010c}', "c"), ('\u{010d}', "c"), ('\u{010e}', "d"), ('\u{010f}', "d"),
    ('\u{0110}', "d"), ('\u{0111}', "d"), ('\u{0112}', "e"), ('\u{0113}', "e"), ('\u{0114}', "e"), ('\u{0115}', "e"),
    ('\u{0116}', "e"), ('\u{0117}', "e"), ('\u{0118}', "e"), ('\u{0119}', "e"), ('\u{011a}', "e"), ('\u{011b}', "e"),
    ('\u{011c}', "g"), ('\u{011d}', "g"), ('\u{011e}', "g"), ('\u{011f}', "g"), ('\u{0120}', "g"), ('\u{0121}', "g"),
    ('\u{0122}', "g"), ('\u{0123}', "g"), ('\u{0124}', "h"), ('\u{0125}', "h"), ('\u{0126}', "h"), ('\u{0127}', "h"),
    ('\u{0128}', "i"), ('\u{0129}', "i"), ('\u{012a}', "i"), ('\u{012b}', "i"), ('\u{012c}', "i"), ('\u{012d}', "i"),
    ('\u{012e}', "i"), ('\u{012f}', "i"), ('\u{0130}', "i"), ('\u{0131}', "i"), ('\u{0132}', "ĳ"), ('\u{0134}', "j"),
    ('\u{0135}', "j"), ('\u{0136}', "k"), ('\u{0137}', "k"), ('\u{0139}', "l"), ('\u{013a}', "l"), ('\u{013b}', "l"),
    ('\u{013c}', "l"), ('\u{013d}', "l"), ('\u{013e}', "l"), ('\u{013f}', "ŀ"), ('\u{0141}', "l"), ('\u{0142}', "l"),
    ('\u{0143}', "n"), ('\u{0144}', "n"), ('\u{0145}', "n"), ('\u{0146}', "n"), ('\u{0147}', "n"), ('\u{0148}', "n"),
    ('\u{014a}', "ng"), ('\u{014b}', "ng"), ('\u{014c}', "o"), ('\u{014d}', "o"), ('\u{014e}', "o"), ('\u{014f}', "o"),
    ('\u{0150}', "o"), ('\u{0151}', "o"), ('\u{0152}', "oe"), ('\u{0153}', "oe"), ('\u{0154}', "r"), ('\u{0155}', "r"),
    ('\u{0156}', "r"), ('\u{0157}', "r"), ('\u{0158}', "r"), ('\u{0159}', "r"), ('\u{015a}', "s"), ('\u{015b}', "s"),
    ('\u{015c}', "s"), ('\u{015d}', "s"), ('\u{015e}', "s"), ('\u{015f}', "s"), ('\u{0160}', "s"), ('\u{0161}', "s"),
    ('\u{0162}', "t"), ('\u{0163}', "t"), ('\u{0164}', "t"), ('\u{0165}', "t"), ('\u{0166}', "t"), ('\u{0167}', "t"),
    ('\u{0168}', "u"), ('\u{0169}', "u"), ('\u{016a}', "u"), ('\u{016b}', "u"), ('\u{016c}', "u"), ('\u{016d}', "u"),
    ('\u{016e}', "u"), ('\u{016f}', "u"), ('\u{0170}', "u"), ('\u{0171}', "u"), ('\u{0172}', "u"), ('\u{0173}', "u"),
    ('\u{0174}', "w"), ('\u{0175}', "w"), ('\u{0176}', "y"), ('\u{0177}', "y"), ('\u{0178}', "y"), ('\u{0179}', "z"),
    ('\u{017a}', "z"), ('\u{017b}', "z"), ('\u{017c}', "z"), ('\u{017d}', "z"), ('\u{017e}', "z"), ('\u{0181}', "ɓ"),
    ('\u{0182}', "ƃ"), ('\u{0184}', "ƅ"), ('\u{0186}', "ɔ"), ('\u{0187}', "ƈ"), ('\u{0189}', "ɖ"), ('\u{018a}', "ɗ"),
    ('\u{018b}', "ƌ"), ('\u{018e}', "ǝ"), ('\u{018f}', "ə"), ('\u{0190}', "ɛ"), ('\u{0191}', "ƒ"), ('\u{0193}', "ɠ"),
    ('\u{0194}', "ɣ"), ('\u{0196}', "ɩ"), ('\u{0197}', "ɨ"), ('\u{0198}', "ƙ"), ('\u{019c}', "ɯ"), ('\u{019d}', "ɲ"),
    ('\u{019f}', "ɵ"), ('\u{01a0}', "o"), ('\u{01a1}', "o"), ('\u{01a2}', "ƣ"), ('\u{01a4}', "ƥ"), ('\u{01a6}', "ʀ"),
    ('\u{01a7}', "ƨ"), ('\u{01a9}', "ʃ"), ('\u{01ac}', "ƭ"), ('\u{01ae}', "ʈ"), ('\u{01af}', "u"), ('\u{01b0}', "u"),
    ('\u{01b1}', "ʊ"), ('\u{01b2}', "ʋ"), ('\u{01b3}', "ƴ"), ('\u{01b5}', "ƶ"), ('\u{01b7}', "ʒ"), ('\u{01b8}', "ƹ"),
    ('\u{01bc}', "ƽ"), ('\u{01c4}', "ǆ"), ('\u{01c5}', "ǆ"), ('\u{01c7}', "ǉ"), ('\u{01c8}', "ǉ"), ('\u{01ca}', "ǌ"),
    ('\u{01cb}', "ǌ"), ('\u{01cd}', "a"), ('\u{01ce}', "a"), ('\u{01cf}', "i"), ('\u{01d0}', "i"), ('\u{01d1}', "o"),
    ('\u{01d2}', "o"), ('\u{01d3}', "u"), ('\u{01d4}', "u"), ('\u{01d5}', "u"), ('\u{01d6}', "u"), ('\u{01d7}', "u"),
    ('\u{01d8}', "u"), ('\u{01d9}', "u"), ('\u{01da}', "u"), ('\u{01db}', "u"), ('\u{01dc}', "u"), ('\u{01de}', "a"),
    ('\u{01df}', "a"), ('\u{01e0}', "a"), ('\u{01e1}', "a"), ('\u{01e2}', "ae"), ('\u{01e3}', "ae"), ('\u{01e4}', "ǥ"),
    ('\u{01e6}', "g"), ('\u{01e7}', "g"), ('\u{01e8}', "k"), ('\u{01e9}', "k"), ('\u{01ea}', "o"), ('\u{01eb}', "o"),
    ('\u{01ec}', "o"), ('\u{01ed}', "o"), ('\u{01ee}', "ʒ"), ('\u{01ef}', "ʒ"), ('\u{01f0}', "j"), ('\u{01f1}', "ǳ"),
    ('\u{01f2}', "ǳ"), ('\u{01f4}', "g"), ('\u{01f5}', "g"), ('\u{01f6}', "ƕ"), ('\u{01f7}', "ƿ"), ('\u{01f8}', "n"),
    ('\u{01f9}', "n"), ('\u{01fa}', "a"), ('\u{01fb}', "a"), ('\u{01fc}', "ae"), ('\u{01fd}', "ae"), ('\u{01fe}', "o"),
    ('\u{01ff}', "o"), ('\u{0200}', "a"), ('\u{0201}', "a"), ('\u{0202}', "a"), ('\u{0203}', "a"), ('\u{0204}', "e"),
    ('\u{0205}', "e"), ('\u{0206}', "e"), ('\u{0207}', "e"), ('\u{0208}', "i"), ('\u{0209}', "i"), ('\u{020a}', "i"),
    ('\u{020b}', "i"), ('\u{020c}', "o"), ('\u{020d}', "o"), ('\u{020e}', "o"), ('\u{020f}', "o"), ('\u{0210}', "r"),
    ('\u{0211}', "r"), ('\u{0212}', "r"), ('\u{0213}', "r"), ('\u{0214}', "u"), ('\u{0215}', "u"), ('\u{0216}', "u"),
    ('\u{0217}', "u"), ('\u{0218}', "s"), ('\u{0219}', "s"), ('\u{021a}', "t"), ('\u{021b}', "t"), ('\u{021c}', "ȝ"),
    ('\u{021e}', "h"), ('\u{021f}', "h"), ('\u{0220}', "ƞ"), ('\u{0222}', "ȣ"), ('\u{0224}', "ȥ"), ('\u{0226}', "a"),
    ('\u{0227}', "a"), ('\u{0228}', "e"), ('\u{0229}', "e"), ('\u{022a}', "o"), ('\u{022b}', "o"), ('\u{022c}', "o"),
    ('\u{022d}', "o"), ('\u{022e}', "o"), ('\u{022f}', "o"), ('\u{0230}', "o"), ('\u{0231}', "o"), ('\u{0232}', "y"),
    ('\u{0233}', "y"), ('\u{023a}', "ⱥ"), ('\u{023b}', "ȼ"), ('\u{023d}', "ƚ"), ('\u{023e}', "ⱦ"), ('\u{0241}', "ɂ"),
    ('\u{0243}', "ƀ"), ('\u{0244}', "ʉ"), ('\u{0245}', "ʌ"), ('\u{0246}', "ɇ"), ('\u{0248}', "ɉ"), ('\u{024a}', "ɋ"),
    ('\u{024c}', "ɍ"), ('\u{024e}', "ɏ"), ('\u{0300}', ""), ('\u{0301}', ""), ('\u{0302}', ""), ('\u{0303}', ""),
    ('\u{0304}', ""), ('\u{0305}', ""), ('\u{0306}', ""), ('\u{0307}', ""), ('\u{0308}', ""), ('\u{0309}', ""),
    ('\u{030a}', ""), ('\u{030b}', ""), ('\u{030c}', ""), ('\u{030d}', ""), ('\u{030e}', ""), ('\u{030f}', ""),
    ('\u{0310}', ""), ('\u{0311}', ""), ('\u{0312}', ""), ('\u{0313}', ""), ('\u{0314}', ""), ('\u{0315}', ""),
    ('\u{0316}', ""), ('\u{0317}', ""), ('\u{0318}', ""), ('\u{0319}', ""), ('\u{031a}', ""), ('\u{031b}', ""),
    ('\u{031c}', ""), ('\u{031d}', ""), ('\u{031e}', ""), ('\u{031f}', ""), ('\u{0320}', ""), ('\u{0321}', ""),
    ('\u{0322}', ""), ('\u{0323}', ""), ('\u{0324}', ""), ('\u{0325}', ""), ('\u{0326}', ""), ('\u{0327}', ""),
    ('\u{0328}', ""), ('\u{0329}', ""), ('\u{032a}', ""), ('\u{032b}', ""), ('\u{032c}', ""), ('\u{032d}', ""),
    ('\u{032e}', ""), ('\u{032f}', ""), ('\u{0330}', ""), ('\u{0331}', ""), ('\u{0332}', ""), ('\u{0333}', ""),
    ('\u{0334}', ""), ('\u{0335}', ""), ('\u{0336}', ""), ('\u{0337}', ""), ('\u{0338}', ""), ('\u{0339}', ""),
    ('\u{033a}', ""), ('\u{033b}', ""), ('\u{033c}', ""), ('\u{033d}', ""), ('\u{033e}', ""), ('\u{033f}', ""),
    ('\u{0340}', ""), ('\u{0341}', ""), ('\u{0342}', ""), ('\u{0343}', ""), ('\u{0344}', ""), ('\u{0345}', ""),
    ('\u{0346}', ""), ('\u{0347}', ""), ('\u{0348}', ""), ('\u{0349}', ""), ('\u{034a}', ""), ('\u{034b}', ""),
    ('\u{034c}', ""), ('\u{034d}', ""), ('\u{034e}', ""), ('\u{034f}', ""), ('\u{0350}', ""), ('\u{0351}', ""),
    ('\u{0352}', ""), ('\u{0353}', ""), ('\u{0354}', ""), ('\u{0355}', ""), ('\u{0356}', ""), ('\u{0357}', ""),
    ('\u{0358}', ""), ('\u{0359}', ""), ('\u{035a}', ""), ('\u{035b}', ""), ('\u{035c}', ""), ('\u{035d}', ""),
    ('\u{035e}', ""), ('\u{035f}', ""), ('\u{0360}', ""), ('\u{0361}', ""), ('\u{0362}', ""), ('\u{0363}', ""),
    ('\u{0364}', ""), ('\u{0365}', ""), ('\u{0366}', ""), ('\u{0367}', ""), ('\u{0368}', ""), ('\u{0369}', ""),
    ('\u{036a}', ""), ('\u{036b}', ""), ('\u{036c}', ""), ('\u{036d}', ""), ('\u{036e}', ""), ('\u{036f}', ""),
    ('\u{0400}', "е"), ('\u{0401}', "е"), ('\u{0402}', "ђ"), ('\u{0403}', "г"), ('\u{0404}', "е"), ('\u{0405}', "ѕ"),
    ('\u{0406}', "и"), ('\u{0407}', "и"), ('\u{0408}', "ј"), ('\u{0409}', "љ"), ('\u{040a}', "њ"), ('\u{040b}', "ћ"),
    ('\u{040c}', "к"), ('\u{040d}', "и"), ('\u{040e}', "у"), ('\u{040f}', "џ"), ('\u{0410}', "а"), ('\u{0411}', "б"),
    ('\u{0412}', "в"), ('\u{0413}', "г"), ('\u{0414}', "д"), ('\u{0415}', "е"), ('\u{0416}', "ж"), ('\u{0417}', "з"),
    ('\u{0418}', "и"), ('\u{0419}', "и"), ('\u{041a}', "к"), ('\u{041b}', "л"), ('\u{041c}', "м"), ('\u{041d}', "н"),
    ('\u{041e}', "о"), ('\u{041f}', "п"), ('\u{0420}', "р"), ('\u{0421}', "с"), ('\u{0422}', "т"), ('\u{0423}', "у"),
    ('\u{0424}', "ф"), ('\u{0425}', "х"), ('\u{0426}', "ц"), ('\u{0427}', "ч"), ('\u{0428}', "ш"), ('\u{0429}', "щ"),
    ('\u{042a}', "ъ"), ('\u{042b}', "ы"), ('\u{042c}', "ь"), ('\u{042d}', "э"), ('\u{042e}', "ю"), ('\u{042f}', "я"),
    ('\u{0439}', "и"), ('\u{0450}', "е"), ('\u{0451}', "е"), ('\u{0453}', "г"), ('\u{0454}', "е"), ('\u{0456}', "и"),
    ('\u{0457}', "и"), ('\u{045c}', "к"), ('\u{045d}', "и"), ('\u{045e}', "у"), ('\u{0460}', "ѡ"), ('\u{0462}', "ѣ"),
    ('\u{0464}', "ѥ"), ('\u{0466}', "ѧ"), ('\u{0468}', "ѩ"), ('\u{046a}', "ѫ"), ('\u{046c}', "ѭ"), ('\u{046e}', "ѯ"),
    ('\u{0470}', "ѱ"), ('\u{0472}', "ѳ"), ('\u{0474}', "ѵ"), ('\u{0476}', "ѵ"), ('\u{0477}', "ѵ"), ('\u{0478}', "ѹ"),
    ('\u{047a}', "ѻ"), ('\u{047c}', "ѽ"), ('\u{047e}', "ѿ"), ('\u{0480}', "ҁ"), ('\u{0483}', ""), ('\u{0484}', ""),
    ('\u{0485}', ""), ('\u{0486}', ""), ('\u{0487}', ""), ('\u{048a}', "ҋ"), ('\u{048c}', "ҍ"), ('\u{048e}', "ҏ"),
    ('\u{0490}', "г"), ('\u{0491}', "г"), ('\u{0492}', "ғ"), ('\u{0494}', "ҕ"), ('\u{0496}', "җ"), ('\u{0498}', "ҙ"),
    ('\u{049a}', "қ"), ('\u{049c}', "ҝ"), ('\u{049e}', "ҟ"), ('\u{04a0}', "ҡ"), ('\u{04a2}', "ң"), ('\u{04a4}', "ҥ"),
    ('\u{04a6}', "ҧ"), ('\u{04a8}', "ҩ"), ('\u{04aa}', "ҫ"), ('\u{04ac}', "ҭ"), ('\u{04ae}', "ү"), ('\u{04b0}', "ұ"),
    ('\u{04b2}', "ҳ"), ('\u{04b4}', "ҵ"), ('\u{04b6}', "ҷ"), ('\u{04b8}', "ҹ"), ('\u{04ba}', "һ"), ('\u{04bc}', "ҽ"),
    ('\u{04be}', "ҿ"), ('\u{04c0}', "ӏ"), ('\u{04c1}', "ж"), ('\u{04c2}', "ж"), ('\u{04c3}', "ӄ"), ('\u{04c5}', "ӆ"),
    ('\u{04c7}', "ӈ"), ('\u{04c9}', "ӊ"), ('\u{04cb}', "ӌ"), ('\u{04cd}', "ӎ"), ('\u{04d0}', "а"), ('\u{04d1}', "а"),
    ('\u{04d2}', "а"), ('\u{04d3}', "а"), ('\u{04d4}', "ӕ"), ('\u{04d6}', "е"), ('\u{04d7}', "е"), ('\u{04d8}', "ә"),
    ('\u{04da}', "ә"), ('\u{04db}', "ә"), ('\u{04dc}', "ж"), ('\u{04dd}', "ж"), ('\u{04de}', "з"), ('\u{04df}', "з"),
    ('\u{04e0}', "ӡ"), ('\u{04e2}', "и"), ('\u{04e3}', "и"), ('\u{04e4}', "и"), ('\u{04e5}', "и"), ('\u{04e6}', "о"),
    ('\u{04e7}', "о"), ('\u{04e8}', "ө"), ('\u{04ea}', "ө"), ('\u{04eb}', "ө"), ('\u{04ec}', "э"), ('\u{04ed}', "э"),
    ('\u{04ee}', "у"), ('\u{04ef}', "у"), ('\u{04f0}', "у"), ('\u{04f1}', "у"), ('\u{04f2}', "у"), ('\u{04f3}', "у"),
    ('\u{04f4}', "ч"), ('\u{04f5}', "ч"), ('\u{04f6}', "ӷ"), ('\u{04f8}', "ы"), ('\u{04f9}', "ы"), ('\u{04fa}', "ӻ"),
    ('\u{04fc}', "ӽ"), ('\u{04fe}', "ӿ"), ('\u{0500}', "ԁ"), ('\u{0502}', "ԃ"), ('\u{0504}', "ԅ"), ('\u{0506}', "ԇ"),
    ('\u{0508}', "ԉ"), ('\u{050a}', "ԋ"), ('\u{050c}', "ԍ"), ('\u{050e}', "ԏ"), ('\u{0510}', "ԑ"), ('\u{0512}', "ԓ"),
    ('\u{0514}', "ԕ"), ('\u{0516}', "ԗ"), ('\u{0518}', "ԙ"), ('\u{051a}', "ԛ"), ('\u{051c}', "ԝ"), ('\u{051e}', "ԟ"),
    ('\u{0520}', "ԡ"), ('\u{0522}', "ԣ"), ('\u{0524}', "ԥ"), ('\u{0526}', "ԧ"), ('\u{0528}', "ԩ"), ('\u{052a}', "ԫ"),
    ('\u{052c}', "ԭ"), ('\u{052e}', "ԯ"), ('\u{1ab0}', ""), ('\u{1ab1}', ""), ('\u{1ab2}', ""), ('\u{1ab3}', ""),
    ('\u{1ab4}', ""), ('\u{1ab5}', ""), ('\u{1ab6}', ""), ('\u{1ab7}', ""), ('\u{1ab8}', ""), ('\u{1ab9}', ""),
    ('\u{1aba}', ""), ('\u{1abb}', ""), ('\u{1abc}', ""), ('\u{1abd}', ""), ('\u{1abf}', ""), ('\u{1ac0}', ""),
    ('\u{1ac1}', ""), ('\u{1ac2}', ""), ('\u{1ac3}', ""), ('\u{1ac4}', ""), ('\u{1ac5}', ""), ('\u{1ac6}', ""),
    ('\u{1ac7}', ""), ('\u{1ac8}', ""), ('\u{1ac9}', ""), ('\u{1aca}', ""), ('\u{1acb}', ""), ('\u{1acc}', ""),
    ('\u{1acd}', ""), ('\u{1ace}', ""), ('\u{1dc0}', ""), ('\u{1dc1}', ""), ('\u{1dc2}', ""), ('\u{1dc3}', ""),
    ('\u{1dc4}', ""), ('\u{1dc5}', ""), ('\u{1dc6}', ""), ('\u{1dc7}', ""), ('\u{1dc8}', ""), ('\u{1dc9}', ""),
    ('\u{1dca}', ""), ('\u{1dcb}', ""), ('\u{1dcc}', ""), ('\u{1dcd}', ""), ('\u{1dce}', ""), ('\u{1dcf}', ""),
    ('\u{1dd0}', ""), ('\u{1dd1}', ""), ('\u{1dd2}', ""), ('\u{1dd3}', ""), ('\u{1dd4}', ""), ('\u{1dd5}', ""),
    ('\u{1dd6}', ""), ('\u{1dd7}', ""), ('\u{1dd8}', ""), ('\u{1dd9}', ""), ('\u{1dda}', ""), ('\u{1ddb}', ""),
    ('\u{1ddc}', ""), ('\u{1ddd}', ""), ('\u{1dde}', ""), ('\u{1ddf}', ""), ('\u{1de0}', ""), ('\u{1de1}', ""),
    ('\u{1de2}', ""), ('\u{1de3}', ""), ('\u{1de4}', ""), ('\u{1de5}', ""), ('\u{1de6}', ""), ('\u{1de7}', ""),
    ('\u{1de8}', ""), ('\u{1de9}', ""), ('\u{1dea}', ""), ('\u{1deb}', ""), ('\u{1dec}', ""), ('\u{1ded}', ""),
    ('\u{1dee}', ""), ('\u{1def}', ""), ('\u{1df0}', ""), ('\u{1df1}', ""), ('\u{1df2}', ""), ('\u{1df3}', ""),
    ('\u{1df4}', ""), ('\u{1df5}', ""), ('\u{1df6}', ""), ('\u{1df7}', ""), ('\u{1df8}', ""), ('\u{1df9}', ""),
    ('\u{1dfa}', ""), ('\u{1dfb}', ""), ('\u{1dfc}', ""), ('\u{1dfd}', ""), ('\u{1dfe}', ""), ('\u{1dff}', ""),
    ('\u{1e00}', "a"), ('\u{1e01}', "a"), ('\u{1e02}', "b"), ('\u{1e03}', "b"), ('\u{1e04}', "b"), ('\u{1e05}', "b"),
    ('\u{1e06}', "b"), ('\u{1e07}', "b"), ('\u{1e08}', "c"), ('\u{1e09}', "c"), ('\u{1e0a}', "d"), ('\u{1e0b}', "d"),
    ('\u{1e0c}', "d"), ('\u{1e0d}', "d"), ('\u{1e0e}', "d"), ('\u{1e0f}', "d"), ('\u{1e10}', "d"), ('\u{1e11}', "d"),
    ('\u{1e12}', "d"), ('\u{1e13}', "d"), ('\u{1e14}', "e"), ('\u{1e15}', "e"), ('\u{1e16}', "e"), ('\u{1e17}', "e"),
    ('\u{1e18}', "e"), ('\u{1e19}', "e"), ('\u{1e1a}', "e"), ('\u{1e1b}', "e"), ('\u{1e1c}', "e"), ('\u{1e1d}', "e"),
    ('\u{1e1e}', "f"), ('\u{1e1f}', "f"), ('\u{1e20}', "g"), ('\u{1e21}', "g"), ('\u{1e22}', "h"), ('\u{1e23}', "h"),
    ('\u{1e24}', "h"), ('\u{1e25}', "h"), ('\u{1e26}', "h"), ('\u{1e27}', "h"), ('\u{1e28}', "h"), ('\u{1e29}', "h"),
    ('\u{1e2a}', "h"), ('\u{1e2b}', "h"), ('\u{1e2c}', "i"), ('\u{1e2d}', "i"), ('\u{1e2e}', "i"), ('\u{1e2f}', "i"),
    ('\u{1e30}', "k"), ('\u{1e31}', "k"), ('\u{1e32}', "k"), ('\u{1e33}', "k"), ('\u{1e34}', "k"), ('\u{1e35}', "k"),
    ('\u{1e36}', "l"), ('\u{1e37}', "l"), ('\u{1e38}', "l"), ('\u{1e39}', "l"), ('\u{1e3a}', "l"), ('\u{1e3b}', "l"),
    ('\u{1e3c}', "l"), ('\u{1e3d}', "l"), ('\u{1e3e}', "m"), ('\u{1e3f}', "m"), ('\u{1e40}', "m"), ('\u{1e41}', "m"),
    ('\u{1e42}', "m"), ('\u{1e43}', "m"), ('\u{1e44}', "n"), ('\u{1e45}', "n"), ('\u{1e46}', "n"), ('\u{1e47}', "n"),
    ('\u{1e48}', "n"), ('\u{1e49}', "n"), ('\u{1e4a}', "n"), ('\u{1e4b}', "n"), ('\u{1e4c}', "o"), ('\u{1e4d}', "o"),
    ('\u{1e4e}', "o"), ('\u{1e4f}', "o"), ('\u{1e50}', "o"), ('\u{1e51}', "o"), ('\u{1e52}', "o"), ('\u{1e53}', "o"),
    ('\u{1e54}', "p"), ('\u{1e55}', "p"), ('\u{1e56}', "p"), ('\u{1e57}', "p"), ('\u{1e58}', "r"), ('\u{1e59}', "r"),
    ('\u{1e5a}', "r"), ('\u{1e5b}', "r"), ('\u{1e5c}', "r"), ('\u{1e5d}', "r"), ('\u{1e5e}', "r"), ('\u{1e5f}', "r"),
    ('\u{1e60}', "s"), ('\u{1e61}', "s"), ('\u{1e62}', "s"), ('\u{1e63}', "s"), ('\u{1e64}', "s"), ('\u{1e65}', "s"),
    ('\u{1e66}', "s"), ('\u{1e67}', "s"), ('\u{1e68}', "s"), ('\u{1e69}', "s"), ('\u{1e6a}', "t"), ('\u{1e6b}', "t"),
    ('\u{1e6c}', "t"), ('\u{1e6d}', "t"), ('\u{1e6e}', "t"), ('\u{1e6f}', "t"), ('\u{1e70}', "t"), ('\u{1e71}', "t"),
    ('\u{1e72}', "u"), ('\u{1e73}', "u"), ('\u{1e74}', "u"), ('\u{1e75}', "u"), ('\u{1e76}', "u"), ('\u{1e77}', "u"),
    ('\u{1e78}', "u"), ('\u{1e79}', "u"), ('\u{1e7a}', "u"), ('\u{1e7b}', "u"), ('\u{1e7c}', "v"), ('\u{1e7d}', "v"),
    ('\u{1e7e}', "v"), ('\u{1e7f}', "v"), ('\u{1e80}', "w"), ('\u{1e81}', "w"), ('\u{1e82}', "w"), ('\u{1e83}', "w"),
    ('\u{1e84}', "w"), ('\u{1e85}', "w"), ('\u{1e86}', "w"), ('\u{1e87}', "w"), ('\u{1e88}', "w"), ('\u{1e89}', "w"),
    ('\u{1e8a}', "x"), ('\u{1e8b}', "x"), ('\u{1e8c}', "x"), ('\u{1e8d}', "x"), ('\u{1e8e}', "y"), ('\u{1e8f}', "y"),
    ('\u{1e90}', "z"), ('\u{1e91}', "z"), ('\u{1e92}', "z"), ('\u{1e93}', "z"), ('\u{1e94}', "z"), ('\u{1e95}', "z"),
    ('\u{1e96}', "h"), ('\u{1e97}', "t"), ('\u{1e98}', "w"), ('\u{1e99}', "y"), ('\u{1e9b}', "ſ"), ('\u{1e9e}', "ss"),
    ('\u{1ea0}', "a"), ('\u{1ea1}', "a"), ('\u{1ea2}', "a"), ('\u{1ea3}', "a"), ('\u{1ea4}', "a"), ('\u{1ea5}', "a"),
    ('\u{1ea6}', "a"), ('\u{1ea7}', "a"), ('\u{1ea8}', "a"), ('\u{1ea9}', "a"), ('\u{1eaa}', "a"), ('\u{1eab}', "a"),
    ('\u{1eac}', "a"), ('\u{1ead}', "a"), ('\u{1eae}', "a"), ('\u{1eaf}', "a"), ('\u{1eb0}', "a"), ('\u{1eb1}', "a"),
    ('\u{1eb2}', "a"), ('\u{1eb3}', "a"), ('\u{1eb4}', "a"), ('\u{1eb5}', "a"), ('\u{1eb6}', "a"), ('\u{1eb7}', "a"),
    ('\u{1eb8}', "e"), ('\u{1eb9}', "e"), ('\u{1eba}', "e"), ('\u{1ebb}', "e"), ('\u{1ebc}', "e"), ('\u{1ebd}', "e"),
    ('\u{1ebe}', "e"), ('\u{1ebf}', "e"), ('\u{1ec0}', "e"), ('\u{1ec1}', "e"), ('\u{1ec2}', "e"), ('\u{1ec3}', "e"),
    ('\u{1ec4}', "e"), ('\u{1ec5}', "e"), ('\u{1ec6}', "e"), ('\u{1ec7}', "e"), ('\u{1ec8}', "i"), ('\u{1ec9}', "i"),
    ('\u{1eca}', "i"), ('\u{1ecb}', "i"), ('\u{1ecc}', "o"), ('\u{1ecd}', "o"), ('\u{1ece}', "o"), ('\u{1ecf}', "o"),
    ('\u{1ed0}', "o"), ('\u{1ed1}', "o"), ('\u{1ed2}', "o"), ('\u{1ed3}', "o"), ('\u{1ed4}', "o"), ('\u{1ed5}', "o"),
    ('\u{1ed6}', "o"), ('\u{1ed7}', "o"), ('\u{1ed8}', "o"), ('\u{1ed9}', "o"), ('\u{1eda}', "o"), ('\u{1edb}', "o"),
    ('\u{1edc}', "o"), ('\u{1edd}', "o"), ('\u{1ede}', "o"), ('\u{1edf}', "o"), ('\u{1ee0}', "o"), ('\u{1ee1}', "o"),
    ('\u{1ee2}', "o"), ('\u{1ee3}', "o"), ('\u{1ee4}', "u"), ('\u{1ee5}', "u"), ('\u{1ee6}', "u"), ('\u{1ee7}', "u"),
    ('\u{1ee8}', "u"), ('\u{1ee9}', "u"), ('\u{1eea}', "u"), ('\u{1eeb}', "u"), ('\u{1eec}', "u"), ('\u{1eed}', "u"),
    ('\u{1eee}', "u"), ('\u{1eef}', "u"), ('\u{1ef0}', "u"), ('\u{1ef1}', "u"), ('\u{1ef2}', "y"), ('\u{1ef3}', "y"),
    ('\u{1ef4}', "y"), ('\u{1ef5}', "y"), ('\u{1ef6}', "y"), ('\u{1ef7}', "y"), ('\u{1ef8}', "y"), ('\u{1ef9}', "y"),
    ('\u{1efa}', "ỻ"), ('\u{1efc}', "ỽ"), ('\u{1efe}', "ỿ"), ('\u{20d0}', ""), ('\u{20d1}', ""), ('\u{20d2}', ""),
    ('\u{20d3}', ""), ('\u{20d4}', ""), ('\u{20d5}', ""), ('\u{20d6}', ""), ('\u{20d7}', ""), ('\u{20d8}', ""),
    ('\u{20d9}', ""), ('\u{20da}', ""), ('\u{20db}', ""), ('\u{20dc}', ""), ('\u{20e1}', ""), ('\u{20e5}', ""),
    ('\u{20e6}', ""), ('\u{20e7}', ""), ('\u{20e8}', ""), ('\u{20e9}', ""), ('\u{20ea}', ""), ('\u{20eb}', ""),
    ('\u{20ec}', ""), ('\u{20ed}', ""), ('\u{20ee}', ""), ('\u{20ef}', ""), ('\u{20f0}', ""), ('\u{2c60}', "ⱡ"),
    ('\u{2c62}', "ɫ"), ('\u{2c63}', "ᵽ"), ('\u{2c64}', "ɽ"), ('\u{2c67}', "ⱨ"), ('\u{2c69}', "ⱪ"), ('\u{2c6b}', "ⱬ"),
    ('\u{2c6d}', "ɑ"), ('\u{2c6e}', "ɱ"), ('\u{2c6f}', "ɐ"), ('\u{2c70}', "ɒ"), ('\u{2c72}', "ⱳ"), ('\u{2c75}', "ⱶ"),
    ('\u{2c7e}', "ȿ"), ('\u{2c7f}', "ɀ"), ('\u{2de0}', ""), ('\u{2de1}', ""), ('\u{2de2}', ""), ('\u{2de3}', ""),
    ('\u{2de4}', ""), ('\u{2de5}', ""), ('\u{2de6}', ""), ('\u{2de7}', ""), ('\u{2de8}', ""), ('\u{2de9}', ""),
    ('\u{2dea}', ""), ('\u{2deb}', ""), ('\u{2dec}', ""), ('\u{2ded}', ""), ('\u{2dee}', ""), ('\u{2def}', ""),
    ('\u{2df0}', ""), ('\u{2df1}', ""), ('\u{2df2}', ""), ('\u{2df3}', ""), ('\u{2df4}', ""), ('\u{2df5}', ""),
    ('\u{2df6}', ""), ('\u{2df7}', ""), ('\u{2df8}', ""), ('\u{2df9}', ""), ('\u{2dfa}', ""), ('\u{2dfb}', ""),
    ('\u{2dfc}', ""), ('\u{2dfd}', ""), ('\u{2dfe}', ""), ('\u{2dff}', ""), ('\u{a640}', "ꙁ"), ('\u{a642}', "ꙃ"),
    ('\u{a644}', "ꙅ"), ('\u{a646}', "ꙇ"), ('\u{a648}', "ꙉ"), ('\u{a64a}', "ꙋ"), ('\u{a64c}', "ꙍ"), ('\u{a64e}', "ꙏ"),
    ('\u{a650}', "ꙑ"), ('\u{a652}', "ꙓ"), ('\u{a654}', "ꙕ"), ('\u{a656}', "ꙗ"), ('\u{a658}', "ꙙ"), ('\u{a65a}', "ꙛ"),
    ('\u{a65c}', "ꙝ"), ('\u{a65e}', "ꙟ"), ('\u{a660}', "ꙡ"), ('\u{a662}', "ꙣ"), ('\u{a664}', "ꙥ"), ('\u{a666}', "ꙧ"),
    ('\u{a668}', "ꙩ"), ('\u{a66a}', "ꙫ"), ('\u{a66c}', "ꙭ"), ('\u{a66f}', ""), ('\u{a674}', ""), ('\u{a675}', ""),
    ('\u{a676}', ""), ('\u{a677}', ""), ('\u{a678}', ""), ('\u{a679}', ""), ('\u{a67a}', ""), ('\u{a67b}', ""),
    ('\u{a67c}', ""), ('\u{a67d}', ""), ('\u{a680}', "ꚁ"), ('\u{a682}', "ꚃ"), ('\u{a684}', "ꚅ"), ('\u{a686}', "ꚇ"),
    ('\u{a688}', "ꚉ"), ('\u{a68a}', "ꚋ"), ('\u{a68c}', "ꚍ"), ('\u{a68e}', "ꚏ"), ('\u{a690}', "ꚑ"), ('\u{a692}', "ꚓ"),
    ('\u{a694}', "ꚕ"), ('\u{a696}', "ꚗ"), ('\u{a698}', "ꚙ"), ('\u{a69a}', "ꚛ"), ('\u{a69e}', ""), ('\u{a69f}', ""),
    ('\u{a722}', "ꜣ"), ('\u{a724}', "ꜥ"), ('\u{a726}', "ꜧ"), ('\u{a728}', "ꜩ"), ('\u{a72a}', "ꜫ"), ('\u{a72c}', "ꜭ"),
    ('\u{a72e}', "ꜯ"), ('\u{a732}', "ꜳ"), ('\u{a734}', "ꜵ"), ('\u{a736}', "ꜷ"), ('\u{a738}', "ꜹ"), ('\u{a73a}', "ꜻ"),
    ('\u{a73c}', "ꜽ"), ('\u{a73e}', "ꜿ"), ('\u{a740}', "ꝁ"), ('\u{a742}', "ꝃ"), ('\u{a744}', "ꝅ"), ('\u{a746}', "ꝇ"),
    ('\u{a748}', "ꝉ"), ('\u{a74a}', "ꝋ"), ('\u{a74c}', "ꝍ"), ('\u{a74e}', "ꝏ"), ('\u{a750}', "ꝑ"), ('\u{a752}', "ꝓ"),
    ('\u{a754}', "ꝕ"), ('\u{a756}', "ꝗ"), ('\u{a758}', "ꝙ"), ('\u{a75a}', "ꝛ"), ('\u{a75c}', "ꝝ"), ('\u{a75e}', "ꝟ"),
    ('\u{a760}', "ꝡ"), ('\u{a762}', "ꝣ"), ('\u{a764}', "ꝥ"), ('\u{a766}', "ꝧ"), ('\u{a768}', "ꝩ"), ('\u{a76a}', "ꝫ"),
    ('\u{a76c}', "ꝭ"), ('\u{a76e}', "ꝯ"), ('\u{a779}', "ꝺ"), ('\u{a77b}', "ꝼ"), ('\u{a77d}', "ᵹ"), ('\u{a77e}', "ꝿ"),
    ('\u{a780}', "ꞁ"), ('\u{a782}', "ꞃ"), ('\u{a784}', "ꞅ"), ('\u{a786}', "ꞇ"), ('\u{a78b}', "ꞌ"), ('\u{a78d}', "ɥ"),
    ('\u{a790}', "ꞑ"), ('\u{a792}', "ꞓ"), ('\u{a796}', "ꞗ"), ('\u{a798}', "ꞙ"), ('\u{a79a}', "ꞛ"), ('\u{a79c}', "ꞝ"),
    ('\u{a79e}', "ꞟ"), ('\u{a7a0}', "ꞡ"), ('\u{a7a2}', "ꞣ"), ('\u{a7a4}', "ꞥ"), ('\u{a7a6}', "ꞧ"), ('\u{a7a8}', "ꞩ"),
    ('\u{a7aa}', "ɦ"), ('\u{a7ab}', "ɜ"), ('\u{a7ac}', "ɡ"), ('\u{a7ad}', "ɬ"), ('\u{a7ae}', "ɪ"), ('\u{a7b0}', "ʞ"),
    ('\u{a7b1}', "ʇ"), ('\u{a7b2}', "ʝ"), ('\u{a7b3}', "ꭓ"), ('\u{a7b4}', "ꞵ"), ('\u{a7b6}', "ꞷ"), ('\u{a7b8}', "ꞹ"),
    ('\u{a7ba}', "ꞻ"), ('\u{a7bc}', "ꞽ"), ('\u{a7be}', "ꞿ"), ('\u{a7c0}', "ꟁ"), ('\u{a7c2}', "ꟃ"), ('\u{a7c4}', "ꞔ"),
    ('\u{a7c5}', "ʂ"), ('\u{a7c6}', "ᶎ"), ('\u{a7c7}', "ꟈ"), ('\u{a7c9}', "ꟊ"), ('\u{a7d0}', "ꟑ"), ('\u{a7d6}', "ꟗ"),
    ('\u{a7d8}', "ꟙ"), ('\u{a7f5}', "ꟶ"), ('\u{fe20}', ""), ('\u{fe21}', ""), ('\u{fe22}', ""), ('\u{fe23}', ""),
    ('\u{fe24}', ""), ('\u{fe25}', ""), ('\u{fe26}', ""), ('\u{fe27}', ""), ('\u{fe28}', ""), ('\u{fe29}', ""),
    ('\u{fe2a}', ""), ('\u{fe2b}', ""), ('\u{fe2c}', ""), ('\u{fe2d}', ""), ('\u{fe2e}', ""), ('\u{fe2f}', ""),
];

// ---------- getting the speech model the first time ----------

fn ensure_prepare() {
    if PREPARING.swap(true, Ordering::SeqCst) {
        return;
    }
    let ok = std::thread::Builder::new().name("echo-voice-prepare".into()).spawn(|| {
        prepare_loop();
        PREPARING.store(false, Ordering::SeqCst);
        // switched on again while the last attempt was ending, or another language picked meanwhile: keep trying
        if ON.load(Ordering::Relaxed) && !crate::recorder::voice_ready(&lang_now()) {
            ensure_prepare();
        }
    });
    if ok.is_err() {
        PREPARING.store(false, Ordering::SeqCst);
        crate::recorder::log_line("voice: couldn't start the model download thread");
    }
}

/// fetches the model for the current UI language (tiny.en-q8_0 for English, base-q8_0 for the other 20: ~45 or
/// ~82 MB); when the language changes while one downloads, goes on to the new one's model before logging it ready
fn prepare_loop() {
    while ON.load(Ordering::Relaxed) {
        let lang = lang_now();
        if crate::recorder::voice_ready(&lang) {
            crate::recorder::log_line(&format!("voice: speech model ready ({lang}) - Echo Clip It listens"));
            return;
        }
        match crate::recorder::voice_prepare(&lang) {
            Ok(()) => {
                let now = lang_now();
                if now == lang && crate::recorder::voice_ready(&now) {
                    crate::recorder::log_line(&format!("voice: speech model ready ({now}) - Echo Clip It listens"));
                    return;
                }
                if now == lang {
                    crate::recorder::log_line("voice: speech model download ended but the model isn't here");
                }
                // now != lang: another language was picked while it downloaded; the wait below breaks at once
            }
            Err(e) => {
                if lang_now() == lang {
                    crate::recorder::log_line(&format!("voice: speech model not here yet - {e}"));
                }
            }
        }
        for _ in 0..600 {
            if !ON.load(Ordering::Relaxed) {
                return;
            }
            if lang_now() != lang {
                break; // another language picked meanwhile: try its model right away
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
            assert!(is_clip_command(s, "en"), "should match: {s}");
        }
        for s in [
            "", "echo", "echo clip", "clip it", "echo clip them", "echo one two three clip it",
            "echo clicked it", "echo clipped it", "please clip that", "the echo clipped it",
        ] {
            assert!(!is_clip_command(s, "en"), "should not match: {s}");
        }
        assert_eq!(clip_command("Okay, Echo, go clip that now!", "en").as_deref(), Some("echo go clip that"));
        assert_eq!(clip_command("EchoClipIt", "en").as_deref(), Some("echoclipit"));
        // a language with no rule yet only takes the English command
        assert!(is_clip_command("Echo clip it", "xx"));
        assert!(!is_clip_command("hola", "xx"));
    }

    /// Every phrase whisper heard in the 19 Dec 2026 probes fires in its own language; the English phrase
    /// (and what whisper makes of it in each language) fires in all 21 languages.
    #[test]
    fn hears_localized_commands_in_their_language() {
        let pos: &[(&str, &[&str])] = &[
            ("es", &["hecho, clipe a eso.", "He hecho, clipé a esto.", "Eco, clip that.", "ecoclipit",
                 "¡Eco! ¡Clipea eso!", "Eco, clipé eso.", "Eco clipeso.", "Eco, clipé a eso.", "Echo, blipé a eso.",
                 "ecó clipa eso.", "eclo clipe eso.", "eclo cliper eso.", "Eco, glipera eso.", "¡Eco! ¡Clipa eso!",
                 "¡Eco, clave a eso!", "¡Eco! ¡Glepea eso!"]),
            ("pt", &["É aku, clipei aí isso!", "É acuo, salvo o clipe!", "Éco, salve esse clipe!", "Echo Clip It.",
                 "Echo. Clip that."]),
            ("fr", &["Eco Clipsa.", "Eco, enregistre le clip.", "Écho, sauvegarde le clip.", "Echo Clippet.",
                 "Echo, clip that."]),
            ("de", &["ECHO klippt das!", "Echo, mach einen Clip!", "Echo Clipit", "Echo, Clip that.",
                 "Echo, clipp das.", "Echo, clipp das"]),
            ("it", &["Ecco, clippa questo!", "Ecco, salva il clip.", "ecco, registra questo", "Ecco, fai un clip",
                 "ecco clip it", "ecco, clip that"]),
            ("nl", &["Ego, klip dit!", "Ego, sla de clip op.", "Ego bewaard dit!", "Echo Clip It.", "Echo, klip dat!"]),
            ("pl", &["Echo zapisz klip.", "Echo, nagraj to!", "Eho, nagraj klipp.", "Ekoklipit", "Eko, klip to."]),
            ("cs", &["Echo, ulošto.", "Jeho ulošklipp.", "Echo, uloš klip.", "Jeho uloštou.", "Echou, uloš tohle.",
                 "Jeho uloštentoklip.", "Hej, hecho, ulošto.", "Jeho uloš tohne.", "Echo Clipit.", "Eko, klip dát."]),
            ("da", &["Ego, klip det her.", "Ego, klip dig her.", "Ego, optage i klipp.", "Ego, op til et klipp.",
                 "Ego, op til det her klipp.", "Ego, klip det her.", "Ego, klip dig her.", "Ego, optage i klipp.",
                 "Ego, op til et klipp.", "Ego, op til det her klipp.", "Echo Clippet.", "Ego, klip dat!",
                 "Echo cliptis."]),
            ("no", &["Eko, lagre klippet.", "Ekko, ta opp dette.", "Akku lag reklippet.", "Akkurat ta opp dette.",
                 "Akkurat ta op datte.", "Eko, lagre klippet.", "Ekko, ta opp dette.", "Akku lag reklippet.",
                 "Akkurat ta opp dette.", "Akkurat ta op datte.", "Echo Clipit.", "Eko, klip det!",
                 "Echo clip this."]),
            ("sv", &["Echo. Spara klippet.", "Eko gör ett klipp.", "Echo. Spela in klippet.", "Echo Clippet.",
                 "Eko, klipp det."]),
            ("tr", &["Eko clip kaydet.", "Ekko kaydet şunu.", "Ekork kilibi kaydet.", "Ekko, bunu kaydet.",
                 "Eko, klip that.", "Eko Clipit."]),
            ("ru", &["Эхо, сохраняй клип!", "Эха, запиши это.", "Эхо, запиши клип.", "Эха, сделай клип!",
                 "Эко клипет.", "Эко, клип that!"]),
            ("uk", &["Ехо, запиши це.", "Ехо, збережи це.", "ехо, зборожи кліп.", "Эхо, зроби кліп.", "EkoClipit.",
                 "Eko, clip that."]),
            ("lt", &["Eho, iš saugok klipa.", "Eho, iš saugok tai.", "Eko clipit.", "Eko, klip that.", "Eko klip įs."]),
            ("lv", &["Peko uzņem klipu?", "Ečo uzņem klipu.", "Ećo saglaba klipu.", "Eho izvedo klipu!",
                 "Ečo izveidoklipu.", "Eko Clipit.", "Eko, klip tād.", "Eko kliptis!", "Echo, izveido klipu.",
                 "Echo, izveido klipu"]),
            ("vi", &["Ekko, lưu clip này!", "Ego, quay clip này!", "Echo Clip It.", "Ecco, clip that."]),
            ("hu", &["Ekho, menzdel a klipet.", "Ekho, vágt ki ezt.", "Eko, vágt kieszt!", "Eko Clipit.",
                 "Eko, kliptát."]),
            ("fo", &["Echo, goym klippið.", "Echo, klipp tað.", "Eko Clipit.", "Echo, clip that.", "Echo clip this.",
                 "Echo, goym klippið.", "Echo, klipp tað."]),
            ("ja", &["エコー、クリップして", "エコー、保存して。", "えこう、今のをクリップして", "エコークリプト。", "エコ、clip that."]),
        ];
        for &(lang, items) in pos {
            for s in items {
                assert!(is_clip_command(s, lang), "should match in {lang}: {s}");
            }
        }
        let en_pos: &[&str] = &["Echo clip it", "echo clip that", "Echo, clip this!", "ECHO CLIP IT.", "Echo go clip it",
             "echo oh no clip that", "echoclipit", "EchoClip that", "echoclip this", "Echo clipthat", "echo clipit",
             "Okay Echo, clip it.", "echo clips that", "EchoClipIt", "Echo Clip It!", "Echo. Clip this.",
             "Echo, clip it.", "Echo, clip that."];
        let langs = ["en", "es", "pt", "fr", "de", "it", "nl", "pl", "cs", "da", "no", "sv", "tr", "ru", "uk", "lt", "lv", "vi", "hu", "fo", "ja"];
        for s in en_pos {
            for lang in langs {
                assert!(is_clip_command(s, lang), "English should match in {lang}: {s}");
            }
        }
        // the English phrase decoded with -l <lang> / tiny.en
        let decoded: &[(&str, &[&str])] = &[
            ("es", &["ecoclipit", "Eco, clip that.", "Echo Clip It."]),
            ("pt", &["Echo Clip It.", "Echo. Clip that."]),
            ("fr", &["Echo Clippet.", "Echo, clip that."]),
            ("de", &["Echo Clipit", "Echo, Clip that."]),
            ("it", &["ecco clip it", "ecco, clip that"]),
            ("nl", &["Echo Clip It.", "Echo, klip dat!"]),
            ("pl", &["Ekoklipit", "Eko, klip to."]),
            ("cs", &["Echo Clipit.", "Eko, klip dát."]),
            ("tr", &["Eko Clipit.", "Eko, klip that."]),
            ("sv", &["Echo Clippet.", "Eko, klipp det."]),
            ("uk", &["EkoClipit.", "Eko, clip that."]),
            ("vi", &["Echo Clip It.", "Ecco, clip that."]),
            ("hu", &["Eko Clipit.", "Eko, kliptát."]),
            ("ru", &["Эко клипет.", "Эко, клип that!"]),
            ("ja", &["エコークリプト。", "エコ、clip that."]),
        ];
        for &(lang, items) in decoded {
            for s in items {
                assert!(is_clip_command(s, lang), "English decoded should match in {lang}: {s}");
            }
        }
    }

    /// Talk that merely mentions Echo / the clip never fires, in any of the 21 languages (each negative is
    /// checked against its own language and every other one).
    #[test]
    fn ignores_other_talk_in_every_language() {
        let neg: &[(&str, &[&str])] = &[
            ("en", &["", "echo", "echo clip", "clip it", "echo clip them", "echo one two three clip it",
                 "echo clicked it", "echo clipped it", "please clip that", "the echo clipped it"]),
            ("es", &["El eco del clip está muy fuerte.", "He hecho mira ese clip.", "hecho a funclo.",
                 "He hecho guarda el clip.",
                 "de que saqué mi propio launch, que en ese momento no era público, todos empezaron a sacar",
                 "que vias como en la disco. Esto lo puedes instalar de las vigas, todo directo y adiós.",
                 "de esa mi contenido, pues la youtube donde su mi nuevo video dice mi...",
                 "No te creo. Inténtalo tu misma. Va a saber.", "Deviste usar tu poder alpha para echarlo.",
                 "Se te cayó el bastón. Aquí tienes.", "¡Vamos a hacer un poco de fuerza!"]),
            ("pt", &["O éco do clipe ficou estranho.", "Éco, olha esse clipe.", "E aí, Echo? Drava isso!"]),
            ("fr", &["l'écot du clip est bizarre.", "Ecoute, regarde ce clip.", "ECO Faire Clip."]),
            ("de", &["Das Echo im Klip ist komisch.", "Echo, show dir den Kripp an!", "Also, nimm das auf."]),
            ("it", &["L'ecco del clip estrano.", "ecco, guarda quel clip"]),
            ("nl", &["De ego in de clip is raar.", "Ego, kijk naar die klip.", "Ego, maak een klik."]),
            ("pl", &["Echo w klipie brzmi dziwnie.", "Echo, zobacz ten klipp.", "Eho, skli pójto!"]),
            ("cs", &["Eko v klipu zní děvně.", "Jeho ostříhýto.", "Chodělý klip.", "Chou podívej na ten klip.",
                 "Gloš ten klip."]),
            ("da", &["Ekoet i klippet lyder underligt.", "Ikke uglipte.", "Ikke ugen klippet.", "Ego, se de klippe.",
                 "Ikke, så i klip er det."]),
            ("no", &["Echo i klippet høres rett ut.", "Akkur, se på det clipet.", "Eko, klitte."]),
            ("sv", &["Ekot i klippet låter konstigt.", "Echo. Titta på det klippet.", "Eko klippteja."]),
            ("tr", &["Filip teki yankı garip.", "Eko, Şuki libe bak.", "Eko Kulipav.", "Ekor, kilibi kaydet."]),
            ("ru", &["Эхо в клипе звучит странно.", "Эхо. Посмотри этот клип."]),
            ("uk", &["Ехо в кліпі звучить дивно.", "Эхо, подивись цей кліп."]),
            ("lt", &["Eho klipsę skambakistai.", "Eho, po žurekii ta klipa.", "Acho padarik klippa.",
                 "Acho yra šik klipe."]),
            ("lv", &["Eho klipa izklausās dīvaini.", "Peihau paskati esu stoklipu.", "Peeko suglbak lipo."]),
            ("vi", &["Tiếng vang trong clip nghe lạ.", "Echo, xem clip đó đi."]),
            ("hu", &["A klipben az echó furán hangzik.", "Echo, nézd meg azt a klipet.", "Eköz, képpet menszsd el.",
                 "Érkó menj de lesz!"]),
            ("ja", &["クリップの中の笑顔が変だよ。", "エコ、あのクリップ見て。", "エコ、クリップ"]),
        ];
        let langs = ["en", "es", "pt", "fr", "de", "it", "nl", "pl", "cs", "da", "no", "sv", "tr", "ru", "uk", "lt", "lv", "vi", "hu", "fo", "ja"];
        for &(src, items) in neg {
            for s in items {
                for lang in langs {
                    assert!(!is_clip_command(s, lang), "should not match in {lang} (negative from {src}): {s}");
                }
            }
        }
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
        assert!(is_clip_command(&got, "en"));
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
