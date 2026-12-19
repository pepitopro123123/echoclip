//! Recording the replay buffer: starting and stopping the recorder (`start`, `spawn`), the video input - Windows' own
//! zero-copy GPU capture or ddagrab, gpu-screen-recorder on Linux with its lost-frame count - the encoder options,
//! the health check that restarts a stuck recorder or follows a changed sound device, and the self-test. The sound
//! side is audio.rs. A child module of recorder.rs: the same `impl Recorder`, and it sees the recorder's private helpers.

use super::*;

/// The window of the VR game running right now (0 = none), set by main's game loop. Recorded even in "whole
/// screen" mode, and never with the mouse pointer: the desktop pointer sits on the VR mirror window although
/// the player never sees it (Blade & Sorcery clip had a pointer in the middle)
#[allow(dead_code)]
/// The zero-copy mode once started and never gave a picture: later starts in this run skip it (each try costs 13 s).
static GPU_NO_PICTURE: AtomicBool = AtomicBool::new(false);
// gpu-screen-recorder isn't installed: the start's last error says so instead of "update your graphics drivers"
static GSR_MISSING: AtomicBool = AtomicBool::new(false);
pub static VR_WINDOW: std::sync::atomic::AtomicIsize = std::sync::atomic::AtomicIsize::new(0);

/// Starts the zero-copy capture thread; returns ffmpeg input args + pipe name.
/// What the Windows capture gets from the settings.
#[cfg(windows)]
fn gpu_opts(cfg: &Settings, window: isize) -> crate::gpucap::Opts {
    let vr = VR_WINDOW.load(Ordering::Relaxed);
    if window != 0 && window == vr {
        log_line("capture: VR game window, without the mouse pointer");
    }
    crate::gpucap::Opts {
        fps: cfg.fps,
        bitrate_mbps: cfg.bitrate_mbps,
        gop: cfg.fps * SEG,
        target_h: cfg.resolution.parse().unwrap_or(0),
        monitor: cfg.monitor.clone(),
        codec: cfg.codec.clone(),
        window: if cfg.capture == "game" || (window != 0 && window == vr) { window } else { 0 },
        smart_bitrate: cfg.smart_bitrate,
        smart_quality: cfg.smart_quality,
        rc: cfg.rc.clone(),
        cursor: cfg.capture_cursor && !(window != 0 && window == vr),
        timed: false,
    }
}

/// The backup's video input: Echo's own capture, shrunk and converted on the graphics card, as plain pictures for an
/// encoder in ffmpeg. None = the card can't hand pictures back (ffmpeg's own screen grab is used then).
/// The pictures carry the time they arrive: 1000 is only the clock's step, `-r` + cfr give the real frame rate.
#[cfg(windows)]
fn raw_input(i: usize, stop: &Arc<AtomicBool>, cfg: &Settings, window: isize) -> Option<(Vec<String>, String)> {
    let name = format!(r"\\.\pipe\clipper_r_{}_{}_{}", std::process::id(), i,
        SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0));
    let pipe = crate::gpucap::create_pipe(&name).map_err(|e| log_line(&format!("gpu: {e}"))).ok()?;
    let (opts, s) = (gpu_opts(cfg, window), stop.clone());
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let began = Instant::now();
        crate::gpucap::run_raw(pipe, s.clone(), opts, tx, log_line);
        if !s.load(Ordering::Relaxed) && began.elapsed() > Duration::from_secs(10) {
            ask_restart("gpu: capture ended unexpectedly");
        }
    });
    match rx.recv_timeout(Duration::from_secs(6)) {
        Ok(Ok((w, h))) => Some((raw_args(&name, w, h), name)),
        Ok(Err(_)) => None, // in the log already
        Err(_) => {
            log_line("gpu: read back didn't start in time");
            None
        }
    }
}

#[cfg(not(windows))]
fn raw_input(_: usize, _: &Arc<AtomicBool>, _: &Settings, _: isize) -> Option<(Vec<String>, String)> {
    None
}

#[cfg_attr(not(windows), allow(dead_code))]
fn raw_args(name: &str, w: u32, h: u32) -> Vec<String> {
    // a short queue: one 1080p picture is 3 MB
    let mut v: Vec<String> = ["-thread_queue_size", "8", "-use_wallclock_as_timestamps", "1", "-probesize", "32", "-analyzeduration", "0",
        "-f", "rawvideo", "-pix_fmt", "nv12"].map(String::from).to_vec();
    v.extend(["-video_size".into(), format!("{w}x{h}"), "-framerate".into(), "1000".into(), "-i".into(), name.into(), "-map".into(), "1:v".into()]);
    v
}


/// Timestamps for the Windows video pipe (see gpu_input): one step after the previous frame, never more than 1 s from
/// the arrival time; a frame with no arrival time is just one step later. The step is learnt as it goes (ffmpeg's
/// st/ld keep it between frames): each arrival that lands later or earlier than the step put it moves the step a
/// little (B) and the frame a little more (A). Short bunches (an encoder holding frames back for half a second) even
/// out, a pace that LASTS is followed within seconds.
/// 12 Dec 2026: the step used to be 1/fps or the average since the recorder started, with a fixed 0.5 % pull. A
/// graphics card kept full by the game (GTX 1660 Super in Rust) fed 28-50 frames a second for minutes; the picture's
/// times then ran the full 1 s ahead of its arrival, so the sound was up to 1 s late in clips (a player's report; it
/// had been right on 4 Dec, before even steps came in on 5 Dec). Simulated with real ffmpeg (tests below): a minute at
/// 35 a second 1.0 s -> 0.004 s off once caught up, catch-up bursts 0.51 -> 0.19 s on average, an encoder start-up
/// 0.18 -> 0.002 s, a steady 60 exact as before, the 0.6 s bunches still even (steps 10-21 ms).
#[cfg_attr(not(windows), allow(dead_code))]
fn steady_ts(fps: u32) -> String {
    if TS_LEARN_OFF.load(Ordering::Relaxed) {
        return steady_ts_fixed(fps);
    }
    const A: &str = "0.012";
    const B: &str = "0.00006";
    let d0 = format!("1/({}*TB)", fps.max(1));
    let s = format!("if(ld(0)\\,ld(0)\\,{d0})");
    let e = format!("(PTS-PREV_OUTPTS-{s})");
    // learnt after the frame's own time is worked out (ffmpeg works an expression out left to right)
    let learn = format!("st(0\\,clip({s}+{B}*{e}\\,{d0}/2\\,2*{d0}))");
    let x = format!("if(eq(PREV_OUTPTS\\,NOPTS)\\,PTS\\,if(eq(PTS\\,NOPTS)\\,PREV_OUTPTS+{s}\\,\
        max(PREV_OUTPTS+1\\,clip(PREV_OUTPTS+{s}+{A}*{e}+0*{learn}\\,PTS-1/TB\\,PTS+1/TB))))");
    format!("setts=pts={x}:dts={x}")
}

/// The server switch `off:ts_learn` (set by the app from its switches before the recorder starts): the rule from
/// before 12 Dec 2026 instead of the learnt step, in case the new one misbehaves on some card.
pub static TS_LEARN_OFF: AtomicBool = AtomicBool::new(false);

/// The server switch `off:capture_times`: the Windows video pipe goes back to the bare stream stamped on arrival and
/// evened out by steady_ts, instead of each frame's own time (framepipe.rs, 12 Dec 2026).
pub static CAPTURE_TIMES_OFF: AtomicBool = AtomicBool::new(false);

/// ffmpeg quit on the timed input once in this run of Echo: the bare stream until Echo restarts
static TIMED_FAILED: AtomicBool = AtomicBool::new(false);

/// Windows: does the gpu pipe carry each frame's own time (framepipe.rs)? Not with `off:capture_times`, not after ffmpeg
/// quit on it in this run, and not with an ffmpeg that can't read it (checked once, logged).
#[cfg_attr(not(windows), allow(dead_code))]
fn timed_pipe(codec: &str) -> bool {
    static LISTS: std::sync::OnceLock<(String, String)> = std::sync::OnceLock::new();
    if CAPTURE_TIMES_OFF.load(Ordering::Relaxed) || TIMED_FAILED.load(Ordering::Relaxed) {
        return false;
    }
    let (dem, dec) = LISTS.get_or_init(|| {
        let list = |what: &str| ffmpeg().args(["-hide_banner", what]).stdout(Stdio::piped()).stderr(Stdio::null()).output()
            .map(|o| String::from_utf8_lossy(&o.stdout).into_owned()).unwrap_or_default();
        (list("-demuxers"), list("-decoders"))
    });
    let ok = crate::framepipe::ffmpeg_reads(dem, dec, codec);
    if !ok {
        static SAID: AtomicBool = AtomicBool::new(false);
        if !SAID.swap(true, Ordering::Relaxed) {
            log_line(&format!("gpu: this ffmpeg can't read frames with their times ({codec}) - they go as a bare stream"));
        }
    }
    ok
}

/// The 5 Dec 2026 rule (the switch above): the step is 1/fps, or the average since the first frame when that is more
/// than 3 % off it (after 5 s), with a fixed 0.5 % pull towards the arrival time.
#[cfg_attr(not(windows), allow(dead_code))]
fn steady_ts_fixed(fps: u32) -> String {
    let d0 = format!("1/({}*TB)", fps.max(1));
    let step = |avg: &str| {
        let c = format!("clip({avg}\\,{d0}/2\\,2*{d0})");
        format!("if(lt(N\\,300)\\,{d0}\\,if(gt(abs({c}/({d0})-1)\\,0.03)\\,{c}\\,{d0}))")
    };
    let (d_in, d_out) = (step("(PTS-STARTPTS)/N"), step("(PREV_OUTPTS-STARTPTS)/(N-1)"));
    let x = format!("if(eq(PREV_OUTPTS\\,NOPTS)\\,PTS\\,if(eq(PTS\\,NOPTS)\\,PREV_OUTPTS+{d_out}\\,\
        max(PREV_OUTPTS+1\\,clip(PREV_OUTPTS+{d_in}+0.005*(PTS-PREV_OUTPTS-{d_in})\\,PTS-1/TB\\,PTS+1/TB))))");
    format!("setts=pts={x}:dts={x}")
}
#[cfg(windows)]
fn gpu_input(i: usize, stop: &Arc<AtomicBool>, cfg: &Settings, window: isize) -> Option<(Vec<String>, String)> {
    let name = format!(r"\\.\pipe\clipper_v_{}_{}_{}", std::process::id(), i,
        SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0));
    let pipe = match crate::gpucap::create_pipe(&name) {
        Ok(p) => p,
        Err(e) => {
            log_line(&format!("gpu: {e}"));
            return None;
        }
    };
    let s = stop.clone();
    // 12 Dec 2026: each frame with the time its picture was taken (framepipe.rs); else the bare stream (timed_pipe)
    let timed = timed_pipe(&cfg.codec);
    let opts = crate::gpucap::Opts { timed, ..gpu_opts(cfg, window) };
    let fps = cfg.fps;
    std::thread::spawn(move || {
        let began = Instant::now();
        crate::gpucap::run(pipe, s.clone(), opts, log_line);
        // ended without being stopped (encoder error, capture failed): ffmpeg would go on with audio only.
        // Only after it ran a while: a failure during start() is handled there (next mode / CPU fallback).
        if !s.load(Ordering::Relaxed) && began.elapsed() > Duration::from_secs(10) {
            ask_restart("gpu: capture ended unexpectedly");
        }
    });
    let args = vec![
        "-thread_queue_size".into(), "1024".into(),
        "-use_wallclock_as_timestamps".into(), "1".into(),
        "-probesize".into(), "1000000".into(), "-analyzeduration".into(), "0".into(),
        "-f".into(), match cfg.codec.as_str() { "hevc" => "hevc", "av1" => "obu", _ => "h264" }.into(), "-framerate".into(), fps.to_string(),
        "-i".into(), name.clone(),
        "-map".into(), "1:v".into(),
        "-c:v".into(), "copy".into(),
        // Arrival time alone isn't the frame's time: AMD encoders (an RX 580, Dec 2026) hand frames back in twos and
        // fours, so they got stamps a few ticks apart (or none: a frame read together with the one before has no
        // time) and the clip played in jerks. Each frame now comes one frame after the one before, pulled slowly towards
        // its arrival time - even steps, and on average the same A/V sync as the arrival times. Counting from the first
        // frame instead put the picture late by the encoder's start-up time, and a pull of 5 % a frame followed an
        // encoder that held frames back for up to half a second in a 1.4 s rhythm, so its clips (an RX 580 and an
        // RTX 4060) still had a gap or a doubled frame every few frames for half of the time. Since 12 Dec 2026 the
        // step itself is learnt too, so a card that feeds fewer frames for minutes keeps the sound in time (steady_ts).
        "-bsf:v".into(), steady_ts(fps),
    ];
    if timed {
        log_line("gpu: frames go to ffmpeg with their picture's time");
        return Some((crate::framepipe::input_args(&cfg.codec, &name), name));
    }
    Some((args, name))
}

/// gpu-screen-recorder runs constant bitrate: with smart bitrate on, cfg.bitrate_mbps is the Windows encoder's
/// MAXIMUM (average / 0.6 etc.), so Linux records at the average instead (before: 33 Mbps CBR for "20 avg")
#[cfg(target_os = "linux")]
fn linux_kbps(cfg: &Settings) -> u32 {
    // gpu-screen-recorder runs a CONSTANT bitrate: it can't go up in busy scenes like Windows' smart bitrate does,
    // so the old "60-90 % of the maximum" (12 Mbps for 20) starved fast motion / foliage = blocky clips.
    // Linux records at the full bitrate you picked.
    let _ = (cfg.smart_bitrate, cfg.smart_quality);
    (cfg.bitrate_mbps * 1000).max(1000)
}

/// gpu-screen-recorder's quality steps for VBR / QP; anything else = very_high (its default)
#[cfg(target_os = "linux")]
fn gsr_preset(p: &str) -> &'static str {
    match p {
        "medium" => "medium",
        "high" => "high",
        "ultra" => "ultra",
        _ => "very_high",
    }
}

/// Frames gpu-screen-recorder lost, from its own fps report (one line a second).
#[cfg(target_os = "linux")]
pub(super) static GSR_LOST: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// "gsr info: update fps: 61, damage fps: 61" -> 61
#[cfg(target_os = "linux")]
fn gsr_frames(line: &str) -> Option<u64> {
    line.split_once("update fps: ")?.1.split(',').next()?.trim().parse().ok()
}

/// Frames missing from a report that covers `secs`. One frame short is only timing.
#[cfg(target_os = "linux")]
fn gsr_lost(frames: u64, secs: f64, fps: u64) -> u64 {
    let n = ((secs * fps as f64).round() as u64).saturating_sub(frames);
    // the report's second is measured here, when its line arrives: up to 2 frames off
    if n > 2 { n } else { 0 }
}

#[cfg(all(test, target_os = "linux"))]
#[test]
fn gsr_report_counts_lost_frames() {
    assert_eq!(gsr_frames("gsr info: update fps: 61, damage fps: 60"), Some(61));
    assert_eq!(gsr_frames("kms server info: connected"), None);
    assert_eq!(gsr_lost(61, 1.02, 60), 0);
    assert_eq!(gsr_lost(60, 1.02, 60), 0);
    assert_eq!(gsr_lost(59, 2.97, 60), 119);
}

/// Linux: gpu-screen-recorder captures the screen and encodes on the GPU (VAAPI),
/// writes MPEG-TS (AV1: Matroska, `gsr_container`) into a FIFO, ffmpeg copies it into the same segment buffer as on Windows.
#[cfg(target_os = "linux")]
fn gpu_input(i: usize, stop: &Arc<AtomicBool>, cfg: &Settings, _window: isize) -> Option<(Vec<String>, String)> {
    let soft = i > 0; // SOFTWARE_MODE: the second mode on Linux (`start`)
    let _ = sys_cmd("pkill").args(["-f", "gpu-screen-recorder.*clipper_v_"]).status();
    // a new name every start: the previous run's clean-up (below) deleted the pipe of the NEXT start when both had
    // the same name ("Error opening input … No such file" right after a restart)
    static RUN: AtomicU32 = AtomicU32::new(0);
    let name = std::env::temp_dir().join(format!("clipper_v_{}_{}_{}.ts", std::process::id(), i, RUN.fetch_add(1, Ordering::Relaxed)));
    let _ = fs::remove_file(&name);
    let ok = sys_cmd("mkfifo").arg(&name).status().map(|s| s.success()).unwrap_or(false);
    if !ok {
        log_line("gsr: could not create the video pipe (mkfifo)");
        return None;
    }
    let codec = match cfg.codec.as_str() { "hevc" => "hevc", "av1" => "av1", _ => "h264" };
    let container = gsr_container(codec);
    // Flatpak on Wayland: no KMS capture (needs root rights the sandbox can't have) - the desktop's screen-share portal
    // instead (KDE/GNOME ask once which screen; "-restore-portal-session" remembers the answer). On X11 the portal
    // isn't offered by gpu-screen-recorder: the monitor straight from X11, like outside the Flatpak (linuxutil.rs)
    let mut mon: Option<crate::linuxmon::Mon> = None;
    let target: Vec<String> = if crate::linuxutil::portal_capture() {
        vec!["-w".into(), "portal".into(), "-restore-portal-session".into(), "yes".into()]
    } else {
        // 12 Dec 2026: always a named monitor (linuxmon.rs) - "screen" recorded the second monitor on some PCs
        let mons = crate::linuxmon::list();
        let w = crate::linuxmon::target(&cfg.monitor, &mons).unwrap_or_else(|| "screen".into());
        log_line(&format!("gsr: recording monitor {w} (of {})", mons.iter().map(|m| m.name.as_str()).collect::<Vec<_>>().join(", ")));
        mon = mons.into_iter().find(|m| m.name == w);
        vec!["-w".into(), w]
    };
    let mut a: Vec<String> = target;
    a.extend::<Vec<String>>(vec![
        "-f".into(), cfg.fps.to_string(), "-k".into(), codec.into(),
        "-c".into(), container.into(),
        "-keyint".into(), SEG.to_string(), "-cursor".into(), if cfg.capture_cursor { "yes" } else { "no" }.into(), "-fm".into(), "cfr".into(),
        // its "update fps" line every second is read below for the lost frames and kept out of the log
        "-v".into(), "yes".into(),
    ]);
    // rate control: CBR at the chosen bitrate; a recording's own VBR / QP (Settings > Quality > Recording) - this
    // gpu-screen-recorder takes only steps for those (medium / high / very_high / ultra), no numbers (29 Nov 2026)
    let (bm, q) = match cfg.rc.mode.as_str() {
        "cbr" => ("cbr", cfg.rc.kbps.max(1000).to_string()),
        "vbr" | "cqp" | "cq" => (if cfg.rc.mode == "vbr" { "vbr" } else { "qp" }, gsr_preset(&cfg.rc.preset).to_string()),
        _ => ("cbr", linux_kbps(cfg).to_string()),
    };
    log_line(&format!("gsr: rate control {bm} {q}"));
    let height = cfg.resolution.parse::<u32>().ok();
    let limit = match q.parse::<u32>() {
        Ok(kbps) if bm == "cbr" && !soft => crate::gsrqp::args(codec, kbps, mon.as_ref().map(|m| (m.name.as_str(), m.w, m.h)), height, cfg.fps),
        _ => vec![],
    };
    let limited = !limit.is_empty();
    a.extend(["-bm".into(), bm.into(), "-q".into(), q]);
    a.extend(limit);
    if soft {
        a.extend(["-encoder".into(), "cpu".into()]);
    }
    if let Some(h) = height {
        a.extend(["-s".into(), gsr_size_limit(h)]);
    }
    a.extend(["-o".into(), name.to_string_lossy().into_owned()]);
    log_line(&format!("gsr: gpu-screen-recorder {}", a.join(" ")));
    let mut cmd = sys_cmd("gpu-screen-recorder");
    cmd.args(&a).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::piped());
    let run = crate::gsrwatch::begin();
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            log_line(&format!("gsr: could not start gpu-screen-recorder: {e}"));
            GSR_MISSING.store(e.kind() == std::io::ErrorKind::NotFound, Ordering::Relaxed);
            let _ = fs::remove_file(&name);
            return None;
        }
    };
    PERF_PIDS[1].store(child.id(), Ordering::Relaxed);
    if let Some(e) = child.stderr.take() {
        let fps = cfg.fps as u64;
        std::thread::spawn(move || {
            use std::io::BufRead;
            let mut last: Option<Instant> = None;
            let mut r = std::io::BufReader::new(e);
            let mut raw = vec![];
            while r.read_until(b'\n', &mut raw).is_ok_and(|n| n > 0) {
                let line = String::from_utf8_lossy(&raw).trim().to_string();
                raw.clear();
                match gsr_frames(&line) {
                    Some(frames) => {
                        let now = Instant::now();
                        crate::gsrwatch::pictures(run);
                        if let Some(t) = last {
                            GSR_LOST.fetch_add(gsr_lost(frames, (now - t).as_secs_f64(), fps), Ordering::Relaxed);
                        }
                        last = Some(now);
                    }
                    None if !line.is_empty() => {
                        crate::gsrwatch::line(run, &line);
                        log_line(&line);
                    }
                    None => {}
                }
            }
        });
    }
    let (s, n2) = (stop.clone(), name.clone());
    std::thread::spawn(move || {
        loop {
            if s.load(Ordering::Relaxed) { break; }
            if let Ok(Some(st)) = child.try_wait() {
                log_line(&format!("gsr: exited ({st})"));
                let _ = fs::remove_file(&n2);
                // by itself: the start, or the watch loop, makes a new one (gsrwatch.rs)
                if !s.load(Ordering::Relaxed) {
                    let pictures = crate::gsrwatch::had_pictures(run);
                    // blamed before the end is told: the start waits for the end and then asks whether to try again
                    if crate::gsrqp::blame(limited, pictures, crate::gsrwatch::would_end(run, &st.to_string()).as_ref()) {
                        crate::gsrqp::failed();
                        log_line("gsr: stopped before its first picture - once more without the QP limit");
                    }
                    crate::gsrwatch::ended(run, st.to_string());
                }
                return;
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        let _ = sys_cmd("kill").args(["-INT", &child.id().to_string()]).status();
        for _ in 0..25 {
            if matches!(child.try_wait(), Ok(Some(_))) { break; }
            std::thread::sleep(Duration::from_millis(100));
        }
        let _ = child.kill();
        let _ = child.wait();
        let _ = fs::remove_file(&n2);
    });
    let args = vec![
        "-thread_queue_size".into(), "1024".into(),
        "-use_wallclock_as_timestamps".into(), "1".into(),
        "-probesize".into(), "2000000".into(), "-analyzeduration".into(), "1000000".into(),
        "-f".into(), container.into(),
        "-i".into(), name.to_string_lossy().into_owned(),
        "-map".into(), "1:v".into(),
        "-c:v".into(), "copy".into(),
        // Wall-clock stamps (arrival time from the pipe) jitter - big keyframes arrive late, which left a one-frame
        // hole after some keyframes = a hitch every 2 s. gpu-screen-recorder runs at a constant frame
        // rate (-fm cfr), so keep the wall-clock time of the FIRST frame (A/V sync) and number the rest evenly.
        "-bsf:v".into(), format!("setts=ts=STARTPTS+N/({}*TB)", cfg.fps.max(1)),
    ];
    Some((args, name.to_string_lossy().into_owned()))
}

#[cfg(not(any(windows, target_os = "linux")))]
fn gpu_input(_: usize, _: &Arc<AtomicBool>, _: &Settings, _: isize) -> Option<(Vec<String>, String)> {
    None
}

/// Can this ffmpeg take the sound on the time-of-day clock (-itsoffset)? Only 8+: it starts the encoded sound at 0
/// again, next to the video. ffmpeg 7 and older (Ubuntu 24.04 = 6.1, the AppImage uses the system's) keep the sound
/// ~1.8 billion seconds after the video, so the muxer waits for ever: no sound in any piece, ffmpeg stops reading the
/// sound after a few seconds and every save failed with "Cannot determine format of input stream 0:1" (6 Dec 2026,
/// reproduced with 7.1). Without the offset both start at 0 - what 8+ ends up writing anyway.
/// The sound rate Echo records at: the speakers' rate, at most 48 kHz (logged when it's lowered)
pub(super) fn audio_rate(device: u32) -> u32 {
    if device > 48000 {
        log_line(&format!("audio: speakers run at {device} Hz - recording at 48000 Hz"));
    }
    device.clamp(8000, 48000)
}

pub(super) fn wall_clock_audio_ok(ffmpeg_major: u32) -> bool {
    ffmpeg_major >= 8
}

impl Recorder {
    pub fn start(&self) -> Result<(), String> {
        // Flatpak first start: the screen-share dialog waits for the Welcome screen + shortcut dialog
        // (main.rs starts recording once they're done)
        #[cfg(target_os = "linux")]
        if !crate::linuxutil::flatpak_may_record() { return Ok(()); }
        #[cfg(target_os = "linux")]
        if crate::linuxutil::portal_capture() && crate::screenshare::offered() == Some(false) {
            return Err(crate::screenshare::NO_FLATPAK.into());
        }
        let _life = self.life.lock().unwrap_or_else(|e| e.into_inner());
        // a running save reads the buffer this start wipes: wait for it (a save never takes `life`, so no deadlock).
        // A restart in the seconds of a save (headset off, settings saved, a health check) lost that clip or joined
        // seconds recorded after the key press (15 Dec 2026)
        let _no_save = self.save_lock.lock().unwrap_or_else(|e| e.into_inner());
        self.stop_inner();
        let rec_mode = REC_MODE.load(Ordering::Relaxed);
        let cfg = if rec_mode { self.settings().for_recording() } else { self.settings() };
        // 16 Dec 2026: the buffer doesn't need the clips folder - a USB / network drive not there yet at login stopped the
        // first start, and nothing tried again all session. A save makes the folder (and says so when it can't)
        if let Err(e) = fs::create_dir_all(&cfg.clips_dir) {
            log_line(&format!("start: the clips folder isn't there yet ({e}) - recording anyway, saves make it"));
        }
        // keep the previous session's log for troubleshooting - only on the first start of this Echo run:
        // recorder restarts (device changed, unhealthy, settings) keep writing to the same log, so the reason
        // for a restart isn't pushed out of it
        AUDIO_WROTE_AT.store(0, Ordering::Relaxed);
        #[cfg(windows)]
        crate::gpucap::VIDEO_WROTE_AT.store(0, Ordering::Relaxed);
        let _ = super::sounddrop::take_sound_dropped(); // the old writer's last drop is no reason to restart the new one
        static ROTATED: AtomicBool = AtomicBool::new(false);
        // (or when it grew past 5 MB, Echo running for weeks)
        if !ROTATED.swap(true, Ordering::Relaxed) || fs::metadata(log_path()).is_ok_and(|m| m.len() > 5_000_000) {
            let _ = fs::rename(log_path(), log_path().with_extension("prev.log"));
            REC_LOG_POS.store(0, Ordering::Relaxed);
        }
        log_line(&format!("start: {}", chrono::Local::now().format("%Y-%m-%d %H:%M:%S")));
        ensure_ffmpeg();
        kill_leftovers();
        let (rate, ch) = loopback_format().unwrap_or((48000, 2));
        // Echo's tracks are mono or stereo. Surround speakers (virtual 7.1 headsets like the Logitech G733
        // report 8 channels) used to build "pan=stereo|c0=c0|…|c7=c7" -> ffmpeg refused, the recorder
        // couldn't start at all (seen on a GTX 1660 Super PC). Record stereo; the capture mixes surround down.
        if ch > 2 {
            log_line(&format!("audio: speakers have {ch} channels (surround) - recording stereo"));
        }
        let ch = ch.min(2);
        // 8 Dec 2026: at most 48 kHz. Echo recorded at the speakers' own rate: SteelSeries Sonar at 96 kHz x 7 tracks + the
        // mic filter made ffmpeg too slow to take 4K60 video (GitHub #3: ~35 frames/s at any size, "write to ffmpeg"
        // stalls); clips gain nothing above 48 kHz. Every source goes through the resampler already.
        let rate = audio_rate(rate);
        #[cfg(windows)]
        let out_idx = crate::gpucap::output_index(&cfg.monitor);
        #[cfg(not(windows))]
        let out_idx = 0;
        // Mode "gpu": own zero-copy pipeline (gpucap.rs). Mode "cpu": ffmpeg ddagrab + CPU copy + AMF.
        // ffmpeg-only zero-copy routes all fail on this PC (scale_d3d11, AMF hwmap/vpp_amf, h264_mf).
        // CPU fallback tries each vendor's encoder: AMD, NVIDIA, Intel.
        // 18 Nov 2026: then the software encoder (libx264) as the very last resort - a PC whose graphics drivers' encoders
        // all fail (a user's log: Intel MFT "ActivateObject: Unspecified error", QSV "MFX session -9", no nvEncodeAPI64.dll)
        // recorded NOTHING. Costs far more CPU, so it's never moved up the list and Echo says so (rec_core.rs).
        #[cfg(windows)]
        let all = ["gpu", "cpu", "cpu-nvenc", "cpu-qsv", SOFTWARE_MODE];
        // 13 Dec 2026: Linux has it too now, but only for a graphics driver without the encoder (Fedora's has no H.264):
        // gpu-screen-recorder does the encoding on the processor then
        #[cfg(not(windows))]
        let all = ["gpu", SOFTWARE_MODE];
        let mode_file = std::env::temp_dir().join("clipper_mode_v7.txt");
        let last: usize = fs::read_to_string(&mode_file).ok().and_then(|s| s.trim().parse().ok()).unwrap_or(0);
        // always try the zero-copy GPU path first; among the fallbacks, start with the one that worked last
        let mut order: Vec<usize> = (0..all.len()).collect();
        // the graphics card's own encoder first among the fallbacks (Intel -> Quick Sync, NVIDIA -> NVENC)
        #[cfg(windows)]
        {
            let first = match crate::gpucap::monitor_vendor(&cfg.monitor) { 0x10DE => Some(2), 0x8086 => Some(3), _ => None };
            if let Some(f) = first {
                order.retain(|&i| i != f);
                order.insert(1, f);
            }
        }
        if last > 0 && last < all.len() && all[last] != SOFTWARE_MODE {
            order.retain(|&i| i != last);
            order.insert(1, last);
        }
        // Settings > Quality > Recording GPU: another card than the monitor's goes first, with its own encoder (encgpu.rs)
        #[cfg(windows)]
        if let crate::encgpu::Plan::First(m) = crate::encgpu::plan(&cfg.encoder_gpu, crate::gpucap::monitor_vendor(&cfg.monitor), &crate::encgpu::cards().iter().map(|c| c.0).collect::<Vec<_>>()) {
            log_line(&format!("encoder GPU: {} picked in Settings - {m} first", cfg.encoder_gpu));
            if let Some(i) = all.iter().position(|x| *x == m) { order.retain(|&x| x != i); order.insert(0, i); }
        }
        GSR_MISSING.store(false, Ordering::Relaxed);
        let mut fails: Vec<String> = Vec::new();
        let note_fail = |fails: &mut Vec<String>, mode: &str, pos: u64| {
            fails.push(format!("{mode}: {}", enc_fail_reason(pos)));
            if let Ok(mut f) = ENC_FAILS.lock() { *f = fails.join(" | ").chars().take(900).collect(); }
        };
        if let Ok(mut f) = ENC_FAILS.lock() { f.clear(); }
        let mut next = 0;
        while next < order.len() {
            let i = order[next];
            next += 1;
            let mode = all[i];
            if mode == "gpu" && GPU_NO_PICTURE.load(Ordering::Relaxed) {
                log_line("gpu: skipped - it gave no picture earlier in this run");
                continue;
            }
            // Linux: a crash or a closed question isn't a reason to leave the graphics card
            if cfg!(not(windows)) && mode == SOFTWARE_MODE && crate::gsrwatch::end() != Some(crate::gsrwatch::End::NoEncoder) {
                continue;
            }
            let try_pos = fs::metadata(log_path()).map(|m| m.len()).unwrap_or(0);
            *crate::recorder::FIRST_PICTURE.lock().unwrap() = None;
            let _ = fs::remove_dir_all(&self.buf_dir);
            crate::diskcheck::drop_old_buffer(&self.buf_dir); // the /tmp one of older Echos (RAM on tmpfs)
            fs::create_dir_all(&self.buf_dir).map_err(err)?;
            let stop = Arc::new(AtomicBool::new(false));
            let mut pipe_name = None;
            let video: Vec<String> = if mode == "gpu" || cfg!(not(windows)) {
                // gpu-screen-recorder takes only H.264 for the processor, as does Windows' software mode below
                let small = (mode == SOFTWARE_MODE).then(|| Settings { codec: "h264".into(), ..software_settings(&cfg) });
                match gpu_input(i, &stop, small.as_ref().unwrap_or(&cfg), self.window.load(Ordering::Relaxed)) {
                    Some((args, name)) => {
                        pipe_name = Some(name);
                        args
                    }
                    None => {
                        note_fail(&mut fails, mode, try_pos);
                        continue;
                    }
                }
            } else {
                // the processor does the encoding: 720p at 30 FPS at most, whatever is set (full size at 60 takes most of a
                // CPU away from the game). The settings stay as they are for the day an encoder works.
                let small = (mode == SOFTWARE_MODE).then(|| software_settings(&cfg));
                let cfg = small.as_ref().unwrap_or(&cfg);
                let grab = format!("ddagrab=output_idx={out_idx}:framerate={}:draw_mouse={}", cfg.fps, cfg.capture_cursor as u8);
                let scale = match cfg.resolution.parse::<u32>() {
                    Ok(h) if mode == SOFTWARE_MODE => format!(",scale=-2:'min({h},trunc(ih/2)*2)'"),
                    Ok(h) => format!(",scale=-2:{h}"),
                    Err(_) => String::new(),
                };
                let c = match cfg.codec.as_str() { "hevc" => "hevc", "av1" => "av1", _ => "h264" };
                // smart bitrate: constant quality with the bitrate setting as the ceiling (see gpucap.rs); else CBR
                let peak = format!("{}M", cfg.bitrate_mbps);
                let buf = format!("{}M", cfg.bitrate_mbps * 2);
                let rc: Vec<&str> = match (mode, cfg.smart_bitrate) {
                    // libx264: constant quality under the ceiling (crf wins over -b:v), or the bitrate with the same ceiling
                    (SOFTWARE_MODE, true) => vec!["-crf", "21", "-maxrate", &peak, "-bufsize", &buf],
                    (SOFTWARE_MODE, false) => vec!["-maxrate", &peak, "-bufsize", &buf],
                    ("cpu-nvenc", true) => vec!["-rc", "vbr", "-maxrate", &peak, "-bufsize", &buf],
                    ("cpu-qsv", true) => vec!["-maxrate", &peak, "-bufsize", &buf],
                    (_, true) => vec!["-rc", "vbr_peak", "-maxrate", &peak],
                    ("cpu-nvenc", false) | (_, false) if mode != "cpu-qsv" => vec!["-rc", "cbr"],
                    _ => vec![],
                };
                let mut enc: Vec<String> = match mode {
                    "cpu-nvenc" => vec!["-c:v".into(), format!("{c}_nvenc"), "-preset".into(), "p3".into(), "-tune".into(), "ll".into()],
                    "cpu-qsv" => vec!["-c:v".into(), format!("{c}_qsv"), "-preset".into(), "veryfast".into()],
                    // always H.264, whatever the codec setting (x265 / AV1 in software are far too slow live); the fastest preset
                    SOFTWARE_MODE => ["-c:v", "libx264", "-preset", "ultrafast", "-tune", "zerolatency"].map(String::from).to_vec(),
                    // AMD skips frames under its bitrate cap unless told not to (half the frames gone in dark scenes, Dec 2026)
                    _ => vec!["-c:v".into(), format!("{c}_amf"), "-quality".into(), "speed".into(),
                        (if c == "h264" { "-frame_skipping" } else { "-skip_frame" }).into(), "0".into()],
                };
                enc.extend(rc.iter().map(|x| x.to_string()));
                // smart bitrate: average target below the hard ceiling (-maxrate), see gpucap.rs
                let pct = if cfg.smart_quality <= 72 { 60 } else if cfg.smart_quality <= 82 { 75 } else { 90 };
                let avg = if cfg.smart_bitrate { format!("{}k", cfg.bitrate_mbps * 10 * pct) } else { peak.clone() };
                // explicit full-range RGB -> TV-range BT.709 conversion (else clips come out dark)
                let mut v: Vec<String> = match raw_input(i, &stop, cfg, self.window.load(Ordering::Relaxed)) {
                    Some((args, name)) => {
                        pipe_name = Some(name);
                        args
                    }
                    None => vec![
                        "-filter_complex".into(), format!("{grab},hwdownload,format=bgra{scale},scale=in_range=pc:out_range=tv:out_color_matrix=bt709,format=nv12[v]"),
                        "-map".into(), "[v]".into(),
                    ],
                };
                if pipe_name.is_some() {
                    v.extend(["-r".into(), cfg.fps.to_string(), "-fps_mode".into(), "cfr".into()]);
                    // The card already made these frames TV-range BT.709. Raw frames carry no such label, so the
                    // "-colorspace bt709" below made ffmpeg convert every frame again on the processor: most of this
                    // path's CPU (5.5 s instead of 0.07 s for 10 s of 1080p60, ffmpeg 8) and brighter/shifted colours.
                    // setparams only labels them.
                    v.extend(["-vf".into(), "setparams=range=tv:colorspace=bt709:color_primaries=bt709:color_trc=bt709".into()]);
                }
                v.extend(enc);
                // the AMD card picked in Settings (only with frames over the pipe: ffmpeg's own grab would take the device too)
                #[cfg(windows)]
                if let Some(n) = crate::encgpu::amf_device(&cfg.encoder_gpu).filter(|_| mode == "cpu" && pipe_name.is_some()) {
                    v.extend(["-init_hw_device".to_string(), format!("d3d11va=amf:{n}")]);
                }
                v.extend(["-color_range", "tv", "-colorspace", "bt709", "-color_primaries", "bt709", "-color_trc", "bt709"].map(String::from));
                v.extend(["-b:v".to_string(), avg, "-g".to_string(), (cfg.fps * SEG).to_string()]);
                v
            };
            let t0 = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map_err(err)?.as_secs_f64();
            let audio_start = Instant::now();
            // video over a pipe carries the time of day, ffmpeg's own grab starts at 0
            let offset = pipe_name.is_some().then_some(t0);
            let tracks = if cfg.app_tracks { 7 } else { 3 };
            let nr = if cfg.mic && cfg.mic_denoise {
                Some(match denoise_model() {
                    Some(p) => format!("arnndn=m='{}':mix=0.9", ff_path(&p)),
                    None => "afftdn=nf=-25".into(),
                })
            } else { None };
            // The noise filter can output NaN (ffmpeg 8/9 arnndn: on silence and at the end; tested).
            // One NaN stops that track's AAC encoder for good -> mix + mic tracks empty/dead, clips can't save.
            // aeval turns NaN/Inf into 0 (cheap: 4 s of audio in 0.13 s).
            // (9 Nov 2026: a mono noise filter - average of both sides - halved its cost but made the developer's HyperX mic
            // ~5 dB quieter in clips, hard to hear under game sound: reverted, stereo as before)
            let nr = nr.map(|f| {
                let e = (0..if ch == 1 { 1 } else { 2 }).map(|i| format!("if(isnan(val({i}))+isinf(val({i})),0,val({i}))")).collect::<Vec<_>>().join("|");
                format!("{f},aeval=exprs='{e}'")
            });
            MIX_NO_MIC.store(nr.is_some(), Ordering::Relaxed);
            if let Ok(mut a) = AUDIO_SETUP.lock() {
                let filt = match &nr { Some(f) if f.starts_with("arnndn") => "RNNoise mic filter", Some(_) => "FFT mic filter", None => "no mic filter" };
                *a = format!("{rate} Hz, {ch} ch, {tracks} tracks, {filt}");
            }
            // a recording only needs the newest pieces in the buffer - the session worker copies them aside
            // the codec inside the pieces: the software encoder always makes H.264, whatever is set
            let inside = if mode == SOFTWARE_MODE { "h264" } else { cfg.codec.as_str() };
            let mut child = self.spawn(video, inside, offset, rate, ch, if rec_mode { self.settings().rec_buffer_seconds() } else { cfg.buffer_seconds() }, tracks, nr)?;
            if let Some(stdin) = child.stdin.take() {
                let (s, v) = (stop.clone(), self.volumes.clone());
                let (d, m, mn, apps) = (cfg.desktop_audio, cfg.mic, cfg.mic_device.clone(), cfg.app_tracks);
                super::outdev::set(&cfg.desktop_device, &cfg.voice_device); // GitHub #6: the devices sound comes from
                // Windows stamps every picture with the time of day: the sound has to count on the same clock
                let wall = cfg!(windows) && offset.is_some();
                std::thread::spawn(move || audio_thread(stdin, s, rate, ch, audio_start, wall, d, m, mn, v, apps));
            }
            std::thread::sleep(Duration::from_secs(3));
            // Over a pipe, a running ffmpeg isn't proof: it also keeps running while it waits for a picture that never
            // comes. On an RX 9060 XT (Dec 2026) the card's encoder took frames and gave nothing back, ffmpeg waited,
            // the health check restarted it 15 s later, the same mode was picked again, and nothing was ever recorded.
            // So a piped mode also needs its first encoded picture, within 10 s, or the next mode is tried. Windows only:
            // on Linux gpu-screen-recorder writes the pipe (just below).
            let timed = cfg!(windows) && mode == "gpu" && pipe_name.is_some() && timed_pipe(&cfg.codec);
            // Linux: gpu-screen-recorder says itself that pictures come, or ends (gsrwatch.rs). ffmpeg would go on waiting.
            #[cfg(target_os = "linux")]
            {
                crate::gsrwatch::settle(Duration::from_secs(5));
                if let Some(end) = crate::gsrwatch::end() {
                    log_line(&format!("{mode}: gpu-screen-recorder ended ({end:?}) - nothing is recorded this way"));
                    let _ = child.kill();
                    let _ = child.wait();
                }
            }
            if cfg!(windows) && pipe_name.is_some() && !first_picture_within(&mut child, Duration::from_secs(10)) && matches!(child.try_wait(), Ok(None)) {
                log_line(&format!("{mode}: no picture from the encoder after 13 s - this mode doesn't work here"));
                GPU_NO_PICTURE.store(mode == "gpu", Ordering::Relaxed);
                let _ = child.kill();
                let _ = child.wait();
            }
            if matches!(child.try_wait(), Ok(None)) {
                PERF_PIDS[0].store(child.id(), Ordering::Relaxed);
                *self.child.lock().unwrap() = Some(child);
                *self.audio_stop.lock().unwrap() = stop;
                *self.mode.lock().unwrap() = mode.into();
                let _ = fs::write(&mode_file, i.to_string());
                REC_LOG_POS.store(fs::metadata(log_path()).map(|m| m.len()).unwrap_or(0), Ordering::Relaxed);
                REC_STARTED_MS.store(now_ms(), Ordering::Relaxed);
                log_line(&format!("recording: {} ({} Hz, {} ch)",
                    match mode { "gpu" => "ZERO-COPY gpu pipeline", SOFTWARE_MODE => "SOFTWARE encoder x264 - no graphics encoder worked", _ => "cpu copy fallback" }, rate, ch));
                if mode != "gpu" && cfg!(windows) {
                    log_line(if pipe_name.is_some() { "backup: the picture is shrunk and converted on the graphics card" } else { "backup: ffmpeg grabs the screen itself" });
                }
                return Ok(());
            }
            // the exit code says a lot when ffmpeg printed nothing (-1094995529 = invalid data, -1073741819 = it crashed)
            match child.try_wait() {
                Ok(Some(st)) => log_line(&format!("ffmpeg quit with exit code {}", st.code().map_or("none".into(), |c| c.to_string()))),
                _ => log_line("ffmpeg quit, exit code unknown"),
            }
            stop.store(true, Ordering::Relaxed);
            // unblock a capture thread still waiting for ffmpeg to connect
            let piped = pipe_name.is_some();
            if let Some(n) = pipe_name {
                let _ = fs::OpenOptions::new().read(true).open(n);
            }
            // a moment for ffmpeg's last error lines (and the capture thread's) to reach the log
            std::thread::sleep(Duration::from_millis(if piped { 600 } else { 200 }));
            note_fail(&mut fails, mode, try_pos);
            // ffmpeg quit on frames with their times (an ffmpeg that reads IVF differently): the same mode again with
            // the bare stream, before the slower backups (12 Dec 2026);
            // the encoder gave a picture, so ffmpeg is what refused (a broken encoder isn't helped by the bare stream)
            if timed && crate::recorder::FIRST_PICTURE.lock().map(|p| p.is_some()).unwrap_or(false) {
                TIMED_FAILED.store(true, Ordering::Relaxed);
                log_line("--- gpu mode failed with frame times - trying it again as a bare stream ---");
                next -= 1;
                continue;
            }
            if cfg!(target_os = "linux") && crate::gsrqp::again() {
                next -= 1;
                continue;
            }
            log_line(&format!("--- {mode} mode failed, trying next ---"));
        }
        if GSR_MISSING.swap(false, Ordering::Relaxed) {
            #[cfg(target_os = "linux")]
            return Err(crate::screenshare::recorder_missing(crate::linuxutil::immutable_os(), crate::screenshare::offered()).into());
            #[cfg(not(target_os = "linux"))]
            return Err("Recorder failed to start: gpu-screen-recorder isn't installed".into());
        }
        match crate::gsrwatch::end() {
            Some(crate::gsrwatch::End::NoEncoder) => return Err(format!("Recorder failed to start: {}", crate::gsrwatch::fix_here(&cfg.codec))),
            Some(crate::gsrwatch::End::Cancelled) => return Err("Recorder failed to start: the question which screen to share was closed".into()),
            Some(crate::gsrwatch::End::Stopped(why)) => return Err(format!("Recorder failed to start: gpu-screen-recorder stopped ({why})")),
            None => {}
        }
        Err("Recorder failed to start: no video encoder worked on this PC - update your graphics drivers (NVIDIA / AMD / Intel) and restart the PC".into())
    }

    fn spawn(&self, video: Vec<String>, codec: &str, audio_offset: Option<f64>, rate: u32, ch: u16, buffer_secs: u32, tracks: usize,
             denoise: Option<String>) -> Result<Child, String> {
        let log = fs::OpenOptions::new().create(true).append(true).open(log_path()).map_err(err)?;
        // generous spare segments: a long save reads the oldest ones while recording continues
        let wrap = buffer_secs / SEG + 20;
        let mut args: Vec<String> = vec![
            "-hide_banner".into(), "-nostdin".into(), "-loglevel".into(), "error".into(), "-y".into(),
            // input 0: audio from our stdin pipe
            "-thread_queue_size".into(), "8192".into(),
            "-f".into(), "s16le".into(), "-ar".into(), rate.to_string(), "-ac".into(), (ch as usize * tracks).to_string(),
        ];
        if let Some(t0) = audio_offset.filter(|_| wall_clock_audio_ok(super::save::ffmpeg_major())) {
            // gpu mode: video carries wall-clock timestamps; put audio on the same clock.
            args.extend(["-itsoffset".into(), format!("{t0:.6}")]);
        }
        args.extend(["-i".into(), "pipe:0".into()]);
        // audio tracks: 0 = mix (what players play), 1 = all desktop sound, 2 = mic, (3 = game, 4 = Discord, 5 = browsers)
        let c = ch as usize;
        let pan = |o: usize| (0..c).map(|i| format!("c{i}=c{}", o + i)).collect::<Vec<_>>().join("|");
        let lay = if c == 1 { "mono" } else { "stereo" };
        let mut fc = (0..tracks).map(|t| format!("[0:a]pan={lay}|{}[a{t}]", pan(t * c))).collect::<Vec<_>>().join(";");
        if let Some(nr) = denoise {
            // mic cleaned by the noise filter; the mix track is rebuilt from desktop + cleaned mic
            fc = format!("[0:a]asplit={tracks}{}", (0..tracks).map(|t| format!("[s{t}]")).collect::<String>());
            // track 0 from the app arrives WITHOUT the mic here (MIX_NO_MIC): add the cleaned mic to it
            for t in 0..tracks {
                fc += &format!(";[s{t}]pan={lay}|{}", pan(t * c));
                match t {
                    0 => fc += "[dm]",
                    1 => fc += "[a1]",
                    2 => fc += &format!("[m1];[m1]{nr},asplit[a2][mm]"),
                    _ => fc += &format!("[a{t}]"),
                }
            }
            fc += ";[dm][mm]amix=inputs=2:normalize=0:duration=longest[a0]";
        }
        let mut tail: Vec<String> = vec!["-filter_complex".into(), fc];
        for t in 0..tracks {
            tail.extend(["-map".into(), format!("[a{t}]")]);
        }
        // RAW audio in the buffer (SMPTE 302M = PCM inside MPEG-TS), AAC only when a clip is saved (join):
        // the 7 live AAC encoders were ~90 % of the recorder's audio CPU (9 Nov 2026, real FiveM audio:
        // 7.05 -> 0.68 % of a core, ffmpeg 27 -> 21 MB). Costs: a save encodes (~2 s per clip minute) and the
        // buffer writes ~1.6 MB/s more to disk. Clip files are the same AAC 160k as before.
        let (acodec, container) = buffer_format(codec);
        tail.extend::<Vec<String>>(vec![
            "-c:a".into(), acodec.into(), "-strict".into(), "-2".into(), "-ac".into(), "2".into(),
            "-f".into(), "segment".into(),
            "-segment_time".into(), SEG.to_string(),
            "-segment_wrap".into(), wrap.to_string(),
            "-reset_timestamps".into(), "1".into(),
            "-segment_format".into(), container.into(),
        ]);
        if container == "matroska" {
            // each finished piece's video cut times, for exact joins (save.rs listed_lengths)
            tail.extend::<Vec<String>>(vec![
                "-segment_list".into(), self.buf_dir.join(super::save::PIECE_LIST).to_string_lossy().into_owned(),
                "-segment_list_type".into(), "csv".into(), "-segment_list_size".into(), wrap.to_string(),
            ]);
        }
        ffmpeg()
            .args(no_tqs(args))
            .args(no_tqs(video))
            .args(&tail)
            .arg(self.buf_dir.join("seg_%04d.ts"))
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(log)
            .spawn()
            .map_err(|e| format!("Could not start ffmpeg (is it installed?): {e}"))
    }

    pub fn stop(&self) {
        let _life = self.life.lock().unwrap_or_else(|e| e.into_inner());
        self.stop_inner();
    }

    /// Echo is quitting or updating: also stop the helpers that outlive the recorder (the cloud streaming
    /// server). Left running, it kept tools\rclone.exe locked so the installer couldn't replace it.
    pub fn shutdown(&self) {
        self.stop();
        self.stop_serve();
    }

    fn stop_inner(&self) {
        self.audio_stop.lock().unwrap().store(true, Ordering::Relaxed);
        if let Some(mut c) = self.child.lock().unwrap().take() {
            let _ = c.kill(); // mpegts segments are safe to cut
            let _ = c.wait();
        }
    }

    /// Linux: gpu-screen-recorder ended by itself while ffmpeg goes on with the sound alone (gsrwatch.rs). Ends ffmpeg too,
    /// so `is_recording` is false and the watch loop starts the recorder again as after any other crash.
    pub fn picture_ended(&self) -> Option<crate::gsrwatch::End> {
        let end = crate::gsrwatch::end()?;
        let mut child = self.child.lock().unwrap();
        let c = child.as_mut()?;
        if !matches!(c.try_wait(), Ok(None)) {
            return None;
        }
        let _ = c.kill(); // mpegts segments are safe to cut
        let _ = c.wait();
        Some(end)
    }

    /// Recorder runs but is broken: no new buffer segment for 20 s (ffmpeg stuck), or an encoder inside ffmpeg
    /// stopped (e.g. "Input contains NaN" -> "Terminating thread"; ffmpeg itself keeps running, so the
    /// "stopped unexpectedly" watchdog never sees it). Called by main's 3 s loop.
    pub fn health(&self) -> Option<String> {
        if !self.is_recording() {
            return None;
        }
        if let Some(age) = self.buffer_age() {
            if age > 20.0 {
                return Some(format!("no new recording data for {age:.0} s"));
            }
        }
        let wrote = AUDIO_WROTE_AT.load(Ordering::Relaxed);
        if wrote > 0 && now_ms().saturating_sub(wrote) > 15_000 {
            return Some(format!("ffmpeg stopped taking audio {} s ago", now_ms().saturating_sub(wrote) / 1000));
        }
        // 19 Dec 2026: the sound kept flowing while the picture's pipe write was stuck for 47 min - one audio-only
        // segment grew to 5 GB and every save failed ("dimensions not set"). No frame written for 15 s = restart.
        #[cfg(windows)]
        {
            let wrote = crate::gpucap::VIDEO_WROTE_AT.load(Ordering::Relaxed);
            if wrote > 0 && now_ms().saturating_sub(wrote) > 15_000 {
                return Some(format!("no picture reached ffmpeg for {} s (ffmpeg stopped taking the video)", now_ms().saturating_sub(wrote) / 1000));
            }
        }
        if super::sounddrop::take_sound_dropped() {
            return Some("ffmpeg didn't take the sound for over 8 s - some was dropped, a restart puts it back in step with the picture".into());
        }
        #[cfg(windows)]
        if let Some(why) = self.device_changed() {
            return Some(why);
        }
        use std::io::{Read, Seek, SeekFrom};
        let pos = REC_LOG_POS.load(Ordering::Relaxed);
        let mut f = fs::File::open(log_path()).ok()?;
        let len = f.metadata().ok()?.len();
        if len < pos {
            REC_LOG_POS.store(len, Ordering::Relaxed); // log was rotated
            return None;
        }
        let mut new = Vec::new();
        f.seek(SeekFrom::Start(pos.max(len.saturating_sub(256 * 1024)))).ok()?;
        f.take(256 * 1024).read_to_end(&mut new).ok()?;
        REC_LOG_POS.store(len, Ordering::Relaxed);
        let t = String::from_utf8_lossy(&new);
        // only the recorder's ffmpeg writes straight into the log; exports etc. go through log_line (counted there):
        // an export failing on an encoder restarted the recorder over and over ("Recorder stopped" spam)
        let seen: u64 = REC_FAIL_MARKS.iter().map(|m| t.matches(m).count() as u64).sum();
        let other = LOGGED_MARKS.swap(0, Ordering::Relaxed);
        if seen > other {
            return Some("an encoder inside ffmpeg stopped".into());
        }
        None
    }

    /// Every 10 s: is Echo still capturing the devices Windows uses now? Desktop sound follows the default
    /// output (headset back on -> Windows switches to it, Echo was still on the speakers = silent clips);
    /// the mic follows the default input, or the chosen mic once it's plugged in again.
    #[cfg(windows)]
    fn device_changed(&self) -> Option<String> {
        let now = now_unix();
        if now.saturating_sub(DEV_CHECKED.load(Ordering::Relaxed)) < 10 {
            return None;
        }
        DEV_CHECKED.store(now, Ordering::Relaxed);
        let cfg = self.settings();
        let cur = CAP_DEV.lock().unwrap().clone();
        let host = cpal::default_host();
        // a chosen output device (outdev.rs) doesn't follow the default; one that was missing at start: is it back?
        if cfg.desktop_audio {
            let back = || host.output_devices().ok().and_then(|mut it| it.find(|d| d.name().map_or(false, |n| n == cfg.desktop_device))).map(|_| cfg.desktop_device.clone());
            if let Some(n) = if cfg.desktop_device.is_empty() { host.default_output_device().and_then(|d| d.name().ok()) } else if cur[0] != cfg.desktop_device { back() } else { None } {
                if n != cur[0] {
                    return Some(format!("default speakers are now '{n}' (was '{}')", cur[0]));
                }
            }
        }
        // a voice chat device that was missing at start is back
        if cfg.app_tracks && !cfg.voice_device.is_empty() && cur[2] != cfg.voice_device
            && host.output_devices().ok().is_some_and(|mut it| it.any(|d| d.name().map_or(false, |n| n == cfg.voice_device))) {
            return Some(format!("voice chat device '{}' is back", cfg.voice_device));
        }
        if cfg.mic && !MIC_MUTED.load(Ordering::Relaxed) {
            let want = if cfg.mic_device.is_empty() {
                host.default_input_device().and_then(|d| d.name().ok())
            } else if cur[1] != cfg.mic_device {
                // the chosen mic was missing at start: is it back?
                host.input_devices().ok().and_then(|mut it| it.find(|d| d.name().map_or(false, |n| n == cfg.mic_device)))
                    .map(|_| cfg.mic_device.clone())
            } else { None };
            if let Some(n) = want {
                if n != cur[1] {
                    return Some(format!("microphone is now '{n}' (was '{}')", cur[1]));
                }
            }
        }
        None
    }

    /// Seconds since ffmpeg last wrote to the replay buffer (None = no buffer yet).
    pub fn buffer_age(&self) -> Option<f64> {
        let newest = fs::read_dir(&self.buf_dir).ok()?
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.extension().is_some_and(|x| x == "ts"))
            .filter_map(|p| modified(&p))
            .max()?;
        Some(SystemTime::now().duration_since(newest).map(|d| d.as_secs_f64()).unwrap_or(0.0))
    }

    /// Records a short test clip (outside the library) and checks video + every audio track.
    /// Returns (check, ok, detail) rows. Needs the recorder running.
    pub fn self_test(&self) -> Vec<(String, bool, String)> {
        let mut r: Vec<(String, bool, String)> = Vec::new();
        let cfg = self.settings();
        let mode = self.mode.lock().unwrap().clone();
        if !self.is_recording() {
            r.push(("Recorder running".into(), false, "Not recording - press Restart recorder, then try again".into()));
            return r;
        }
        r.push(("Recorder running".into(), true, match mode.as_str() {
            "gpu" => "Zero-copy GPU capture".into(),
            SOFTWARE_MODE if cfg!(target_os = "linux") => format!("Recording with your processor, 720p 30 FPS. {}", crate::gsrwatch::fix_here(&cfg.codec)),
            SOFTWARE_MODE => "Software encoder (x264) - no graphics encoder worked: update your graphics drivers. Costs a lot more CPU".into(),
            m => format!("CPU fallback ({m}) - works, but costs more performance"),
        }));
        log_line("selftest: recording 6 s");
        std::thread::sleep(Duration::from_secs(6));
        let out = std::env::temp_dir().join("clipper_selftest.mp4");
        let _ = fs::remove_file(&out);
        if let Err(e) = self.save_to(Some(5), Some(out.clone())) {
            r.push(("Save a clip".into(), false, e));
            return r;
        }
        r.push(("Save a clip".into(), true, format!("{:.1} MB for ~5 s", fs::metadata(&out).map(|m| m.len()).unwrap_or(0) as f64 / 1e6)));
        // video
        let probe = hidden("ffprobe")
            .args(["-v", "error", "-select_streams", "v:0", "-show_entries", "stream=codec_name,width,height,avg_frame_rate:format=duration", "-of", "default=nw=1"])
            .arg(&out).output().map(|o| String::from_utf8_lossy(&o.stdout).to_string()).unwrap_or_default();
        let get = |k: &str| probe.lines().find_map(|l| l.strip_prefix(&format!("{k}="))).unwrap_or("").to_string();
        let fps = { let f = get("avg_frame_rate"); let mut it = f.split('/'); let a: f64 = it.next().and_then(|x| x.parse().ok()).unwrap_or(0.0); let b: f64 = it.next().and_then(|x| x.parse().ok()).unwrap_or(1.0); if b > 0.0 { a / b } else { 0.0 } };
        let dur: f64 = get("duration").parse().unwrap_or(0.0);
        let vok = !get("codec_name").is_empty() && dur >= 3.0;
        r.push(("Video".into(), vok, if vok {
            format!("{} {}x{} · {:.0} FPS (set: {}) · {:.1} s", get("codec_name").to_uppercase(), get("width"), get("height"), fps, cfg.fps, dur)
        } else { "No usable video in the test clip - see the log".into() }));
        let set_fps = if self.mode.lock().is_ok_and(|m| m.as_str() == SOFTWARE_MODE) { cfg.fps.min(30) } else { cfg.fps };
        if vok && fps > 0.0 && fps < set_fps as f64 * 0.85 {
            r.push(("Frame rate".into(), false, format!("Only {fps:.0} of {} FPS - try a lower resolution / FPS, or the GPU is very busy", set_fps)));
        }
        // a nearly black picture usually means the capture shows nothing (e.g. protected content / wrong monitor)
        let luma = ffmpeg().args(["-hide_banner", "-nostats", "-i"]).arg(&out)
            .args(["-vf", "signalstats,metadata=print:key=lavfi.signalstats.YAVG", "-frames:v", "30", "-f", "null", "-"])
            .output().map(|o| String::from_utf8_lossy(&o.stderr).to_string()).unwrap_or_default();
        let ys: Vec<f64> = luma.lines().filter_map(|l| l.split("YAVG=").nth(1).and_then(|v| v.trim().parse().ok())).collect();
        if !ys.is_empty() {
            let avg = ys.iter().sum::<f64>() / ys.len() as f64;
            r.push(("Picture".into(), avg > 18.0, if avg > 18.0 { "Not black".into() } else { "The picture is (almost) black - wrong monitor, or the screen was dark".into() }));
        }
        // audio tracks
        let names = ["Mix (what players hear)", "All desktop sound", "Microphone", "Game", "Voice chat", "Browsers", "Music apps"];
        let n = self.audio_tracks(&out.to_string_lossy());
        let want = if cfg.app_tracks { 7 } else { 3 };
        r.push(("Audio tracks".into(), n as usize == want, format!("{n} of {want}")));
        let mut peaks = vec![];
        for t in 0..n.min(7) {
            let o = ffmpeg().args(["-hide_banner", "-nostats", "-i"]).arg(&out)
                .args(["-map", &format!("0:a:{t}"), "-af", "volumedetect", "-f", "null", "-"])
                .output().map(|o| String::from_utf8_lossy(&o.stderr).to_string()).unwrap_or_default();
            let max: f64 = o.lines().find_map(|l| l.split("max_volume:").nth(1)).and_then(|v| v.trim().trim_end_matches("dB").trim().parse().ok()).unwrap_or(-91.0);
            let silent = max <= -60.0;
            let name = names[t as usize];
            peaks.push((name, max));
            // apps that aren't running are silent on purpose; desktop + mic should have sound if they're on
            let expect = match t { 1 => cfg.desktop_audio, 2 => cfg.mic && !MIC_MUTED.load(Ordering::Relaxed) && !PTT_ON.load(Ordering::Relaxed), 0 => cfg.desktop_audio || cfg.mic, _ => false };
            let detail = if silent {
                match t {
                    1 => "Silent - play some sound while testing".to_string(),
                    // 11 Dec 2026 (ticket): not a sound at all while Discord heard the mic = Windows' generic sound driver
                    2 if cfg!(windows) && max <= -90.0 => "No sound at all from the mic. If Discord hears it, install the sound driver from your PC or motherboard maker.".to_string(),
                    2 => "Silent - say something while testing (or check the mic device)".to_string(),
                    0 => "Silent".to_string(),
                    _ => "Silent (fine if that app isn't running / playing)".to_string(),
                }
            } else if t == 2 && expect && max < -40.0 {
                // 8 Dec 2026: a mic at -45 dB passed as "Sound" while friends could barely hear the player
                format!("Very quiet (peak {max:.0} dB) - say something while testing; if you did, turn the mic up (Settings > Audio > Microphone, or the device's own level) or pick another mic")
            } else { format!("Sound (peak {max:.0} dB)") };
            let quiet = t == 2 && expect && !silent && max < -40.0;
            r.push((format!("Audio: {name}"), !(silent && expect) && !quiet, detail));
        }
        log_line(&format!("selftest: audio peaks: {}", peaks.iter().map(|(n, m)| format!("{n} {m:.0} dB")).collect::<Vec<_>>().join(", ")));
        // silent desktop/mic: write what the recorder is really doing to the log (one PC had
        // all 6 tracks empty, not reproducible elsewhere)
        if r.iter().any(|(a, ok, _)| !ok && a.starts_with("Audio")) {
            let wrote = AUDIO_WROTE_AT.load(Ordering::Relaxed);
            log_line(&format!("selftest: audio writer last wrote {} ms ago, recorder running {} s",
                if wrote > 0 { now_ms().saturating_sub(wrote) as i64 } else { -1 },
                now_ms().saturating_sub(REC_STARTED_MS.load(Ordering::Relaxed)) / 1000));
            let mut segs: Vec<(SystemTime, PathBuf)> = fs::read_dir(&self.buf_dir).into_iter().flatten()
                .filter_map(|e| e.ok().map(|e| e.path()))
                .filter(|p| p.extension().is_some_and(|x| x == "ts"))
                .filter_map(|p| modified(&p).map(|t| (t, p))).collect();
            segs.sort();
            let v = ffmpeg().arg("-version").output().map(|o| String::from_utf8_lossy(&o.stdout).lines().next().unwrap_or("").to_string()).unwrap_or_default();
            log_line(&format!("selftest: {v}"));
            // the newest finished segment (the very newest is still being written)
            if let Some((_, seg)) = segs.iter().rev().nth(1) {
                let o = hidden("ffprobe").args(["-v", "error", "-count_packets", "-show_entries",
                    "stream=index,codec_type,sample_rate,start_time,nb_read_packets", "-of", "csv=p=0"]).arg(seg)
                    .output().map(|o| format!("{} {}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr)))
                    .unwrap_or_default();
                log_line(&format!("selftest: {} -> {}", seg.file_name().unwrap_or_default().to_string_lossy(),
                    o.split_whitespace().collect::<Vec<_>>().join(" ")));
            }
        }
        let _ = fs::remove_file(&out);
        log_line(&format!("selftest: {}", r.iter().map(|(a, ok, b)| format!("{a}={}{}", if *ok { "ok" } else { "FAIL " }, if *ok { String::new() } else { b.clone() })).collect::<Vec<_>>().join(", ")));
        r
    }
}

/// Some ffmpeg builds on Linux (logs from 25 Nov and 1 Dec 2026, Fedora with the system ffmpeg) only know
/// -thread_queue_size as an output option and refuse to start ("cannot be applied to input url pipe:0"), so every
/// mode failed. I ask ffmpeg once whether it has the input one, and leave the option out where it doesn't.
fn no_tqs(args: Vec<String>) -> Vec<String> {
    static OK: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    let ok = *OK.get_or_init(|| {
        let out = ffmpeg().args(["-hide_banner", "-h", "long"]).output();
        let ok = out.map_or(true, |o| String::from_utf8_lossy(&o.stdout).contains("queued packets from the demuxer"));
        if !ok {
            log_line("ffmpeg: this ffmpeg has no -thread_queue_size for inputs - left out");
        }
        ok
    });
    if ok {
        return args;
    }
    let mut out = Vec::with_capacity(args.len());
    let mut it = args.into_iter();
    while let Some(a) = it.next() {
        if a == "-thread_queue_size" {
            it.next();
        } else {
            out.push(a);
        }
    }
    out
}

/// The buffer pieces' audio codec and container for this video codec. MPEG-TS can't carry AV1 for ffmpeg: it writes the
/// picture as unnamed data and reads it back as no video at all, so every AV1 save failed with "ffmpeg failed to join
/// the clip" (GitHub issue #3, Dec 2026, an RTX 5080). AV1 goes into Matroska with plain PCM (s302m only exists in
/// MPEG-TS). The files keep their .ts name - ffmpeg finds the format from what's inside, and everything that lists
/// the buffer looks for .ts.
/// It goes by the codec alone. It used to look for AV1 in ffmpeg's input options, and when the Windows frames began to
/// travel in IVF (2.0.53), which says nothing about the codec, every AV1 clip on Windows was lost the same way again.
fn buffer_format(codec: &str) -> (&'static str, &'static str) {
    if codec == "av1" { ("pcm_s16le", "matroska") } else { ("s302m", "mpegts") }
}

/// What gpu-screen-recorder writes into the pipe. 8 Dec 2026: AV1 in MPEG-TS is unnamed data for ffmpeg ("Stream map
/// '' matches no streams"), so on Linux every start with AV1 failed and Echo said "no video encoder worked" (an RX 9070
/// XT, CachyOS, gsr 6.2.1; the same on Nobara). AV1 goes through the pipe as Matroska, which ffmpeg reads from a pipe;
/// H.264 / HEVC stay MPEG-TS as before.
#[cfg(any(target_os = "linux", test))]
fn gsr_container(codec: &str) -> &'static str {
    if codec == "av1" { "matroska" } else { "mpegts" }
}

/// gpu-screen-recorder's -s is a box the picture is shrunk into, shape kept. A 16:9 box made an ultrawide screen
/// (3440x1440 at "1080") come out 1920x804; a box four times as wide as tall lets the height decide on any screen.
/// Never wider than 4096: H.264 encoders stop there (outsize.rs), a 5120x1440 screen then records at 4096x1152.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn gsr_size_limit(h: u32) -> String {
    format!("{}x{h}", (h * 4).min(4096))
}

#[cfg(test)]
mod ts_tests {
    /// Ubuntu 24.04's ffmpeg 6.1 (and 7.x) got no sound into the buffer with the time-of-day offset
    #[test]
    fn old_ffmpeg_gets_the_sound_without_the_time_of_day_offset() {
        assert!(!super::wall_clock_audio_ok(6) && !super::wall_clock_audio_ok(7) && !super::wall_clock_audio_ok(0));
        assert!(super::wall_clock_audio_ok(8) && super::wall_clock_audio_ok(9) && super::wall_clock_audio_ok(99));
    }

    /// ffmpeg takes the rule, and a steady 60 fps stream comes out with every step exactly one frame
    #[test]
    fn steady_ts_keeps_a_steady_stream_even() {
        use std::process::Command;
        let dir = std::env::temp_dir().join(format!("echo-ts-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let src = dir.join("src.h264");
        let ok = Command::new("ffmpeg").args(["-v", "error", "-y", "-f", "lavfi", "-i", "testsrc2=s=160x90:r=60:d=2", "-c:v", "libx264", "-bf", "0"])
            .arg(&src).status().map(|s| s.success()).unwrap_or(false);
        if !ok {
            eprintln!("no ffmpeg with libx264 here - skipped");
            return;
        }
        let out = Command::new("ffmpeg").args(["-v", "error", "-f", "h264", "-framerate", "60", "-i"]).arg(&src)
            .args(["-c:v", "copy", "-bsf:v", &super::steady_ts(60), "-f", "framecrc", "-"]).output().unwrap();
        let text = String::from_utf8_lossy(&out.stdout);
        let pts: Vec<i64> = text.lines().filter(|l| !l.starts_with('#')).filter_map(|l| l.split(',').nth(2)?.trim().parse().ok()).collect();
        assert!(pts.len() >= 119, "{}", String::from_utf8_lossy(&out.stderr));
        let steps: std::collections::BTreeSet<i64> = pts.windows(2).map(|w| w[1] - w[0]).collect();
        assert_eq!(steps.len(), 1, "steps {steps:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// an encoder that holds frames back up to 0.6 s in a 1.4 s rhythm (arrival steps from 0 to 33 ms): the clip still
    /// gets even steps, no gaps and no doubled frames
    #[test]
    fn steady_ts_smooths_an_encoder_that_holds_frames_back() {
        use std::process::Command;
        let dir = std::env::temp_dir().join(format!("echo-ts2-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let src = dir.join("swing.ts");
        let ok = Command::new("ffmpeg").args(["-v", "error", "-y", "-f", "lavfi", "-i", "testsrc2=s=160x90:r=60:d=30", "-c:v", "libx264", "-preset", "ultrafast", "-bf", "0",
            "-bsf:v", "setts=ts=(N/60+0.6*abs(mod(N/84\\,1)*2-1))/TB", "-f", "mpegts"])
            .arg(&src).status().map(|s| s.success()).unwrap_or(false);
        if !ok {
            eprintln!("no ffmpeg with libx264 here - skipped");
            return;
        }
        let out = Command::new("ffmpeg").args(["-v", "error", "-i"]).arg(&src)
            .args(["-c:v", "copy", "-bsf:v", &super::steady_ts(60), "-f", "framecrc", "-"]).output().unwrap();
        let text = String::from_utf8_lossy(&out.stdout);
        let mut pts: Vec<i64> = text.lines().filter(|l| !l.starts_with('#')).filter_map(|l| l.split(',').nth(2)?.trim().parse().ok()).collect();
        pts.sort();
        assert!(pts.len() >= 1790, "{}", String::from_utf8_lossy(&out.stderr));
        // framecrc counts in 1/90000 here: one frame = 1500
        let (gaps, doubles) = pts.windows(2).map(|w| w[1] - w[0]).fold((0, 0), |(g, d), s| (g + (s > 2250) as u32, d + (s < 750) as u32));
        assert_eq!((gaps, doubles), (0, 0));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 30 s at 60 frames a second, then a minute at 35 (a game keeping the graphics card full), then 60 again: the
    /// picture's times catch up with the arrival times instead of staying up to 1 s ahead of them (the sound late)
    #[test]
    fn steady_ts_follows_a_pace_that_lasts() {
        use std::process::Command;
        let dir = std::env::temp_dir().join(format!("echo-ts3-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let src = dir.join("slow.ts");
        let ok = Command::new("ffmpeg").args(["-v", "error", "-y", "-f", "lavfi", "-i", "testsrc2=s=64x36:r=60:d=95", "-c:v", "libx264", "-preset", "ultrafast", "-bf", "0",
            "-bsf:v", "setts=ts=if(lt(N\\,1800)\\,N/60\\,if(lt(N\\,3900)\\,30+(N-1800)/35\\,90+(N-3900)/60))/TB", "-f", "mpegts"])
            .arg(&src).status().map(|s| s.success()).unwrap_or(false);
        if !ok {
            eprintln!("no ffmpeg with libx264 here - skipped");
            return;
        }
        let times = |bsf: Option<String>| -> Vec<i64> {
            let mut c = Command::new("ffmpeg");
            c.args(["-v", "error", "-i"]).arg(&src).args(["-c:v", "copy"]);
            if let Some(b) = bsf {
                c.args(["-bsf:v", &b]);
            }
            let out = c.args(["-f", "framecrc", "-"]).output().unwrap();
            String::from_utf8_lossy(&out.stdout).lines().filter(|l| !l.starts_with('#')).filter_map(|l| l.split(',').nth(2)?.trim().parse().ok()).collect()
        };
        let (arrived, out) = (times(None), times(Some(super::steady_ts(60))));
        assert!(arrived.len() >= 5600 && out.len() == arrived.len(), "{} / {}", arrived.len(), out.len());
        // seconds off the arrival time (framecrc counts in 1/90000 here)
        let off: Vec<f64> = out.iter().zip(&arrived).map(|(o, a)| ((o - out[0]) - (a - arrived[0])) as f64 / 90000.0).collect();
        // the last 25 s of the slow minute (before the change: 1.0 s the whole time)
        let tail = &off[3000..3900];
        let mean = tail.iter().map(|x| x.abs()).sum::<f64>() / tail.len() as f64;
        assert!(mean < 0.05, "picture {mean:.3} s off its arrival");
        // the steady part before it untouched, and never two frames at one time
        assert!(off[..1800].iter().all(|x| x.abs() < 0.001));
        let mut sorted = out.clone();
        sorted.sort();
        assert!(sorted.windows(2).all(|w| w[1] > w[0]));
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod size_tests {
    #[test]
    fn the_height_decides() {
        assert_eq!(super::gsr_size_limit(1080), "4096x1080");
        assert_eq!(super::gsr_size_limit(720), "2880x720");
        assert_eq!(super::gsr_size_limit(1440), "4096x1440");
    }

    #[test]
    fn sound_at_most_48k() {
        // GitHub #3: a 96 kHz headset made ffmpeg too slow for 4K60
        assert_eq!(super::audio_rate(96000), 48000);
        assert_eq!(super::audio_rate(192000), 48000);
        assert_eq!(super::audio_rate(48000), 48000);
        assert_eq!(super::audio_rate(44100), 44100);
    }
}

#[cfg(test)]
mod buffer_tests {
    use super::{buffer_format, gsr_container};
    use std::process::{Command, Stdio};

    #[test]
    fn av1_goes_into_matroska() {
        assert_eq!(buffer_format("h264"), ("s302m", "mpegts"));
        assert_eq!(buffer_format("hevc"), ("s302m", "mpegts"));
        assert_eq!(buffer_format("av1"), ("pcm_s16le", "matroska"));
        // gpu-screen-recorder's pipe on Linux
        assert_eq!(gsr_container("av1"), "matroska");
        assert_eq!(gsr_container("hevc"), "mpegts");
    }

    /// Real ffmpeg: AV1 the way Windows records it - frames with their times through the pipe's input options
    /// (framepipe.rs), cut into the buffer's pieces, joined like a save. The clip must have its picture, all of it.
    #[test]
    fn a_windows_av1_clip_has_its_picture() {
        let dir = std::env::temp_dir().join(format!("echo-win-codecs-{}", std::process::id()));
        let ff = || {
            let mut c = Command::new("ffmpeg");
            c.args(["-hide_banner", "-loglevel", "error", "-y"]).stdout(Stdio::null()).stderr(Stdio::null());
            c
        };
        let ok = |c: &mut Command| c.status().is_ok_and(|s| s.success());
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let es = dir.join("frames.ivf");
        if !ok(ff().args(["-f", "lavfi", "-i", "testsrc2=s=320x240:r=60:d=6", "-c:v", "libsvtav1", "-preset", "12",
            "-g", "120", "-f", "ivf"]).arg(&es)) {
            eprintln!("this ffmpeg can't encode AV1 - skipped");
            let _ = std::fs::remove_dir_all(&dir);
            return;
        }
        let (acodec, container) = buffer_format("av1");
        assert!(ok(ff().args(["-f", "lavfi", "-i", "anullsrc=r=48000:cl=stereo:d=6"])
            .args(crate::framepipe::input_args("av1", es.to_str().unwrap()))
            .args(["-map", "0:a", "-c:a", acodec, "-strict", "-2", "-f", "segment", "-segment_time", "2", "-reset_timestamps", "1",
                "-segment_format", container, "-segment_list_type", "csv", "-segment_list"])
            .arg(dir.join(super::super::save::PIECE_LIST)).arg(dir.join("seg_%04d.ts"))), "no pieces");
        let mut segs: Vec<_> = std::fs::read_dir(&dir).unwrap().flatten().map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|x| x == "ts")).collect();
        segs.sort();
        assert_eq!(segs.len(), 3);
        let (list, out) = (dir.join("list.txt"), dir.join("clip.mp4"));
        std::fs::write(&list, super::super::save::concat_list(&segs).body).unwrap();
        assert!(ok(ff().args(["-f", "concat", "-safe", "0", "-i"]).arg(&list)
            .args(["-map", "0:v", "-map", "0:a", "-c:v", "copy", "-c:a", "aac", "-f", "mp4"]).arg(&out)), "the pieces didn't join");
        let frames = Command::new("ffprobe").args(["-v", "error", "-select_streams", "v", "-show_entries", "packet=pts_time", "-of", "csv=p=0"])
            .arg(&out).output().map(|o| String::from_utf8_lossy(&o.stdout).lines().count()).unwrap_or(0);
        assert!((358..=360).contains(&frames), "{frames} of 360 pictures");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Real ffmpeg (skipped without one that encodes AV1): 144 fps AV1 pieces written the way the buffer writes them
    /// (with the list of cut times), one cut short like the piece still being written, then joined the way a save joins
    /// them - the clip must have its video, and no frame step at the joins longer than one and a half frames.
    #[test]
    fn av1_pieces_join_into_a_clip() {
        let ff = std::env::var("ECHO_TEST_FFMPEG").unwrap_or_else(|_| "ffmpeg".into());
        let dir = std::env::temp_dir().join(format!("echo-av1-buf-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let (acodec, container) = buffer_format("av1");
        let made = Command::new(&ff)
            .args(["-hide_banner", "-loglevel", "error", "-y", "-f", "lavfi", "-i", "testsrc2=s=320x240:r=144:d=6",
                "-f", "lavfi", "-i", "sine=r=48000:d=6", "-map", "0:v", "-map", "1:a", "-map", "1:a",
                "-c:v", "libsvtav1", "-preset", "12", "-g", "288", "-c:a", acodec, "-strict", "-2", "-ac", "2",
                "-f", "segment", "-segment_time", "2", "-reset_timestamps", "1", "-segment_format", container,
                "-segment_list_type", "csv", "-segment_list"])
            .arg(dir.join(super::super::save::PIECE_LIST)).arg(dir.join("seg_%04d.ts")).stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok_and(|s| s.success());
        if !made {
            eprintln!("this ffmpeg can't encode AV1 - skipped");
            let _ = std::fs::remove_dir_all(&dir);
            return;
        }
        let mut segs: Vec<_> = std::fs::read_dir(&dir).unwrap().flatten().map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|x| x == "ts")).collect();
        segs.sort();
        assert!(segs.len() >= 3, "{} pieces", segs.len());
        let last = segs.last().unwrap();
        let len = std::fs::metadata(last).unwrap().len();
        std::fs::OpenOptions::new().write(true).open(last).unwrap().set_len(len * 6 / 10).unwrap();
        let list = dir.join("list.txt");
        std::fs::write(&list, super::super::save::concat_list(&segs).body).unwrap();
        let out = dir.join("clip.mp4");
        let ok = Command::new(&ff)
            .args(["-hide_banner", "-loglevel", "error", "-y", "-f", "concat", "-safe", "0", "-i"]).arg(&list)
            .args(["-map", "0:v", "-map", "0:a", "-c:v", "copy", "-c:a", "aac", "-f", "mp4"]).arg(&out)
            .stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok_and(|s| s.success());
        let probe = |what: &str| Command::new(ff.replace("ffmpeg", "ffprobe"))
            .args(["-v", "error", "-select_streams", "v", "-show_entries", what, "-of", "csv=p=0"]).arg(&out).output()
            .map(|o| String::from_utf8_lossy(&o.stdout).to_string());
        let (codec, pts) = (probe("stream=codec_name"), probe("packet=pts_time"));
        let _ = std::fs::remove_dir_all(&dir);
        assert!(ok, "the AV1 pieces didn't join");
        if let (Ok(codec), Ok(pts)) = (codec, pts) {
            assert_eq!(codec.trim(), "av1");
            let mut t: Vec<f64> = pts.lines().filter_map(|l| l.trim().parse().ok()).collect();
            t.sort_by(|a, b| a.partial_cmp(b).unwrap());
            let worst = t.windows(2).map(|w| w[1] - w[0]).fold(0.0, f64::max);
            assert!(worst < 1.5 / 144.0, "a {:.1} ms step at a join", worst * 1000.0);
        }
    }
}

#[cfg_attr(not(windows), allow(dead_code))]
/// Waits until the capture thread wrote its first encoded picture to ffmpeg (true), or until `limit` passed or ffmpeg
/// quit (false).
fn first_picture_within(child: &mut std::process::Child, limit: Duration) -> bool {
    let t = Instant::now();
    loop {
        if crate::recorder::FIRST_PICTURE.lock().map(|p| p.is_some()).unwrap_or(false) {
            return true;
        }
        if t.elapsed() >= limit || !matches!(child.try_wait(), Ok(None)) {
            return false;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}
