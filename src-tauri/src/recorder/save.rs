//! Saving a clip: the last N seconds of the replay buffer's 2 s parts joined into one file (`save_to`, `join`) -
//! the video copied, the 7 sound tracks encoded, an exact concat list with the plain one as a fallback, silence where a
//! part has no sound, and the HEVC tag. Sound track rules: Echo's CLAUDE.md checklist. A child module of recorder.rs:
//! the same `impl Recorder`, and it sees the recorder's private helpers.

use super::*;

/// ffmpeg for saving a clip: since the buffer holds raw audio (9 Nov 2026) a save ENCODES the AAC tracks - a few
/// seconds of full CPU. Below-normal priority on Windows so a game running at the same time never waits for it.
pub(super) fn ffmpeg_save() -> Command {
    #[allow(unused_mut)]
    let mut c = sys_cmd("ffmpeg");
    c.arg("-nostdin");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        c.creation_flags(0x0800_0000 | 0x0000_4000); // CREATE_NO_WINDOW | BELOW_NORMAL_PRIORITY_CLASS
    }
    c
}

/// Video timing of one buffer segment (mpegts), read straight from the file's PES headers (no ffprobe):
/// (first video PTS - first PTS of any stream, video length incl. its last frame), both in seconds, how many bytes
/// ffmpeg has to look at to find the same first PTS (first_look), and how many video frames the piece holds.
/// The concat demuxer otherwise steps from segment to segment by the LONGEST stream (audio runs a few ms
/// past the video), which left a one-frame hole in the video at every 2 s segment join = clips looked choppy.
/// Read one 188-byte packet at a time: a segment whose picture stalled grew to gigabytes of sound alone (19 Dec 2026),
/// and loading that into memory once per save took minutes and gigabytes of RAM.
fn ts_video_timing(path: &std::path::Path) -> Option<(f64, f64, usize, usize)> {
    use std::io::Read;
    let mut f = std::io::BufReader::with_capacity(256 * 1024, std::fs::File::open(path).ok()?);
    let mut pk = [0u8; 188];
    let pts_of = |p: &[u8]| -> u64 {
        (((p[0] as u64 >> 1) & 7) << 30) | ((p[1] as u64) << 22) | (((p[2] as u64) >> 1) << 15) | ((p[3] as u64) << 7) | ((p[4] as u64) >> 1)
    };
    let (mut vmin, mut vmax, mut smin) = (u64::MAX, 0u64, u64::MAX);
    let mut vpts: Vec<u64> = Vec::new();
    // where the second picture starts (the first one is whole by then), and the earliest sound with its place
    let (mut vsecond, mut sound) = (None, (u64::MAX, 0usize));
    let mut i = 0usize; // bytes read so far = where the next packet starts
    let mut first = true;
    while f.read_exact(&mut pk).is_ok() {
        i += 188;
        if first {
            first = false;
            // an AV1 piece is Matroska inside (capture.rs buffer_format): not this reader's
            if pk[0] != 0x47 { return None; }
        }
        if pk[0] != 0x47 || pk[1] & 0x40 == 0 { continue; } // only packets that start a PES
        let afc = (pk[3] >> 4) & 3;
        if afc & 1 == 0 { continue; }
        let mut o = 4;
        if afc & 2 != 0 { o += 1 + pk[4] as usize; }
        if o + 14 > 188 { continue; }
        let p = &pk[o..];
        if p[0] != 0 || p[1] != 0 || p[2] != 1 { continue; }
        let sid = p[3];
        if p[7] & 0x80 == 0 { continue; } // no PTS
        let pts = pts_of(&p[9..14]);
        smin = smin.min(pts);
        if (0xE0..=0xEF).contains(&sid) {
            if vpts.len() == 1 { vsecond = Some(i); }
            vmin = vmin.min(pts); vmax = vmax.max(pts); vpts.push(pts);
        } else if pts < sound.0 {
            sound = (pts, i);
        }
    }
    if vpts.len() < 2 || smin == u64::MAX { return None; }
    vpts.sort_unstable();
    let mut deltas: Vec<u64> = vpts.windows(2).map(|w| w[1] - w[0]).filter(|&x| x > 0).collect();
    if deltas.is_empty() { return None; }
    deltas.sort_unstable();
    let frame = deltas[deltas.len() / 2];
    let look = first_look(vmin, sound, vsecond.unwrap_or(0));
    Some(((vmin - smin) as f64 / 90000.0, (vmax - vmin + frame) as f64 / 90000.0, look, vpts.len()))
}

/// Whether a buffer segment carries any picture: a video PES header (stream id 0xE0..=0xEF) within its first MiB.
/// 19 Dec 2026: when the encoder stopped sending pictures (the zero-copy pipe blocked) ffmpeg kept writing sound into
/// one huge segment with a video stream of width 0 and no picture at all; the segment muxer never rotates without
/// its reference video stream, and every save failed with "[mp4] dimensions not set". Non-TS pieces (AV1 is Matroska)
/// are left to ffmpeg; only a TS segment that really has no video is rejected.
pub(super) fn ts_has_video(path: &std::path::Path) -> bool {
    use std::io::Read;
    let Ok(file) = std::fs::File::open(path) else { return false };
    let mut f = std::io::BufReader::with_capacity(64 * 1024, file);
    let mut pk = [0u8; 188];
    let mut pos = 0usize;
    let mut first = true;
    while pos < 1024 * 1024 && f.read_exact(&mut pk).is_ok() {
        pos += 188;
        if first {
            first = false;
            if pk[0] != 0x47 { return true; } // an AV1 piece (Matroska): not this reader's
        }
        if pk[0] != 0x47 || pk[1] & 0x40 == 0 { continue; }
        let afc = (pk[3] >> 4) & 3;
        if afc & 1 == 0 { continue; }
        let mut o = 4;
        if afc & 2 != 0 { o += 1 + pk[4] as usize; }
        if o + 4 > 188 { continue; }
        let p = &pk[o..];
        if p[0] == 0 && p[1] == 0 && p[2] == 1 && (0xE0..=0xEF).contains(&p[3]) {
            return true;
        }
    }
    false
}

/// ffmpeg's normal look into a piece (bytes). A short one keeps saves fast, see concat_list.
const LOOK: usize = 65536;

/// How far ffmpeg has to look into a piece to start it where ts_video_timing says. It takes the earliest time it has
/// SEEN as the piece's start: with a big first picture, or sound that comes far into the file, the short look missed
/// one of the two and the piece landed up to 85 ms off - an uneven step at every 2 s join (13 Dec 2026, a laptop
/// with built-in Intel graphics: 8 long and 7 short steps in 30 s). Only where picture and sound start at different
/// times; at the same time (1 ms) it doesn't matter which one it saw.
fn first_look(picture: u64, sound: (u64, usize), second_picture: usize) -> usize {
    if sound.0 == u64::MAX || picture.abs_diff(sound.0) < 90 {
        return LOOK;
    }
    second_picture.max(sound.1) + LOOK
}

/// Video length of each AV1 piece. They're Matroska (MPEG-TS can't hold AV1), so ts_video_timing can't read them;
/// ffmpeg keeps a list of every finished piece's cut times next to them (capture.rs), and the cuts are the video's own
/// keyframe times - the same exact joins TS pieces get. Lines are "seg_0003.ts,6.000000,8.000000".
pub(super) const PIECE_LIST: &str = "pieces.csv";

pub(super) fn listed_lengths(dir: &std::path::Path) -> std::collections::HashMap<String, f64> {
    std::fs::read_to_string(dir.join(PIECE_LIST)).unwrap_or_default().lines().filter_map(|l| {
        let mut f = l.trim().split(',');
        let (name, a, b) = (f.next()?, f.next()?.parse::<f64>().ok()?, f.next()?.parse::<f64>().ok()?);
        (b > a).then(|| (name.to_string(), b - a))
    }).collect()
}

/// How many of the newest buffer pieces a save of `seconds` takes, and the time they cover. `ends` = each piece's
/// last write (seconds, oldest first); a piece covers the time since the one before it ended. A piece is one
/// key-frame interval (fps x 2 frames), so it lasts 2 s only while the encoder gets every frame: on a PC whose game
/// kept the graphics card full it got ~47 a second, pieces were 2.5 s, and counting 151 of them made a 5-minute key
/// save 382 s (12 Dec 2026; a 4 Dec log had 522 s). The same time as before (seconds + one piece, the newest runs on
/// past the keypress) at a normal pace. A gap longer than 4 pieces is the PC asleep or the clock changed, not a long
/// piece: it counts as one piece, so a clip after a sleep isn't 2 s long and the clock-jump check still sees the jump.
pub(super) fn pieces_for(ends: &[f64], seconds: u32) -> (usize, f64) {
    let want = seconds as f64 + SEG as f64;
    let mut have = 0.0;
    for i in (1..ends.len()).rev() {
        let gap = ends[i] - ends[i - 1];
        have += if gap > 4.0 * SEG as f64 { SEG as f64 } else { gap.max(0.0) };
        if have >= want {
            return (ends.len() - i, have);
        }
    }
    // the whole buffer; the oldest piece's own start isn't known: one piece
    (ends.len(), if ends.is_empty() { 0.0 } else { have + SEG as f64 })
}

/// Major version of the ffmpeg Echo runs (Windows: the bundled 9.x; Linux AppImage: the system's; Flatpak: 9.0),
/// read once from "ffmpeg -version". Git builds ("N-112345-g…") count as new; unreadable = 0 (old, safe path).
pub(super) fn ffmpeg_major() -> u32 {
    static V: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    *V.get_or_init(|| {
        let out = ffmpeg().arg("-version").stdout(Stdio::piped()).stderr(Stdio::null()).output()
            .map(|o| String::from_utf8_lossy(&o.stdout).lines().next().unwrap_or("").to_string()).unwrap_or_default();
        let v = out.split_whitespace().nth(2).unwrap_or("");
        let major = if v.starts_with("N-") { 99 } else {
            v.trim_start_matches('n').split(|c: char| !c.is_ascii_digit()).next().and_then(|d| d.parse().ok()).unwrap_or(0)
        };
        log_line(&format!("ffmpeg: '{}' -> version {major}{}", out.trim(), if major >= 5 { " (fast saves)" } else { " (saves read every segment fully)" }));
        major
    })
}

/// The concat list for a clip's segments, and the video timing of the pieces when every one was read from its
/// MPEG-TS headers: (frames, summed video seconds). Exact-CFR retiming (exact_cfr_fps) uses the timing.
pub(super) struct ConcatList {
    pub body: String,
    pub ts_video: Option<(u64, f64)>,
}

/// concat list for the segments: with "duration" lines so the VIDEO of each segment joins the next one exactly
/// (falls back to plain "file" lines if a segment can't be read).
pub(super) fn concat_list(segs: &[std::path::PathBuf]) -> ConcatList {
    let listed = segs.first().and_then(|p| p.parent()).map(listed_lengths).unwrap_or_default();
    let read: Vec<Option<(f64, f64, usize, usize)>> = segs.iter().map(|p| ts_video_timing(p)).collect();
    let ts_video = if !segs.is_empty() && read.iter().all(|x| x.is_some()) {
        Some(read.iter().flatten().fold((0u64, 0.0), |(n, s), x| (n + x.3 as u64, s + x.1)))
    } else {
        None
    };
    let t: Vec<Option<(f64, f64, usize, usize)>> = segs.iter().enumerate().map(|(k, p)| read[k].or_else(|| {
        listed.get(p.file_name()?.to_str()?).map(|len| (0.0, *len, LOOK, 0))
    })).collect();
    let all = t.iter().all(|x| x.is_some());
    let mut body = String::new();
    for (k, p) in segs.iter().enumerate() {
        body += &format!("file '{}'\n", p.to_string_lossy().replace('\\', "/").replace('\'', "'\\''"));
        // no stream probing per segment: the stream types are in each segment's header, and probing the raw
        // (s302m) audio of every 2 s segment made a save ~5x slower (9 Nov 2026: 2.0 -> 0.43 s per 24 s of clip).
        // "option" lines need ffmpeg 5+: the Linux AppImage uses the system's ffmpeg (Ubuntu 22.04 = 4.4 would
        // fail every save with them), so only when this PC's ffmpeg is new enough
        // skip_estimate_duration_from_pts: ffmpeg otherwise reads the END of each segment to guess its length, and a
        // frame from there could come out first on the real read. Every later frame of that segment then got squashed
        // behind it = a ~1.9 s freeze at some joins, in 120/144 fps clips (24 Nov 2026). The "duration" lines cover it.
        if ffmpeg_major() >= 5 {
            let look = t[k].map_or(LOOK, |x| x.2);
            body += &format!("option analyzeduration 0\noption probesize {look}\noption skip_estimate_duration_from_pts 1\n");
        }
        if let (true, Some((lead, vdur, _, _)), Some((next_lead, ..))) = (all, t[k], t.get(k + 1).copied().flatten()) {
            // next segment's video must start right where this one's video ends
            let dur = vdur + lead - next_lead;
            if dur > 0.0 { body += &format!("duration {dur:.6}\n"); }
        }
    }
    ConcatList { body, ts_video }
}

/// Exact-CFR retime: whether the saved video's timestamps can be rewritten so picture k lands at exactly k/fps
/// from the start. Only when every piece's TS timing was read and the summed video length is within
/// `1 + 0.01 × piece` frame of the frames it holds at `fps`: that is capture timestamp jitter (real 60 fps clips
/// carry ±1 ms steps and average 59.998-60.002), not a slower real frame rate (full-monitor capture at ~59.8, a
/// busy GPU at 35-50) - retiming those would speed the picture up against the sound. Needs ffmpeg 5+ (setts with
/// STARTPTS).
fn exact_cfr_fps(frames: u64, secs: f64, fps: u32, pieces: usize, ffmpeg_ok: bool) -> Option<u32> {
    if !ffmpeg_ok || fps == 0 || frames < 2 || !secs.is_finite() || secs <= 0.0 {
        return None;
    }
    ((secs * fps as f64 - frames as f64).abs() <= 1.0 + 0.01 * pieces as f64).then_some(fps)
}

/// setts expression: picture N at exactly N/fps from the stream's first PTS (STARTPTS keeps any initial offset).
fn setts_cfr(fps: u32) -> String {
    format!("setts=pts=STARTPTS+N/({fps}*TB):dts=STARTPTS+N/({fps}*TB)")
}

/// The fallback list (24 Nov 2026): only "file" lines - no option lines, no exact joins. Works with any ffmpeg.
/// "+faststart" (the file's index at the front, so a browser starts playing before it has all of it) makes ffmpeg write
/// the whole file a SECOND time. 7 Dec 2026: an hour-long recording took many minutes to show up; anything over
/// 10 minutes keeps the index at the end - players on the PC don't mind, and share links use their own copy.
fn faststart(pieces: usize) -> bool {
    pieces as u64 * SEG as u64 <= 600
}

/// ffmpeg's `-progress` lines: "out_time_us=12345678" (also "out_time_ms", which is microseconds too) -> seconds
fn progress_secs(line: &str) -> Option<f64> {
    let v = line.strip_prefix("out_time_us=").or_else(|| line.strip_prefix("out_time_ms="))?;
    v.trim().parse::<f64>().ok().filter(|x| *x >= 0.0).map(|x| x / 1e6)
}

/// runs the save's ffmpeg like `output()`; with `progress` it also reads ffmpeg's progress lines while it works
pub(super) fn run_reporting(mut c: Command, progress: Option<&dyn Fn(f64)>) -> std::io::Result<std::process::Output> {
    let Some(on) = progress else {
        return c.stdout(Stdio::null()).stderr(Stdio::piped()).output();
    };
    let mut child = c.args(["-progress", "pipe:1", "-nostats"]).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn()?;
    // stderr in its own thread: a full pipe would stop ffmpeg
    let err = child.stderr.take().map(|mut e| std::thread::spawn(move || { let mut b = vec![]; let _ = std::io::Read::read_to_end(&mut e, &mut b); b }));
    if let Some(o) = child.stdout.take() {
        for line in std::io::BufRead::lines(std::io::BufReader::new(o)).map_while(Result::ok) {
            if let Some(t) = progress_secs(&line) {
                on(t);
            }
        }
    }
    let status = child.wait()?;
    let stderr = err.and_then(|h| h.join().ok()).unwrap_or_default();
    Ok(std::process::Output { status, stdout: vec![], stderr })
}

fn concat_list_plain(segs: &[std::path::PathBuf]) -> String {
    segs.iter().map(|p| format!("file '{}'\n", p.to_string_lossy().replace('\\', "/").replace('\'', "'\\''"))).collect()
}

impl Recorder {
    /// Save the last `seconds` (default: first hotkey's length).
    pub fn save(&self, seconds: Option<u32>) -> Result<String, String> {
        self.save_to(seconds, None)
    }

    /// Where a clip saved now goes, for the library's "Saving clip…" card (only shown in the folder it lands in):
    /// the clip's folder, else its game name (name_by_game), else "" (no folder / game). Same rules as save_to.
    pub fn save_target(&self, seconds: u32) -> String {
        let cfg = self.settings();
        let game = detect_game().or_else(|| {
            self.last_game.lock().unwrap().as_ref()
                .filter(|(_, t)| t.elapsed().as_secs() <= seconds as u64 + 30)
                .map(|(g, _)| g.clone())
        });
        let folder = game.as_ref().map(|g| cfg.game_folder(g)).filter(|g| !g.is_empty() && cfg.game_folders && cfg.game_rule(g).folder && !RESERVED_DIRS.iter().any(|r| r.eq_ignore_ascii_case(g)));
        match folder {
            Some(f) => f.trim_end_matches('.').to_string(),
            None => if cfg.name_by_game { game.unwrap_or_default() } else { String::new() },
        }
    }

    /// `to`: write the clip there instead of the library (self-test); no thumbnail / storage check then.
    pub(super) fn save_to(&self, seconds: Option<u32>, to: Option<PathBuf>) -> Result<String, String> {
        let cfg = self.settings();
        let seconds = seconds.unwrap_or_else(|| cfg.hotkeys.first().map(|h| h.seconds).unwrap_or(30));
        let _counted = Saving::new(); // waiting for the lock counts too: the key was pressed
        let _one_at_a_time = self.save_lock.lock().unwrap_or_else(|e| e.into_inner());
        let t0 = Instant::now();
        let list = || -> Result<Vec<(SystemTime, PathBuf)>, String> {
            // 8 Dec 2026: no buffer folder at all = the recorder never started (a full /tmp on a Bazzite PC): say the
            // buffer is empty, not "No such file or directory (os error 2)"
            let dir = match fs::read_dir(&self.buf_dir) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
                r => r.map_err(err)?,
            };
            let mut v: Vec<(SystemTime, PathBuf)> = dir
                .filter_map(|e| e.ok().map(|e| e.path()))
                .filter(|p| p.extension().map_or(false, |x| x == "ts"))
                .filter_map(|p| modified(&p).map(|t| (t, p)))
                .collect();
            v.sort();
            Ok(v)
        };
        let mut segs = list()?;
        if segs.is_empty() {
            // 17 Nov 2026: in the Flatpak the usual cause is the screen-share dialog, often hidden behind Echo
            #[cfg(target_os = "linux")]
            if crate::linuxutil::in_flatpak() {
                return Err("Buffer is empty - recording hasn't started. Look for the \"share your screen\" dialog (it can be behind Echo's window), pick a screen and press Share.".into());
            }
            return Err("Buffer is empty - recording isn't running. Check the ffmpeg log.".into());
        }
        // The newest segment is still being written (ffmpeg holds back its last second or so).
        // Wait until ffmpeg moves on to the next file, so the clip reaches the moment of the keypress.
        let live = segs.last().unwrap().1.clone();
        if self.is_recording() {
            let wait = Instant::now();
            while wait.elapsed() < Duration::from_millis(SEG as u64 * 1000 * 2 + 1500) {
                std::thread::sleep(Duration::from_millis(100));
                let now = list()?;
                if now.last().map_or(false, |(_, p)| *p != live) {
                    segs = now;
                    // keep everything up to (and including) the segment that was live at the keypress
                    if let Some(i) = segs.iter().position(|(_, p)| *p == live) {
                        segs.truncate(i + 1);
                    }
                    break;
                }
            }
        }
        // 19 Dec 2026: a segment with no picture at all (ffmpeg kept writing sound while the video pipe was stuck)
        // can't be saved - "[mp4] dimensions not set" - and it made every save fail. Keep only pieces with picture;
        // none = the recorder is stuck with no picture, restart it now instead of letting the saves pile up.
        let before = segs.len();
        segs.retain(|(_, p)| ts_has_video(p));
        if segs.len() < before {
            log_line(&format!("save: {} of {before} buffer segment(s) have no picture - left out", before - segs.len()));
        }
        if segs.is_empty() {
            log_line("save: no picture in the replay buffer - the recorder is stuck, restarting it");
            RESTART_REC.store(true, Ordering::Relaxed);
            return Err("The recorder had no picture to save - it is restarting now. Try again in a few seconds".into());
        }
        let ends: Vec<f64> = segs.iter().map(|(t, _)| t.duration_since(SystemTime::UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64())).collect();
        let (need, covered) = pieces_for(&ends, seconds);
        let start = segs.len().saturating_sub(need);

        fs::create_dir_all(&cfg.clips_dir).map_err(|e| format!("The clips folder {} isn't there - is its drive connected? ({e})", cfg.clips_dir))?;
        // game in front now, else the last game seen during this clip
        let game = detect_game().or_else(|| {
            self.last_game.lock().unwrap().as_ref()
                .filter(|(_, t)| t.elapsed().as_secs() <= seconds as u64 + 30)
                .map(|(g, _)| g.clone())
        });
        let prefix = if cfg.name_by_game { game.clone() } else { None }.unwrap_or_else(|| "Clip".into());
        // " (Echo)" only in the file name (Discord shows it when the file is pasted); the library hides it
        let name = format!("{prefix} {}", chrono::Local::now().format("%Y-%m-%d %H-%M-%S (Echo).mp4"));
        let dir = match game.map(|g| cfg.game_folder(&g)).filter(|g| !g.is_empty() && cfg.game_folders && cfg.game_rule(g).folder && !RESERVED_DIRS.iter().any(|r| r.eq_ignore_ascii_case(g))) {
            Some(g) => PathBuf::from(&cfg.clips_dir).join(g.trim_end_matches('.')),
            None => PathBuf::from(&cfg.clips_dir),
        };
        fs::create_dir_all(&dir).map_err(err)?;
        let test = to.is_some();
        // a clip with this name already there (two saves in one second, the autumn clock change) gets " (2)": the
        // rename below replaced it without a word (15 Dec 2026)
        let out = to.unwrap_or_else(|| free_name(dir.join(name)));
        // write next to it under a temp name: the library never shows a half-written (black) clip
        let fin = out.clone();
        let out = out.with_extension("saving.tmp");
        // Try with the newest (still-being-written) segment; if that breaks the join, drop it.
        // Still failing: drop the oldest segments one by one (up to 3 = 6 s) - a broken oldest segment
        // (e.g. half overwritten by the buffer wrap) shouldn't lose the whole clip. (An audio track without
        // any data is handled inside join() with a silent track.)
        let mut ok = false;
        'tries: for skip in 0..=3usize {
            for end in [segs.len(), segs.len().saturating_sub(1)] {
                if end <= start + skip {
                    break 'tries;
                }
                let joined = self.join(&segs[start + skip..end], &out);
                if joined.is_err() {
                    let _ = fs::remove_file(&out); // a half-written clip would keep its disk space for hours
                }
                if joined? {
                    if skip > 0 {
                        log_line(&format!("save: worked without the oldest {skip} segment(s)"));
                    }
                    ok = true;
                    break 'tries;
                }
            }
        }
        if !ok {
            let _ = fs::remove_file(&out);
            #[cfg(windows)]
            let blocked = crate::winutil::controlled_folder_access();
            #[cfg(not(windows))]
            let blocked = false;
            return Err(join_failed(blocked));
        }
        // Windows: an antivirus or indexer may hold the new file a moment - a plain rename failed and the finished
        // clip was swept away an hour later as a leftover (15 Dec 2026)
        super::rename_patient(&out, &fin)?;
        let out = fin.to_string_lossy().to_string();
        log_line(&format!("save: {seconds}s -> {out} in {:.1}s", t0.elapsed().as_secs_f32()));
        if test {
            return Ok(out);
        }
        if let Some(t) = crate::framesteps::clip_timing(ffmpeg(), Path::new(&out), 30) {
            log_line(&format!("save: frames {t}"));
        }
        if let Ok(t) = self.thumb(&out) {
            // a clip far longer than the time its pieces cover = audio and video timestamps split apart: restart for
            // the next one
            if t.duration > covered.max(seconds as f64) + 60.0 {
                log_line(&format!("save: clip is {:.0} s long, wanted {seconds} s - timestamps broke, restarting the recorder", t.duration));
                RESTART_REC.store(true, Ordering::Relaxed);
            }
        }
        self.enforce_storage(&cfg);
        Ok(out)
    }

    /// HEVC clips get the "hvc1" tag (plays on Apple / in browsers). Not when the software fallback recorded H.264 anyway.
    /// a clip is being saved now (Quit and Restart wait for it: rec_core.rs after_saves)
    pub fn saving(&self) -> bool {
        SAVES.load(Ordering::SeqCst) > 0
    }

    pub(super) fn hevc_tag(&self) -> bool {
        self.settings().codec == "hevc" && self.mode.lock().map_or(true, |m| m.as_str() != SOFTWARE_MODE)
    }

    pub(super) fn join(&self, segs: &[(SystemTime, PathBuf)], out: &PathBuf) -> Result<bool, String> {
        self.join_with(segs, out, None)
    }

    /// `join` that also says how far it is (seconds of the output written so far) - the long recording's card.
    pub(super) fn join_with(&self, segs: &[(SystemTime, PathBuf)], out: &PathBuf, progress: Option<&dyn Fn(f64)>) -> Result<bool, String> {
        self.join_tagged(segs, out, progress, None)
    }

    /// `join_with`; `hevc` = the pieces' own codec (a Record: see recfeed.rs piece_is_hevc), None = from the settings
    pub(super) fn join_tagged(&self, segs: &[(SystemTime, PathBuf)], out: &PathBuf, progress: Option<&dyn Fn(f64)>, hevc: Option<bool>) -> Result<bool, String> {
        let hevc = hevc.unwrap_or_else(|| self.hevc_tag());
        let list = self.buf_dir.join(format!("list_{}_{}.txt", std::process::id(), JOIN_N.fetch_add(1, Ordering::Relaxed)));
        let _gone = JoinList(list.clone());
        let paths: Vec<PathBuf> = segs.iter().map(|(_, p)| p.clone()).collect();
        let ConcatList { body, ts_video } = concat_list(&paths);
        fs::write(&list, &body).map_err(err)?;
        let cfg = self.settings();
        let fps = cfg.fps.max(1);
        let cfr = ts_video.and_then(|(frames, secs)| exact_cfr_fps(frames, secs, fps, paths.len(), ffmpeg_major() >= 5));
        // video copied, the buffer's raw audio (s302m) encoded to AAC here - the same tracks clips always had.
        // 18 Nov 2026: apps that play to another output device than the recorded one (off_device_tracks) are mixed
        // into the mix track here, for the whole clip - the audio gets encoded here anyway, so it costs next to nothing
        let off: Vec<u32> = if cfg.app_tracks { off_device_tracks() } else { vec![] };
        // the tracks' names (Mix, Desktop, Mic, ...) with the apps heard in these pieces - editors and Echo's editor show them
        let (t0, t1) = (paths.first().and_then(|p| modified(p)), paths.last().and_then(|p| modified(p)));
        let named: Vec<String> = track_tags(if cfg.app_tracks { 7 } else { 3 }, |k| match (t0, t1) {
            (Some(a), Some(b)) if k > 0 => heard_names(k, unix_secs(a).saturating_sub(SEG as u64), unix_secs(b)),
            _ => vec![],
        });
        let run = |off: &[u32], named: &[String], retime: Option<u32>| {
            let mut c = ffmpeg_save();
            c.args(["-hide_banner", "-loglevel", "error", "-y", "-f", "concat", "-safe", "0", "-i"]).arg(&list);
            if off.is_empty() {
                c.args(["-map", "0:v", "-map", "0:a"]);
            } else {
                let ins: String = off.iter().map(|t| format!("[0:a:{t}]")).collect();
                c.args(["-filter_complex".to_string(), format!("[0:a:0]{ins}amix=inputs={}:normalize=0:duration=first[mix]", off.len() + 1)]);
                c.args(["-map", "0:v", "-map", "[mix]"]);
                for t in 1..7 {
                    c.args(["-map".to_string(), format!("0:a:{t}")]);
                }
            }
            c.args(["-c:v", "copy", "-c:a", "aac", "-b:a", "160k", "-ac", "2"])
                .args(if faststart(segs.len()) { &["-movflags", "+faststart"][..] } else { &[][..] })
                .args(if hevc { &["-tag:v", "hvc1"][..] } else { &[][..] })
                .args(named);
            if let Some(fps) = retime {
                let setts = setts_cfr(fps);
                c.args(["-bsf:v", setts.as_str(), "-video_track_timescale", "90000"]);
            }
            c.args(["-f", "mp4"]).arg(out);
            run_reporting(c, progress)
        };
        let mut used_cfr = false;
        let mut status = run(&off, &named, cfr).map_err(err)?;
        if status.status.success() { used_cfr = cfr.is_some(); }
        if !off.is_empty() {
            if status.status.success() {
                let names: Vec<&str> = off.iter().map(|&t| APP_TRACKS[(t - 3) as usize]).collect();
                log_line(&format!("save: {} plays to another output device - mixed into the clip's main track", names.join(", ")));
            } else {
                log_line(&format!("save: mixing the other-device app tracks in failed ({}) - saved without", String::from_utf8_lossy(&status.stderr).trim().lines().next().unwrap_or("")));
                status = run(&[], &[], cfr).map_err(err)?;
                if status.status.success() { used_cfr = cfr.is_some(); }
            }
        }
        let msg = String::from_utf8_lossy(&status.stderr);
        if !msg.trim().is_empty() {
            log_line(&format!("save: ffmpeg: {}", msg.trim().lines().take(5).collect::<Vec<_>>().join(" | ")));
        }
        let mut ok = status.status.success();
        // An audio track with NO packets in these segments has no sample rate, and the mp4 can't be written
        // at all ("sample rate not set", seen in a self-test on 2 Nov). Put a silent track in its place so the
        // clip still saves with all its tracks, and log which track was empty.
        if !ok && msg.contains("sample rate not set") {
            ok = self.join_with_silence(&list, segs.len(), out, hevc, cfr).unwrap_or(false);
            if ok { used_cfr = cfr.is_some(); }
        }
        // 24 Nov 2026: the list's newer lines ("option ..." for ffmpeg 5+,
        // exact "duration" joins) are what keep 120/144 fps clips from freezing at joins - but an ffmpeg that chokes on
        // them must never cost the clip. Still failing = once more with only "file" lines (how every save worked before
        // 2.0.6) and nothing mixed in: a clip that may stutter at a join beats no clip.
        // "dimensions not set": the pieces have no usable picture (0x0 video stream) - a plain list can't help
        let plain = concat_list_plain(&paths);
        if !ok && plain != body && !msg.contains("dimensions not set") && fs::write(&list, &plain).is_ok() {
            let st = run(&[], &[], None).map_err(err)?;
            let m2 = String::from_utf8_lossy(&st.stderr).to_string();
            ok = st.status.success();
            used_cfr = false;
            if !ok && m2.contains("sample rate not set") {
                ok = self.join_with_silence(&list, segs.len(), out, hevc, None).unwrap_or(false);
            }
            log_line(&format!("save: failed with the exact joins - plain list {} ({})", if ok { "worked" } else { "failed too" },
                m2.trim().lines().next().unwrap_or("no error text")));
        }
        if used_cfr {
            if let Some((frames, secs)) = ts_video {
                log_line(&format!("save: video retimed to exact {fps} fps ({} frames, measured {:.4} fps)", frames, frames as f64 / secs));
            }
        }
        let _ = fs::remove_file(&list);
        Ok(ok)
    }

    fn join_with_silence(&self, list: &PathBuf, n_segs: usize, out: &PathBuf, hevc: bool, retime: Option<u32>) -> Result<bool, String> {
        let probe = hidden("ffprobe")
            .args(["-v", "error", "-f", "concat", "-safe", "0", "-i"]).arg(list)
            .args(["-select_streams", "a", "-count_packets", "-show_entries", "stream=nb_read_packets", "-of", "csv=p=0"])
            .output().map_err(err)?;
        let counts: Vec<u64> = String::from_utf8_lossy(&probe.stdout).lines()
            .map(|l| l.trim().parse().unwrap_or(0)).collect();
        if counts.is_empty() || !counts.iter().any(|&c| c == 0) {
            return Ok(false);
        }
        let names = ["mix", "desktop", "mic", "game", "Discord", "browsers", "music"];
        let empty: Vec<String> = counts.iter().enumerate().filter(|(_, c)| **c == 0)
            .map(|(i, _)| names.get(i).map(|n| n.to_string()).unwrap_or_else(|| format!("#{i}"))).collect();
        log_line(&format!("save: audio track(s) {} had no sound data at all - saved with silence there", empty.join(", ")));
        // long enough for any pieces (-shortest ends it with the video): pieces can be 2.5 s on a busy GPU, and n * 2 s + 4
        // cut a 5-minute clip's last ~56 s - the moment before the key press (16 Dec 2026)
        let secs = (n_segs as u32 * SEG * 3 + 60).to_string();
        let mut cmd = ffmpeg_save();
        cmd.args(["-hide_banner", "-loglevel", "error", "-y", "-f", "concat", "-safe", "0", "-i"]).arg(list)
            .args(["-f", "lavfi", "-t", &secs, "-i", "anullsrc=r=48000:cl=stereo", "-map", "0:v"]);
        for (i, &c) in counts.iter().enumerate() {
            if c == 0 { cmd.args(["-map", "1:a"]); } else { cmd.args(["-map".to_string(), format!("0:a:{i}")]); }
        }
        // raw buffer audio -> AAC (see join); the silent stand-in tracks small
        cmd.args(["-c:v", "copy", "-c:a", "aac", "-b:a", "160k", "-ac", "2"]);
        if let Some(fps) = retime {
            let setts = setts_cfr(fps);
            cmd.args(["-bsf:v", setts.as_str(), "-video_track_timescale", "90000"]);
        }
        for (i, &c) in counts.iter().enumerate() {
            if c == 0 { cmd.args([format!("-b:a:{i}"), "32k".into()]); }
        }
        cmd.args(["-shortest", "-movflags", "+faststart"])
            .args(if hevc { &["-tag:v", "hvc1"][..] } else { &[][..] })
            .args(["-f", "mp4"]).arg(out)
            .stdout(Stdio::null()).stderr(Stdio::piped());
        let o = cmd.output().map_err(err)?;
        let m = String::from_utf8_lossy(&o.stderr);
        if !m.trim().is_empty() {
            log_line(&format!("save: ffmpeg (with silence): {}", m.trim().lines().take(3).collect::<Vec<_>>().join(" | ")));
        }
        Ok(o.status.success())
    }
}

#[cfg(test)]
mod pieces_tests {
    use super::pieces_for;

    /// piece end times, oldest first, `step` seconds apart
    fn ends(n: usize, step: f64) -> Vec<f64> {
        (0..n).map(|i| 1000.0 + i as f64 * step).collect()
    }

    #[test]
    fn a_normal_pace_takes_what_it_always_took() {
        // 300 s key: seconds / 2 + 1 = 151 pieces, as before
        assert_eq!(pieces_for(&ends(400, 2.0), 300).0, 151);
        assert_eq!(pieces_for(&ends(400, 2.0), 30).0, 16);
    }

    #[test]
    fn a_slow_feed_takes_fewer_longer_pieces() {
        // ~47 frames a second at 60 fps: 2.55 s pieces; 151 of them made a 382 s clip
        let (n, covered) = pieces_for(&ends(400, 2.55), 300);
        assert_eq!(n, 119);
        assert!((300.0..310.0).contains(&covered), "{covered}");
    }

    #[test]
    fn a_sleep_counts_as_one_piece() {
        // an hour asleep between two pieces: still about 300 s of pieces, and the jump is left for the clock check
        let mut e = ends(300, 2.0);
        for x in e.iter_mut().skip(250) {
            *x += 3600.0;
        }
        let (n, covered) = pieces_for(&e, 300);
        assert_eq!(n, 151);
        assert!(covered < 310.0, "{covered}");
    }

    #[test]
    fn a_short_buffer_gives_all_it_has() {
        assert_eq!(pieces_for(&ends(20, 2.0), 300), (20, 40.0));
        assert_eq!(pieces_for(&[], 300), (0, 0.0));
    }
}

#[cfg(test)]
mod progress_tests {
    use super::*;

    #[test]
    fn progress_lines_are_read_in_seconds() {
        assert_eq!(progress_secs("out_time_us=62500000"), Some(62.5));
        assert_eq!(progress_secs("out_time_ms=1000000"), Some(1.0));
        assert_eq!(progress_secs("out_time=00:01:02.500000"), None);
        assert_eq!(progress_secs("out_time_us=N/A"), None);
        assert_eq!(progress_secs("progress=continue"), None);
    }

    #[test]
    fn real_ffmpeg_reports_its_progress_while_it_works() {
        let ff = std::env::var("ECHO_TEST_FFMPEG").unwrap_or_else(|_| "ffmpeg".into());
        if Command::new(&ff).arg("-version").stdout(Stdio::null()).stderr(Stdio::null()).status().map(|s| !s.success()).unwrap_or(true) {
            eprintln!("no ffmpeg here - skipped");
            return;
        }
        let out = std::env::temp_dir().join(format!("echo-progress-{}.mp4", std::process::id()));
        let mut c = Command::new(&ff);
        c.args(["-hide_banner", "-loglevel", "error", "-y", "-f", "lavfi", "-i", "testsrc=s=160x120:r=30:d=6", "-f", "lavfi", "-i",
            "sine=f=440:d=6:r=48000", "-c:v", "libx264", "-c:a", "aac", "-f", "mp4"]).arg(&out);
        let seen = std::sync::Mutex::new(vec![]);
        let r = run_reporting(c, Some(&|t| seen.lock().unwrap().push(t))).unwrap();
        let _ = fs::remove_file(&out);
        assert!(r.status.success(), "{}", String::from_utf8_lossy(&r.stderr));
        let v = seen.into_inner().unwrap();
        assert!(!v.is_empty(), "no progress lines");
        assert!(v.windows(2).all(|w| w[1] >= w[0]), "goes forward: {v:?}");
        assert!((v.last().copied().unwrap_or(0.0) - 6.0).abs() < 0.5, "ends at the file's length: {v:?}");
    }

    #[test]
    fn only_long_files_skip_the_second_write() {
        assert!(faststart(30)); // a 1 min clip
        assert!(faststart(300)); // 10 min
        assert!(!faststart(301));
        assert!(!faststart(1800)); // an hour
    }
}

#[cfg(test)]
mod save_list_tests {
    use super::*;

    /// 24 Nov 2026 ("ensure it works no matter what"): a save that fails with the exact-joins list is tried again with
    /// the plain one. Real ffmpeg (skipped without one): three 2 s buffer-like segments (H.264 + s302m audio in TS)
    /// saved with the full list, the plain list, and a list with a broken line - the plain list must always save.
    #[test]
    fn plain_list_saves_when_the_exact_one_cannot() {
        let ff = std::env::var("ECHO_TEST_FFMPEG").unwrap_or_else(|_| "ffmpeg".into());
        if Command::new(&ff).arg("-version").stdout(Stdio::null()).stderr(Stdio::null()).status().map(|s| !s.success()).unwrap_or(true) {
            eprintln!("no ffmpeg here - skipped");
            return;
        }
        let dir = std::env::temp_dir().join(format!("echo-save-list-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let mut segs = vec![];
        for i in 0..3 {
            let p = dir.join(format!("seg_{i}.ts"));
            let ok = Command::new(&ff)
                .args(["-hide_banner", "-loglevel", "error", "-y", "-f", "lavfi", "-i", "testsrc=s=320x240:r=120:d=2",
                    "-f", "lavfi", "-i", "sine=f=440:d=2:r=48000", "-c:v", "libx264", "-g", "240", "-c:a", "s302m", "-strict", "-2", "-ac", "2",
                    "-output_ts_offset", &format!("{}", i * 2), "-f", "mpegts"])
                .arg(&p).output();
            let ok = match &ok { Ok(o) if o.status.success() => true, Ok(o) => { eprintln!("{}", String::from_utf8_lossy(&o.stderr)); false } Err(e) => { eprintln!("{e}"); false } };
            if !ok {
                eprintln!("this ffmpeg can't make test segments - skipped");
                return;
            }
            segs.push(p);
        }
        let save = |list: &str, name: &str| {
            let l = dir.join(format!("{name}.txt"));
            fs::write(&l, list).unwrap();
            let out = dir.join(format!("{name}.mp4"));
            let st = Command::new(&ff).args(["-hide_banner", "-loglevel", "error", "-y", "-f", "concat", "-safe", "0", "-i"]).arg(&l)
                .args(["-map", "0:v", "-map", "0:a", "-c:v", "copy", "-c:a", "aac", "-b:a", "160k", "-ac", "2", "-f", "mp4"]).arg(&out)
                .output().unwrap();
            (st.status.success() && fs::metadata(&out).map(|m| m.len() > 1000).unwrap_or(false), String::from_utf8_lossy(&st.stderr).to_string())
        };
        let plain = concat_list_plain(&segs);
        assert!(plain.lines().all(|l| l.starts_with("file '")), "{plain}");
        assert!(save(&plain, "plain").0, "the plain list must save with any ffmpeg");
        let full = concat_list(&segs).body;
        let (ok_full, e_full) = save(&full, "full");
        eprintln!("exact list: {} {}", if ok_full { "saved" } else { "FAILED" }, e_full.trim());
        // a line this ffmpeg can't take: the first try may fail, the plain list is what join() then uses
        let broken = full.replacen("file '", "option no_such_option_here 1\nfile '", 1).replace("duration ", "duraton ");
        let (ok_broken, e_broken) = save(&broken, "broken");
        eprintln!("broken list: {} {}", if ok_broken { "saved anyway" } else { "failed (plain list takes over)" }, e_broken.trim().lines().next().unwrap_or(""));
        let _ = fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod join_step_tests {
    use super::*;

    #[test]
    fn the_look_grows_only_when_picture_and_sound_start_apart() {
        assert_eq!(first_look(9000, (9000, 300_000), 250_000), LOOK); // together: the fast one
        assert_eq!(first_look(9000, (9060, 300_000), 250_000), LOOK); // under 1 ms
        assert_eq!(first_look(9000, (u64::MAX, 0), 250_000), LOOK); // no sound at all
        assert_eq!(first_look(9000, (6600, 300_000), 250_000), 300_000 + LOOK); // sound first, far into the file
        assert_eq!(first_look(9000, (9960, 157_000), 304_000), 304_000 + LOOK); // a big first picture
    }

    /// Real ffmpeg (skipped without one): 20 s cut into 2 s pieces the way the recorder does, joined with concat_list.
    /// Every frame has to come one step after the one before, with the picture handed over `ahead` frames early and on time.
    #[test]
    fn frames_stay_even_over_the_joins() {
        let ff = std::env::var("ECHO_TEST_FFMPEG").unwrap_or_else(|_| "ffmpeg".into());
        let run = |args: &str, last: &std::path::Path| Command::new(&ff).args(args.split(' ')).arg(last).output().map(|o| o.status.success()).unwrap_or(false);
        for (fps, rate, ahead) in [(30, "6M", 3), (60, "30M", 0)] {
            let dir = std::env::temp_dir().join(format!("echo-joins-{}-{fps}", std::process::id()));
            let _ = fs::create_dir_all(&dir);
            let made = run(&format!("-hide_banner -loglevel error -y -f lavfi -i testsrc2=s=1280x720:r={fps},noise=alls=20:allf=t \
                -f lavfi -i sine=f=440:r=48000 -t 20 -map 0:v -map 1:a -map 1:a -map 1:a -map 1:a -map 1:a -map 1:a -map 1:a \
                -c:v libx264 -preset ultrafast -threads 2 -b:v {rate} -maxrate {rate} -bufsize 2M -bf 0 -g {} \
                -bsf:v setts=dts=DTS-{ahead}/({fps}*TB) -af asetnsamples=4096 -c:a s302m -strict -2 -ac 2 \
                -f segment -segment_time 2 -reset_timestamps 1 -segment_format mpegts", fps * 2), &dir.join("seg_%04d.ts"));
            let segs: Vec<_> = (1..9).map(|i| dir.join(format!("seg_{i:04}.ts"))).filter(|p| p.exists()).collect();
            if !made || segs.len() < 8 {
                eprintln!("no ffmpeg here that can make the pieces - skipped");
                let _ = fs::remove_dir_all(&dir);
                return;
            }
            let (list, out) = (dir.join("list.txt"), dir.join("out.mp4"));
            fs::write(&list, concat_list(&segs).body).unwrap();
            let ok = Command::new(&ff).args(["-hide_banner", "-loglevel", "error", "-y", "-f", "concat", "-safe", "0", "-i"]).arg(&list)
                .args(["-map", "0", "-c:v", "copy", "-c:a", "aac"]).arg(&out).output().unwrap();
            assert!(ok.status.success(), "{}", String::from_utf8_lossy(&ok.stderr));
            let steps = crate::framesteps::clip_timing(Command::new(&ff), &out, 30).unwrap();
            let _ = fs::remove_dir_all(&dir);
            assert!(steps.contains(" 0 long steps, 0 short"), "{fps} fps, {ahead} ahead: {steps}");
        }
    }
}

#[cfg(test)]
mod picture_piece_tests {
    use super::{ts_has_video, ts_video_timing, LOOK};

    /// One 188-byte MPEG-TS packet starting a PES with stream id `sid` and PTS `pts` (90 kHz).
    fn ts_pes(sid: u8, pts: u64) -> [u8; 188] {
        let mut p = [0xFFu8; 188];
        p[0] = 0x47;
        p[1] = 0x40; // payload unit start = a PES starts here
        p[3] = 0x10; // payload only
        let o = 4;
        p[o] = 0; p[o + 1] = 0; p[o + 2] = 1; p[o + 3] = sid;
        p[o + 6] = 0x80; // '10' marker
        p[o + 7] = 0x80; // PTS present
        p[o + 8] = 5;    // PES header data length
        p[o + 9] = 0x20 | ((((pts >> 30) & 7) as u8) << 1) | 1;
        p[o + 10] = ((pts >> 22) & 0xFF) as u8;
        p[o + 11] = ((((pts >> 15) & 0x7F) as u8) << 1) | 1;
        p[o + 12] = ((pts >> 7) & 0xFF) as u8;
        p[o + 13] = (((pts & 0x7F) as u8) << 1) | 1;
        p
    }

    fn temp_file(name: &str, data: &[u8]) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("echo-picture-{}-{name}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let p = dir.join("piece.ts");
        std::fs::write(&p, data).unwrap();
        p
    }

    #[test]
    fn only_a_ts_piece_with_a_video_pes_has_picture() {
        // sound only: the stuck recorder's segment (s302m = 0xBD), no video PES at all
        let mut sound = Vec::new();
        for k in 0..5u64 { sound.extend_from_slice(&ts_pes(0xBD, 9000 + k * 1920)); }
        let sound = temp_file("sound", &sound);
        assert!(!ts_has_video(&sound), "an audio-only piece must be left out");
        assert_eq!(ts_video_timing(&sound), None);
        // a video PES (0xE0) between the sound packets
        let mut mixed = Vec::new();
        mixed.extend_from_slice(&ts_pes(0xBD, 9000));
        mixed.extend_from_slice(&ts_pes(0xE0, 18000));
        let mixed = temp_file("mixed", &mixed);
        assert!(ts_has_video(&mixed));
        assert!(ts_video_timing(&mixed).is_none(), "one frame is not enough timing");
        // empty, and a non-TS piece (AV1 is Matroska inside) left to ffmpeg
        let empty = temp_file("empty", &[]);
        assert!(!ts_has_video(&empty));
        let mut mkv = vec![0u8; 376];
        mkv[0..4].copy_from_slice(&[0x1A, 0x45, 0xDF, 0xA3]);
        let mkv = temp_file("mkv", &mkv);
        assert!(ts_has_video(&mkv));
        assert_eq!(ts_video_timing(&mkv), None);
        for p in [sound, mixed, empty, mkv] {
            if let Some(dir) = p.parent() { let _ = std::fs::remove_dir_all(dir); }
        }
    }

    #[test]
    fn video_timing_is_read_packet_by_packet() {
        // sound at 0.1 s, then three pictures 1/60 s apart (0.2, 0.2167, 0.2333 s)
        let mut d = Vec::new();
        d.extend_from_slice(&ts_pes(0xBD, 9000));
        for pts in [18000u64, 19500, 21000] { d.extend_from_slice(&ts_pes(0xE0, pts)); }
        let p = temp_file("timing", &d);
        let (lead, vdur, look, frames) = ts_video_timing(&p).expect("timing");
        assert!((lead - 0.1).abs() < 1e-9, "{lead}");
        assert!((vdur - 0.05).abs() < 1e-9, "{vdur}");
        // the second picture starts after packet 3 (3 * 188); the sound's first packet is packet 1 (188)
        assert_eq!(look, 3 * 188 + LOOK);
        assert_eq!(frames, 3);
        if let Some(dir) = p.parent() { let _ = std::fs::remove_dir_all(dir); }
        // the same timing far into a piece (past the reader's buffer): offsets must still be the file's byte offsets
        let mut d = Vec::new();
        for _ in 0..2000 { d.extend_from_slice(&ts_pes(0xBD, 9000)); }
        for pts in [18000u64, 19500, 21000] { d.extend_from_slice(&ts_pes(0xE0, pts)); }
        let p = temp_file("timing-long", &d);
        let (lead, vdur, look, frames) = ts_video_timing(&p).expect("timing");
        assert!((lead - 0.1).abs() < 1e-9, "{lead}");
        assert!((vdur - 0.05).abs() < 1e-9, "{vdur}");
        assert_eq!(look, 2002 * 188 + LOOK);
        assert_eq!(frames, 3);
        if let Some(dir) = p.parent() { let _ = std::fs::remove_dir_all(dir); }
    }
}

#[cfg(test)]
mod exact_cfr_tests {
    use super::*;

    #[test]
    fn only_jitter_level_rates_get_retimed() {
        // real Echo clips of 32-34 s: 1920 frames in 31.9991 s (avg 60.0017), 2040 in 34.0008 s (59.9986)
        assert_eq!(exact_cfr_fps(1920, 31.9991, 60, 16, true), Some(60));
        assert_eq!(exact_cfr_fps(2040, 34.0008, 60, 17, true), Some(60));
        // 35 real buffer pieces: 4138 frames, 68.966067 s
        assert_eq!(exact_cfr_fps(4138, 68.966067, 60, 35, true), Some(60));
        // a full-monitor capture at ~59.82 fps (30 s = 1795 frames) and a busy GPU at 50: left alone
        assert_eq!(exact_cfr_fps(1795, 30.0, 60, 15, true), None);
        assert_eq!(exact_cfr_fps(1500, 30.0, 60, 15, true), None);
        // 144 fps with timestamp jitter
        assert_eq!(exact_cfr_fps(8640, 60.002, 144, 30, true), Some(144));
        // a 5-minute recording: rounding over 150 pieces is tolerated, a real 59.95 fps drift is not
        assert_eq!(exact_cfr_fps(18000, 300.0 - 2.4 / 60.0, 60, 150, true), Some(60));
        assert_eq!(exact_cfr_fps(18000, 300.0 - 2.6 / 60.0, 60, 150, true), None);
        assert_eq!(exact_cfr_fps(18000, 299.75, 60, 150, true), None);
        // old ffmpeg (no setts/STARTPTS), too short or broken timing
        assert_eq!(exact_cfr_fps(1920, 31.9991, 60, 16, false), None);
        assert_eq!(exact_cfr_fps(1, 1.0 / 60.0, 60, 1, true), None);
        assert_eq!(exact_cfr_fps(1920, 0.0, 60, 16, true), None);
        assert_eq!(exact_cfr_fps(1920, f64::NAN, 60, 16, true), None);
    }

    /// Real ffmpeg (skipped without one): 6 s of 60 fps cut into three 2 s TS pieces with jittered capture
    /// timestamps (the recorder's real case), joined like a save. The exact-CFR pass makes the clip 60/1 with every
    /// frame step 1500 ticks at 1/90000 - H.264 and HEVC (B-frames off, as Echo encodes them).
    #[test]
    fn a_jittered_clip_saves_at_exact_60() {
        let ff = std::env::var("ECHO_TEST_FFMPEG").unwrap_or_else(|_| "ffmpeg".into());
        let fp = if ff == "ffmpeg" { "ffprobe".to_string() } else {
            std::path::Path::new(&ff).with_file_name(if cfg!(windows) { "ffprobe.exe" } else { "ffprobe" }).to_string_lossy().into_owned()
        };
        for (codec, enc) in [
            ("h264", "-c:v libx264 -preset ultrafast -bf 0 -g 120"),
            ("hevc", "-c:v libx265 -preset ultrafast -x265-params log-level=error:bframes=0:keyint=120:scenecut=0"),
        ] {
            let dir = std::env::temp_dir().join(format!("echo-cfr-{}-{codec}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            let _ = fs::create_dir_all(&dir);
            let made = Command::new(&ff).args([
                "-hide_banner", "-loglevel", "error", "-y",
                "-f", "lavfi", "-i", "testsrc2=s=320x240:r=60", "-f", "lavfi", "-i", "sine=f=440:r=48000",
                "-map", "0:v", "-map", "1:a", "-vf", "setpts=PTS+0.0004*sin(N)", "-fps_mode", "passthrough", "-t", "6",
            ]).args(enc.split(' ')).args([
                "-c:a", "s302m", "-strict", "-2", "-ac", "2",
                "-f", "segment", "-segment_time", "2", "-reset_timestamps", "1", "-segment_format", "mpegts",
            ]).arg(dir.join("seg_%04d.ts")).stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok_and(|s| s.success());
            let mut segs: Vec<PathBuf> = fs::read_dir(&dir).into_iter().flatten().flatten().map(|e| e.path())
                .filter(|p| p.extension().is_some_and(|x| x == "ts")).collect();
            segs.sort();
            if !made || segs.len() != 3 {
                eprintln!("no ffmpeg here that can encode {codec} - skipped");
                let _ = fs::remove_dir_all(&dir);
                continue;
            }
            let concat = concat_list(&segs);
            let (frames, secs) = concat.ts_video.unwrap_or((0, 0.0));
            assert_eq!(frames, 360, "{codec}: pieces read from their TS headers");
            assert!((secs - 6.0).abs() < 0.05, "{codec}: {secs} s of pieces");
            assert_eq!(exact_cfr_fps(frames, secs, 60, segs.len(), true), Some(60), "{codec}: measured {:.3} fps", frames as f64 / secs);
            let (list, out) = (dir.join("list.txt"), dir.join("clip.mp4"));
            fs::write(&list, &concat.body).unwrap();
            let join = |retime: bool| {
                let mut c = Command::new(&ff);
                c.args(["-hide_banner", "-loglevel", "error", "-y", "-f", "concat", "-safe", "0", "-i"]).arg(&list)
                    .args(["-map", "0:v", "-map", "0:a", "-c:v", "copy", "-c:a", "aac", "-b:a", "160k", "-ac", "2"]);
                if codec == "hevc" { c.args(["-tag:v", "hvc1"]); }
                if retime {
                    let setts = setts_cfr(60);
                    c.args(["-bsf:v", setts.as_str(), "-video_track_timescale", "90000"]);
                }
                c.args(["-movflags", "+faststart", "-f", "mp4"]).arg(&out)
                    .stdout(Stdio::null()).stderr(Stdio::piped()).output().unwrap()
            };
            let steps_of = |file: &PathBuf| -> (usize, Vec<i64>) {
                let o = Command::new(&fp).args(["-v", "error", "-select_streams", "v:0", "-show_entries", "packet=pts", "-of", "csv=p=0"])
                    .arg(file).output().unwrap();
                let pts: Vec<i64> = String::from_utf8_lossy(&o.stdout).lines()
                    .filter_map(|l| l.trim().trim_end_matches(',').parse().ok()).collect();
                (pts.len(), pts.windows(2).map(|w| w[1] - w[0]).collect())
            };
            let plain = join(false);
            assert!(plain.status.success(), "{codec}: {}", String::from_utf8_lossy(&plain.stderr));
            let (plain_n, plain_steps) = steps_of(&out);
            assert_eq!(plain_n, 360, "{codec}: plain join keeps the frames");
            assert!(plain_steps.iter().any(|&d| d != 1500), "{codec}: the jittered clip should not be exact before retiming");
            let fixed = join(true);
            assert!(fixed.status.success(), "{codec}: {}", String::from_utf8_lossy(&fixed.stderr));
            let info = String::from_utf8_lossy(&Command::new(&fp).args(["-v", "error", "-select_streams", "v:0", "-show_entries",
                "stream=codec_name,avg_frame_rate,r_frame_rate,time_base,nb_frames", "-of", "default=nw=1"]).arg(&out).output().unwrap().stdout).to_string();
            assert!(info.contains("avg_frame_rate=60/1") && info.contains("r_frame_rate=60/1") && info.contains("time_base=1/90000") && info.contains("nb_frames=360"),
                "{codec}: {info}");
            assert!(info.contains(&format!("codec_name={codec}")), "{codec}: {info}");
            let (n, steps) = steps_of(&out);
            assert_eq!(n, 360, "{codec}: frames kept");
            assert!(steps.iter().all(|&d| d == 1500), "{codec}: not every step 1500 ticks: {:?}",
                steps.iter().filter(|&&d| d != 1500).take(5).collect::<Vec<_>>());
            let _ = fs::remove_dir_all(&dir);
        }
    }
}

/// clips being saved now (`saving`); a start() that holds save_lock isn't one
static SAVES: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
struct Saving;
impl Saving {
    fn new() -> Self {
        SAVES.fetch_add(1, Ordering::SeqCst);
        Saving
    }
}
impl Drop for Saving {
    fn drop(&mut self) {
        SAVES.fetch_sub(1, Ordering::SeqCst);
    }
}

/// every join has its own list file: a Record's end and a clip save at the same moment wrote one name and could
/// read each other's - the Record then became the 30 s clip and its pieces were deleted (16 Dec 2026). Removed when
/// the join is done, after an early error too
static JOIN_N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
struct JoinList(PathBuf);
impl Drop for JoinList {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

/// `p`, or "<name> (2).mp4", "(3)"... if a file already has that name
fn free_name(p: PathBuf) -> PathBuf {
    if !p.exists() {
        return p;
    }
    let stem = p.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let ext = p.extension().map(|e| format!(".{}", e.to_string_lossy())).unwrap_or_default();
    (2..1000).map(|k| p.with_file_name(format!("{stem} ({k}){ext}"))).find(|c| !c.exists()).unwrap_or(p)
}

#[cfg(test)]
mod name_tests {
    use super::free_name;
    #[test]
    fn a_clip_name_that_exists_gets_a_number() {
        let d = std::env::temp_dir().join(format!("echo-free-name-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let p = d.join("CS2 2026-12-15 23-30-00 (Echo).mp4");
        assert_eq!(free_name(p.clone()), p);
        std::fs::write(&p, b"first").unwrap();
        assert_eq!(free_name(p.clone()), d.join("CS2 2026-12-15 23-30-00 (Echo) (2).mp4"));
        std::fs::write(d.join("CS2 2026-12-15 23-30-00 (Echo) (2).mp4"), b"second").unwrap();
        assert_eq!(free_name(p.clone()), d.join("CS2 2026-12-15 23-30-00 (Echo) (3).mp4"));
        let _ = std::fs::remove_dir_all(&d);
    }
}

#[cfg(test)]
mod join_list_tests {
    #[test]
    fn two_joins_use_their_own_list() {
        let dir = std::env::temp_dir().join(format!("echo-joinlist-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let name = || dir.join(format!("list_{}.txt", super::JOIN_N.fetch_add(1, std::sync::atomic::Ordering::Relaxed)));
        let (a, b) = (name(), name());
        assert_ne!(a, b);
        std::fs::write(&a, "x").unwrap();
        drop(super::JoinList(a.clone()));
        assert!(!a.exists(), "the list goes with its join");
        // a save counts while it runs (Quit waits for it), and stops counting when it ends however it ends
        // (other tests may save at the same time: only "at least one")
        let s = super::Saving::new();
        assert!(super::SAVES.load(std::sync::atomic::Ordering::SeqCst) >= 1);
        drop(s);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// what a failed save says: with Windows' ransomware protection on, that it may be what blocks it - every save failed
/// with no hint while recording looked fine (16 Dec 2026, bug hunt R20)
fn join_failed(blocked: bool) -> String {
    if blocked {
        "The clip couldn't be written - Windows' ransomware protection (Controlled folder access) may be blocking Echo. Allow Echo's ffmpeg in Windows Security, or pick another clips folder".into()
    } else {
        "ffmpeg failed to join the clip".into()
    }
}

#[cfg(test)]
mod join_failed_tests {
    #[test]
    fn a_blocked_clips_folder_is_named() {
        assert!(super::join_failed(true).contains("Controlled folder access"));
        assert_eq!(super::join_failed(false), "ffmpeg failed to join the clip");
    }
}
