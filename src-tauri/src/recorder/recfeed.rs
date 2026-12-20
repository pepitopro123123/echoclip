//! The Record (long recording) while it runs, and saving it. Each finished buffer piece's video is copied aside and its
//! sound goes into ONE AAC encoder that runs for the whole Record, so stopping only joins (no hour of raw sound to read
//! and encode again). Everything is on disk as it goes, so a Record cut off by a crash or a power cut is saved at the
//! next start (`recover_records`). AV1 pieces (Matroska) and anything this path can't read are copied raw as before.
//! A child module of recorder.rs: the same `impl Recorder`.

use super::*;

/// sample rate of every sound track in the buffer
const RATE: u32 = 48_000;
/// ffmpeg's AAC encoder starts every stream with 1024 samples of priming. The sound file is fragmented MP4, and the
/// final join reads it with a plain -c copy, which doesn't carry that delay along: without this shift every Record's
/// sound came 21.3 ms late (measured 7 Dec 2026, real ffmpeg 8.1).
const AAC_PRIMING: u32 = 1024;
/// a piece with more sound tracks than the first ones within this many pieces restarts the sound (see `Feed::take`)
const EARLY: u32 = 6;
pub(super) const SOUND: &str = "audio.m4a";
const LENS: &str = "lens.txt";
const ENDS: &str = "ends.txt";
const MARKS: &str = "marks.txt";
const INFO: &str = "info.txt";

/// Timing of one MPEG-TS buffer piece, read straight from its PES headers (no ffprobe).
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct PieceTiming {
    /// first video PTS (90 kHz)
    pub vmin: u64,
    /// video length incl. its last frame, seconds
    pub vlen: f64,
    /// first PTS of the first sound track (lowest PID), None = no sound
    pub a0: Option<u64>,
    /// how many sound tracks the piece has
    pub tracks: usize,
}

pub(super) fn piece_timing(d: &[u8]) -> Option<PieceTiming> {
    if d.first() != Some(&0x47) {
        return None;
    }
    let pts_of = |p: &[u8]| -> u64 {
        (((p[0] as u64 >> 1) & 7) << 30) | ((p[1] as u64) << 22) | (((p[2] as u64) >> 1) << 15) | ((p[3] as u64) << 7) | ((p[4] as u64) >> 1)
    };
    let mut vpts: Vec<u64> = Vec::new();
    let mut audio: std::collections::BTreeMap<u16, u64> = Default::default();
    let mut i = 0;
    while i + 188 <= d.len() {
        let pk = &d[i..i + 188];
        i += 188;
        if pk[0] != 0x47 || pk[1] & 0x40 == 0 {
            continue;
        }
        let pid = (((pk[1] & 0x1f) as u16) << 8) | pk[2] as u16;
        let afc = (pk[3] >> 4) & 3;
        if afc & 1 == 0 {
            continue;
        }
        let mut o = 4;
        if afc & 2 != 0 {
            o += 1 + pk[4] as usize;
        }
        if o + 14 > 188 {
            continue;
        }
        let p = &pk[o..];
        if p[0] != 0 || p[1] != 0 || p[2] != 1 || p[7] & 0x80 == 0 {
            continue;
        }
        let (sid, pts) = (p[3], pts_of(&p[9..14]));
        if (0xE0..=0xEF).contains(&sid) {
            vpts.push(pts);
        } else if sid == 0xBD || (0xC0..=0xDF).contains(&sid) {
            // s302m is private stream 1 (0xBD); 0xC0.. = other sound
            let e = audio.entry(pid).or_insert(pts);
            *e = (*e).min(pts);
        }
    }
    if vpts.len() < 2 {
        return None;
    }
    vpts.sort_unstable();
    let mut deltas: Vec<u64> = vpts.windows(2).map(|w| w[1] - w[0]).filter(|&x| x > 0).collect();
    if deltas.is_empty() {
        return None;
    }
    deltas.sort_unstable();
    let frame = deltas[deltas.len() / 2];
    let (vmin, vmax) = (vpts[0], vpts[vpts.len() - 1]);
    Some(PieceTiming { vmin, vlen: (vmax - vmin + frame) as f64 / 90000.0, a0: audio.values().next().copied(), tracks: audio.len() })
}

/// Where a piece's sound goes: `target` = the sample (counted from the Record's first picture) its first sound sample
/// belongs at, `written` = samples already sent. Returns (silent samples to send first, samples to drop from the front
/// of the piece). Gaps get silence and overlaps are cut, so the sound never drifts from the picture however long the
/// Record runs - the pieces' sound doesn't end exactly where their video does (a few ms either way).
pub(super) fn place(target: i64, written: i64) -> (u64, u64) {
    if target >= written {
        ((target - written) as u64, 0)
    } else {
        (0, (written - target) as u64)
    }
}

/// `pcm` (interleaved s16, `have` stereo tracks) as `want` stereo tracks: missing tracks silent, extra ones left out
pub(super) fn widen(pcm: &[u8], have: usize, want: usize) -> Vec<u8> {
    if have == want || have == 0 {
        return pcm.to_vec();
    }
    let (fi, fo) = (have * 4, want * 4);
    let frames = pcm.len() / fi;
    let keep = have.min(want) * 4;
    let mut out = vec![0u8; frames * fo];
    for f in 0..frames {
        out[f * fo..f * fo + keep].copy_from_slice(&pcm[f * fi..f * fi + keep]);
    }
    out
}

/// the long-running AAC encoder: raw sound in on stdin, every track out into the fragmented MP4 `SOUND`
struct Encoder {
    child: Child,
    stdin: Option<ChildStdin>,
    errs: Option<std::thread::JoinHandle<String>>,
}

impl Encoder {
    fn start(dir: &Path, tracks: usize) -> Result<Encoder, String> {
        let split: String = if tracks == 1 {
            "[0:a]anull[o0]".into()
        } else {
            let outs: String = (0..tracks).map(|i| format!("[s{i}]")).collect();
            let pans: Vec<String> = (0..tracks).map(|i| format!("[s{i}]pan=stereo|c0=c{}|c1=c{}[o{i}]", 2 * i, 2 * i + 1)).collect();
            format!("[0:a]asplit={tracks}{outs};{}", pans.join(";"))
        };
        let mut c = super::save::ffmpeg_save();
        c.args(["-hide_banner", "-loglevel", "error", "-y", "-f", "s16le", "-ar", &RATE.to_string(), "-ac", &(tracks * 2).to_string(), "-i", "pipe:0",
            "-filter_complex", &split]);
        for i in 0..tracks {
            c.args(["-map".to_string(), format!("[o{i}]")]);
        }
        // fragmented: readable up to the last finished fragment if Echo or the PC stops mid-Record
        c.args(["-c:a", "aac", "-b:a", "160k", "-f", "mp4", "-movflags", "+frag_keyframe+empty_moov+default_base_moof", "-frag_duration", "2000000"])
            .arg(dir.join(SOUND))
            .stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::piped());
        let mut child = c.spawn().map_err(err)?;
        let stdin = child.stdin.take();
        let errs = child.stderr.take().map(|mut e| std::thread::spawn(move || {
            let mut b = String::new();
            let _ = std::io::Read::read_to_string(&mut e, &mut b);
            b
        }));
        Ok(Encoder { child, stdin, errs })
    }

    fn write(&mut self, b: &[u8]) -> bool {
        self.stdin.as_mut().is_some_and(|s| s.write_all(b).is_ok())
    }

    /// closes its input and waits for it to finish the file; the error text if it failed
    fn finish(mut self) -> Result<(), String> {
        drop(self.stdin.take());
        let st = self.child.wait().map_err(err)?;
        let e = self.errs.take().and_then(|h| h.join().ok()).unwrap_or_default();
        if st.success() { Ok(()) } else { Err(e.trim().lines().next().unwrap_or("the sound encoder failed").to_string()) }
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        if self.stdin.is_some() {
            drop(self.stdin.take());
            let _ = self.child.wait();
        }
    }
}

/// One Record's folder while it runs: `v/` the pieces' video, `audio.m4a` all their sound, `raw/` whole pieces once
/// this path can't be used (AV1, a piece it can't read, the encoder stopped) - then every later piece goes there too.
pub(super) struct Feed {
    dir: PathBuf,
    enc: Option<Encoder>,
    tracks: usize,
    written: i64,
    /// seconds of video taken so far (where the next piece's first picture goes)
    vpos: f64,
    n: u32,
    raw: bool,
    said: bool,
}

impl Feed {
    pub fn new(dir: PathBuf) -> Feed {
        Feed { dir, enc: None, tracks: 0, written: 0, vpos: 0.0, n: 0, raw: false, said: false }
    }

    fn append(&self, file: &str, line: &str) {
        if let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).open(self.dir.join(file)) {
            let _ = f.write_all(line.as_bytes());
        }
    }

    /// back to an empty start (the first pieces had fewer sound tracks than a later one)
    fn restart(&mut self) {
        if let Some(e) = self.enc.take() {
            let _ = e.finish();
        }
        let _ = fs::remove_dir_all(self.dir.join("v"));
        let _ = fs::remove_file(self.dir.join(SOUND));
        let _ = fs::remove_file(self.dir.join(LENS));
        let _ = fs::remove_file(self.dir.join(ENDS));
        self.tracks = 0;
        self.written = 0;
        self.vpos = 0.0;
    }

    fn to_raw(&mut self, why: &str) {
        if !self.raw {
            log_line(&format!("session: whole pieces from piece {} on ({why})", self.n));
            self.raw = true;
            if let Some(e) = self.enc.take() {
                if let Err(e) = e.finish() {
                    log_line(&format!("session: sound encoder: {e}"));
                }
            }
        }
    }

    /// Takes one finished buffer piece. `end` = when it was finished (unix seconds), `av1_len` = its listed video
    /// length (AV1 pieces). Returns false if nothing of it could be kept.
    pub fn take(&mut self, piece: &Path, end: f64, av1_len: Option<f64>) -> bool {
        let ok = if self.raw { false } else { self.encode(piece) };
        let ok = ok || {
            if !self.raw {
                self.to_raw("a piece this path can't read");
            }
            let raw = self.dir.join("raw");
            let _ = fs::create_dir_all(&raw);
            let name = format!("{:06}.ts", self.n);
            let copied = fs::copy(piece, raw.join(&name)).is_ok();
            if let (true, Some(len)) = (copied, av1_len) {
                if let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).open(raw.join(save::PIECE_LIST)) {
                    let _ = f.write_all(format!("{name},0,{len:.6}\n").as_bytes());
                }
            }
            copied
        };
        if ok {
            self.n += 1;
            self.append(ENDS, &format!("{end:.3}\n"));
        }
        ok
    }

    /// the piece's video into v/, its sound into the encoder; false = use the raw copy
    fn encode(&mut self, piece: &Path) -> bool {
        let Ok(data) = fs::read(piece) else { return false };
        let Some(t) = piece_timing(&data) else { return false };
        drop(data);
        if t.tracks > self.tracks && self.tracks > 0 {
            if self.n < EARLY {
                // 29 Nov 2026: a Record with no sound at all - the first pieces after a recorder (re)start can have
                // fewer sound tracks; those few seconds are left out rather than the tracks
                log_line(&format!("session: the first {} piece(s) had {} sound track(s), now {} - started again without them", self.n, self.tracks, t.tracks));
                self.restart();
            }
        }
        let vdir = self.dir.join("v");
        let _ = fs::create_dir_all(&vdir);
        let name = format!("{:06}.ts", self.n);
        let mut c = super::save::ffmpeg_save();
        c.args(["-hide_banner", "-loglevel", "error", "-y", "-analyzeduration", "0", "-probesize", "65536", "-i"]).arg(piece)
            .args(["-map", "0:v", "-c:v", "copy", "-f", "mpegts"]).arg(vdir.join(&name));
        if t.tracks > 0 {
            let fmt: Vec<String> = (0..t.tracks).map(|i| format!("[0:a:{i}]aformat=sample_fmts=s16:sample_rates={RATE}:channel_layouts=stereo[f{i}]")).collect();
            let ins: String = (0..t.tracks).map(|i| format!("[f{i}]")).collect();
            let graph = if t.tracks == 1 { format!("{};[f0]anull[m]", fmt[0]) } else { format!("{};{ins}amerge=inputs={}[m]", fmt.join(";"), t.tracks) };
            c.args(["-filter_complex", &graph, "-map", "[m]", "-f", "s16le", "pipe:1"]);
        }
        let out = match c.stdout(Stdio::piped()).stderr(Stdio::piped()).output() {
            Ok(o) if o.status.success() => o,
            Ok(o) => {
                log_line(&format!("session: piece {name}: {}", String::from_utf8_lossy(&o.stderr).trim().lines().next().unwrap_or("ffmpeg failed")));
                let _ = fs::remove_file(vdir.join(&name));
                return false;
            }
            Err(e) => {
                log_line(&format!("session: piece {name}: {e}"));
                return false;
            }
        };
        if self.tracks == 0 {
            self.tracks = t.tracks.max(1);
        }
        if self.enc.is_none() {
            match Encoder::start(&self.dir, self.tracks) {
                Ok(e) => self.enc = Some(e),
                Err(e) => {
                    log_line(&format!("session: the sound encoder didn't start: {e}"));
                    let _ = fs::remove_file(vdir.join(&name));
                    return false;
                }
            }
        }
        // the piece's sound placed against its first picture (see `place`)
        let frame = self.tracks * 4;
        let pcm = if t.tracks == 0 { vec![] } else { widen(&out.stdout, t.tracks, self.tracks) };
        if t.tracks == 0 && !self.said {
            self.said = true;
            log_line(&format!("session: piece {name} has no sound - silence there"));
        }
        let lead = t.a0.map_or(0.0, |a| (a as f64 - t.vmin as f64) / 90000.0);
        let target = ((self.vpos + lead) * RATE as f64).round() as i64;
        let (pad, cut) = place(target, self.written);
        let Some(enc) = self.enc.as_mut() else { return false };
        let mut ok = true;
        if pad > 0 {
            let z = vec![0u8; 65536 - 65536 % frame];
            let mut left = pad as usize * frame;
            while left > 0 && ok {
                let k = left.min(z.len());
                ok = enc.write(&z[..k]);
                left -= k;
            }
        }
        let from = (cut as usize * frame).min(pcm.len());
        ok = ok && enc.write(&pcm[from..]);
        if !ok {
            let _ = fs::remove_file(vdir.join(&name));
            self.to_raw("the sound encoder stopped");
            return false;
        }
        self.written += pad as i64 + ((pcm.len() - from) / frame) as i64;
        // a piece without sound still moves the sound on by its length
        if t.tracks == 0 {
            let end = ((self.vpos + t.vlen) * RATE as f64).round() as i64;
            if end > self.written {
                let n = (end - self.written) as usize * frame;
                if !enc.write(&vec![0u8; n]) {
                    self.to_raw("the sound encoder stopped");
                }
                self.written = end;
            }
        }
        self.vpos += t.vlen;
        self.append(LENS, &format!("{name},{:.6}\n", t.vlen));
        true
    }

    /// the encoder finishes its file (Stop)
    pub fn close(mut self) {
        if let Some(e) = self.enc.take() {
            if let Err(e) = e.finish() {
                log_line(&format!("session: sound encoder: {e}"));
            }
        }
    }
}

/// what's in a Record's folder: (video pieces with their lengths, whole pieces)
pub(super) fn contents(dir: &Path) -> (Vec<(PathBuf, f64)>, Vec<PathBuf>) {
    let v: Vec<(PathBuf, f64)> = fs::read_to_string(dir.join(LENS)).unwrap_or_default().lines().filter_map(|l| {
        let (n, len) = l.trim().split_once(',')?;
        let p = dir.join("v").join(n);
        (p.is_file()).then_some((p, len.parse().ok()?))
    }).collect();
    let mut raw: Vec<PathBuf> = fs::read_dir(dir.join("raw")).map(|rd| rd.flatten().map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "ts")).collect()).unwrap_or_default();
    // a Record from before 2.0.49 kept its whole pieces right in .session
    if raw.is_empty() && v.is_empty() {
        raw = fs::read_dir(dir).map(|rd| rd.flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|x| x == "ts")).collect()).unwrap_or_default();
    }
    raw.sort();
    (v, raw)
}

/// concat list for the video pieces with their exact lengths (their own timing starts with the video)
fn video_list(v: &[(PathBuf, f64)]) -> String {
    let mut s = String::new();
    for (k, (p, len)) in v.iter().enumerate() {
        s += &format!("file '{}'\n", p.to_string_lossy().replace('\\', "/").replace('\'', "'\\''"));
        if ffmpeg_major() >= 5 {
            s += "option analyzeduration 0\noption probesize 65536\noption skip_estimate_duration_from_pts 1\n";
        }
        if k + 1 < v.len() {
            s += &format!("duration {len:.6}\n");
        }
    }
    s
}

/// How the encoded part is joined into the Record's file.
pub(super) struct JoinOpts<'a> {
    pub hevc_tag: bool,
    /// "-metadata:s:a:N" pairs (track names)
    pub names: &'a [String],
    /// sound tracks mixed into the first one (apps on another output device)
    pub mix: &'a [u32],
}

/// The video pieces + the sound file -> `out` (mp4). Only copies, except the first track when `mix` has tracks.
pub(super) fn join_encoded(dir: &Path, v: &[(PathBuf, f64)], out: &Path, o: &JoinOpts, progress: Option<&dyn Fn(f64)>) -> Result<(), String> {
    let list = dir.join("vlist.txt");
    fs::write(&list, video_list(v)).map_err(err)?;
    let shift = format!("-{:.6}", AAC_PRIMING as f64 / RATE as f64);
    let tracks = probe_tracks(&dir.join(SOUND));
    let run = |mix: &[u32], names: &[String]| {
        let mut c = super::save::ffmpeg_save();
        c.args(["-hide_banner", "-loglevel", "error", "-y", "-f", "concat", "-safe", "0", "-i"]).arg(&list)
            .args(["-itsoffset", &shift, "-i"]).arg(dir.join(SOUND)).args(["-map", "0:v"]);
        if mix.is_empty() {
            c.args(["-map", "1:a", "-c", "copy"]);
        } else {
            let ins: String = mix.iter().map(|t| format!("[1:a:{t}]")).collect();
            c.args(["-filter_complex".to_string(), format!("[1:a:0]{ins}amix=inputs={}:normalize=0:duration=first[mix]", mix.len() + 1), "-map".into(), "[mix]".into()]);
            for t in 1..tracks {
                c.args(["-map".to_string(), format!("1:a:{t}")]);
            }
            c.args(["-c", "copy", "-c:a:0", "aac", "-b:a:0", "160k"]);
        }
        c.args(if v.len() as u64 * SEG as u64 <= 600 { &["-movflags", "+faststart"][..] } else { &[][..] })
            .args(if o.hevc_tag { &["-tag:v", "hvc1"][..] } else { &[][..] })
            .args(names)
            .args(["-f", "mp4"]).arg(out);
        super::save::run_reporting(c, progress)
    };
    let mix: Vec<u32> = o.mix.iter().copied().filter(|&t| (t as usize) < tracks).collect();
    let mut st = run(&mix, o.names).map_err(err)?;
    if !mix.is_empty() && !st.status.success() {
        log_line(&format!("session: mixing the other-device app tracks in failed ({}) - saved without", String::from_utf8_lossy(&st.stderr).trim().lines().next().unwrap_or("")));
        st = run(&[], o.names).map_err(err)?;
    }
    let _ = fs::remove_file(&list);
    if st.status.success() {
        Ok(())
    } else {
        Err(String::from_utf8_lossy(&st.stderr).trim().lines().next().unwrap_or("ffmpeg failed to join the recording").to_string())
    }
}

fn probe_tracks(f: &Path) -> usize {
    hidden("ffprobe").args(["-v", "error", "-select_streams", "a", "-show_entries", "stream=index", "-of", "csv=p=0"]).arg(f)
        .output().ok().map(|o| String::from_utf8_lossy(&o.stdout).lines().filter(|l| !l.trim().is_empty()).count()).unwrap_or(0)
}

/// Two finished parts (the encoded one, then the whole pieces after the path had to stop) -> one file, copied.
fn join_parts(a: &Path, b: &Path, out: &Path) -> bool {
    let list = out.with_extension("parts.txt");
    let body: String = [a, b].iter().map(|p| format!("file '{}'\n", p.to_string_lossy().replace('\\', "/").replace('\'', "'\\''"))).collect();
    if fs::write(&list, body).is_err() {
        return false;
    }
    let ok = super::save::ffmpeg_save().args(["-hide_banner", "-loglevel", "error", "-y", "-f", "concat", "-safe", "0", "-i"]).arg(&list)
        .args(["-map", "0", "-c", "copy", "-f", "mp4"]).arg(out).stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok_and(|s| s.success());
    let _ = fs::remove_file(&list);
    ok
}

/// what a Record's folder remembers about it, for saving it after a crash
pub(super) fn write_info(dir: &Path, started: u64) {
    let _ = fs::write(dir.join(INFO), format!("{started}\n"));
}

pub(super) fn add_mark(dir: &Path, mark: &Bookmark) {
    if let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).open(dir.join(MARKS)) {
        let _ = f.write_all(format!("{}\n", mark.to_line()).as_bytes());
    }
}

/// a Record's marks.txt lines: plain numbers (older recordings) or typed JSON marks
fn read_marks(p: &Path) -> Vec<Bookmark> {
    fs::read_to_string(p).unwrap_or_default().lines().filter_map(Bookmark::from_line).collect()
}

/// when each kept piece was finished (pieces left out by `Feed::restart` aren't in it)
pub(super) fn ends_of(dir: &Path) -> Vec<f64> {
    read_nums(&dir.join(ENDS))
}

fn read_nums(p: &Path) -> Vec<f64> {
    fs::read_to_string(p).unwrap_or_default().lines().filter_map(|l| l.trim().parse().ok()).collect()
}

/// running Records' folders: never touched by `recover_records`
static LIVE: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());
static RECOVERING: AtomicBool = AtomicBool::new(false);

pub(super) fn set_live(dir: &Path, on: bool) {
    let mut l = LIVE.lock().unwrap_or_else(|e| e.into_inner());
    l.retain(|d| d != dir);
    if on {
        l.push(dir.to_path_buf());
    }
}

/// a piece's video is HEVC (None: ffprobe couldn't tell)
fn piece_is_hevc(p: &Path) -> Option<bool> {
    let o = hidden("ffprobe").args(["-v", "error", "-select_streams", "v:0", "-show_entries", "stream=codec_name", "-of", "csv=p=0"]).arg(p).output().ok()?;
    // a .ts piece names it twice (its program, then the stream): "hevc\n\nhevc"
    let out = String::from_utf8_lossy(&o.stdout).to_string();
    let name = out.lines().map(str::trim).find(|l| !l.is_empty())?;
    Some(name == "hevc")
}

impl Recorder {
    /// Joins a Record's folder into `out`: the encoded part, the whole pieces, or both one after the other.
    /// `ends` = when each piece was finished, for the bookmarks; the pieces left out are dropped from it.
    pub(super) fn finish_record(&self, dir: &Path, out: &Path, ends: &mut Vec<f64>, progress: &dyn Fn(f64, f64)) -> Result<(), String> {
        let (v, mut raw) = contents(dir);
        if v.is_empty() && raw.is_empty() {
            return Err("nothing was recorded".into());
        }
        // AV1 pieces 2.0.53 / 2.0.54 wrote without a readable picture
        av1mend::mend_all(&raw);
        // whole pieces: the first ones may have fewer sound tracks (see the encoded path's restart) - left out
        if v.is_empty() && !raw.is_empty() {
            let sound = |p: &PathBuf| hidden("ffprobe").args(["-v", "error", "-select_streams", "a", "-show_entries", "stream=index", "-of", "csv=p=0"]).arg(p)
                .output().ok().map(|o| String::from_utf8_lossy(&o.stdout).lines().filter(|l| !l.trim().is_empty()).count()).unwrap_or(0);
            let counts: Vec<usize> = raw.iter().take(EARLY as usize).map(sound).collect();
            let most = counts.iter().copied().max().unwrap_or(0);
            if let Some(i) = counts.iter().position(|&c| c == most).filter(|&i| i > 0 && most > 0) {
                log_line(&format!("session: first {i} piece(s) had fewer sound tracks ({counts:?}) - left out"));
                raw.drain(..i);
                ends.drain(..i.min(ends.len()));
            }
        }
        let total = (v.len() + raw.len()) as f64 * SEG as f64;
        let vtime: f64 = v.iter().map(|(_, l)| l).sum();
        let cfg = self.settings();
        let mix: Vec<u32> = if cfg.app_tracks { off_device_tracks() } else { vec![] };
        let names = self.track_names(ends);
        // the tag from the pieces, not today's settings: a Record recorded in H.264 and saved after a switch to HEVC (a
        // restart cut it off, the codec changed in the middle) got "hvc1" and failed at every start (16 Dec 2026)
        let hevc = v.first().map(|x| &x.0).or(raw.first()).and_then(|p| piece_is_hevc(p)).unwrap_or_else(|| self.hevc_tag());
        let opts = JoinOpts { hevc_tag: hevc, names: &names, mix: &mix };
        let raw_list: Vec<(SystemTime, PathBuf)> = raw.iter().map(|p| (SystemTime::UNIX_EPOCH, p.clone())).collect();
        if raw.is_empty() {
            join_encoded(dir, &v, out, &opts, Some(&|t| progress(t, total)))
        } else if v.is_empty() {
            match self.join_tagged(&raw_list, &out.to_path_buf(), Some(&|t| progress(t, total)), Some(hevc))? {
                true => Ok(()),
                false => Err("ffmpeg failed to save the recording".into()),
            }
        } else {
            let (a, b) = (dir.join("part1.mp4"), dir.join("part2.mp4"));
            join_encoded(dir, &v, &a, &opts, Some(&|t| progress(t, total)))?;
            if !self.join_tagged(&raw_list, &b, Some(&|t| progress(vtime + t, total)), Some(hevc))? {
                log_line("session: the whole pieces after the sound path stopped didn't join - saved without them");
                return fs::rename(&a, out).map_err(err);
            }
            if join_parts(&a, &b, out) { Ok(()) } else { fs::rename(&a, out).map_err(err) }
        }
    }

    /// "-metadata:s:a:N handler_name=..." naming every track, with the app tracks' apps heard while the pieces were recorded
    fn track_names(&self, ends: &[f64]) -> Vec<String> {
        let span = ends.first().zip(ends.last());
        track_tags(if self.settings().app_tracks { 7 } else { 3 }, |k| match span {
            Some((&a, &b)) if k > 0 => heard_names(k, (a as u64).saturating_sub(SEG as u64), b as u64),
            _ => vec![],
        })
    }

    /// Where a Record's file goes: the game's folder when the settings say so, "<game or Recording> <time> (Echo).mp4".
    pub(super) fn record_path(&self, game: Option<String>, when: chrono::DateTime<chrono::Local>) -> Result<PathBuf, String> {
        let cfg = self.settings();
        let prefix = if cfg.name_by_game { game.clone() } else { None }.unwrap_or_else(|| "Recording".into());
        let dir = match game.map(|g| cfg.game_folder(&g)).filter(|g| !g.is_empty() && cfg.game_folders && cfg.game_rule(g).folder && !RESERVED_DIRS.iter().any(|r| r.eq_ignore_ascii_case(g))) {
            Some(g) => self.clips_dir().join(g.trim_end_matches('.')),
            None => self.clips_dir(),
        };
        fs::create_dir_all(&dir).map_err(err)?;
        let mut out = dir.join(format!("{prefix} {} (Echo).mp4", when.format("%Y-%m-%d %H-%M-%S")));
        let mut k = 2;
        while out.exists() {
            out = dir.join(format!("{prefix} {} ({k}) (Echo).mp4", when.format("%Y-%m-%d %H-%M-%S")));
            k += 1;
        }
        Ok(out)
    }

    /// Records cut off by a crash or a power cut (their folders in `<clips>/.session` are still there): each is saved
    /// as a normal recording, with its bookmarks. Returns the saved files. Runs once at a time; never on a running
    /// Record's folder. 7 Dec 2026: before this, the next Record deleted the folder and the whole recording was gone.
    pub fn recover_records(&self) -> Vec<String> {
        if RECOVERING.swap(true, Ordering::SeqCst) {
            return vec![];
        }
        let root = self.clips_dir().join(".session");
        let mut dirs: Vec<PathBuf> = fs::read_dir(&root).map(|rd| rd.flatten().map(|e| e.path()).filter(|p| p.is_dir()).collect()).unwrap_or_default();
        dirs.sort();
        // a Record from before 2.0.49: its pieces right in .session
        if fs::read_dir(&root).is_ok_and(|rd| rd.flatten().any(|e| e.path().extension().is_some_and(|x| x == "ts"))) {
            dirs.insert(0, root.clone());
        }
        let mut saved = vec![];
        for d in dirs {
            if LIVE.lock().unwrap_or_else(|e| e.into_inner()).iter().any(|l| *l == d) {
                continue;
            }
            let (v, raw) = contents(&d);
            if v.is_empty() && raw.is_empty() {
                if d != root {
                    let _ = fs::remove_dir_all(&d);
                }
                continue;
            }
            let started = fs::read_to_string(d.join(INFO)).ok().and_then(|s| s.trim().parse::<i64>().ok())
                .or_else(|| raw.first().or(v.first().map(|x| &x.0)).and_then(|p| modified(p)).map(|t| unix_secs(t) as i64))
                .unwrap_or_else(|| chrono::Local::now().timestamp());
            let when = chrono::DateTime::from_timestamp(started, 0).map(|t| t.with_timezone(&chrono::Local)).unwrap_or_else(chrono::Local::now);
            let Ok(out) = self.record_path(None, when) else { continue };
            let tmp = out.with_extension("saving.tmp");
            let mut ends = read_nums(&d.join(ENDS));
            let r = self.finish_record(&d, &tmp, &mut ends, &|_, _| {});
            match r.and_then(|_| fs::rename(&tmp, &out).map_err(err)) {
                Ok(()) => {
                    let out = out.to_string_lossy().to_string();
                    log_line(&format!("session: a Record cut off at {} saved after the restart -> {out}", when.format("%Y-%m-%d %H:%M")));
                    let _ = self.thumb(&out);
                    let marks = mark_times_of(&ends, &read_marks(&d.join(MARKS)));
                    if !marks.is_empty() {
                        self.write_marks(&out, &marks);
                    }
                    saved.push(out);
                    if d == root {
                        for e in fs::read_dir(&root).map(|rd| rd.flatten().map(|e| e.path()).filter(|p| p.is_file()).collect::<Vec<_>>()).unwrap_or_default() {
                            let _ = fs::remove_file(e);
                        }
                    } else {
                        let _ = fs::remove_dir_all(&d);
                    }
                }
                Err(e) => {
                    let _ = fs::remove_file(&tmp);
                    // kept for the next start: a full disk may be the reason
                    log_line(&format!("session: a Record cut off at {} couldn't be saved yet: {e}", when.format("%Y-%m-%d %H:%M")));
                }
            }
        }
        RECOVERING.store(false, Ordering::SeqCst);
        saved
    }
}

#[cfg(test)]
mod tests {
    /// Real ffmpeg (skipped without one): the join's tag comes from what the pieces are, H.264 or HEVC
    #[test]
    fn a_record_join_takes_the_tag_from_its_pieces() {
        let dir = std::env::temp_dir().join(format!("echo-rectag-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        for (enc, want) in [("libx264", false), ("libx265", true)] {
            let p = dir.join(format!("{enc}.ts"));
            let made = std::process::Command::new("ffmpeg").args(["-hide_banner", "-loglevel", "error", "-y", "-f", "lavfi", "-i", "testsrc2=s=320x240:r=10", "-t", "1", "-c:v", enc]).arg(&p)
                .output().is_ok_and(|o| o.status.success());
            if !made {
                eprintln!("no ffmpeg with {enc} here - skipped");
                continue;
            }
            assert_eq!(super::piece_is_hevc(&p), Some(want), "{enc}");
        }
        assert_eq!(super::piece_is_hevc(&dir.join("gone.ts")), None, "unreadable: the settings decide, as before");
        let _ = fs::remove_dir_all(&dir);
    }

    use super::*;

    #[test]
    fn sound_is_placed_by_its_time_not_by_its_length() {
        assert_eq!(place(96_000, 96_000), (0, 0));
        assert_eq!(place(96_100, 96_000), (100, 0)); // a gap: silence
        assert_eq!(place(95_900, 96_000), (0, 100)); // runs over: cut
        assert_eq!(place(-768, 0), (0, 768)); // the first piece's sound starts before its picture
    }

    #[test]
    fn missing_tracks_are_silent_and_extra_ones_left_out() {
        // two frames of 1 track (L,R as s16) -> 2 tracks
        let one: Vec<u8> = vec![1, 0, 2, 0, 3, 0, 4, 0];
        assert_eq!(widen(&one, 1, 2), vec![1, 0, 2, 0, 0, 0, 0, 0, 3, 0, 4, 0, 0, 0, 0, 0]);
        let two = widen(&one, 1, 2);
        assert_eq!(widen(&two, 2, 1), one);
        assert_eq!(widen(&one, 1, 1), one);
    }

    #[test]
    fn crash_folders_list_their_pieces_in_order() {
        let d = std::env::temp_dir().join(format!("echo-recfeed-list-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(d.join("v")).unwrap();
        fs::create_dir_all(d.join("raw")).unwrap();
        for n in ["000000.ts", "000001.ts"] {
            fs::write(d.join("v").join(n), b"x").unwrap();
        }
        fs::write(d.join(LENS), "000000.ts,2.000000\n000001.ts,1.991667\n000002.ts,2.0\n").unwrap();
        fs::write(d.join("raw").join("000003.ts"), b"x").unwrap();
        let (v, raw) = contents(&d);
        assert_eq!(v.len(), 2, "a listed piece that isn't on disk is left out");
        assert!((v[1].1 - 1.991667).abs() < 1e-9);
        assert_eq!(raw.len(), 1);
        // the old layout: pieces right in the folder
        let old = d.join("old");
        fs::create_dir_all(&old).unwrap();
        fs::write(old.join("000000.ts"), b"x").unwrap();
        assert_eq!(contents(&old).1.len(), 1);
        let _ = fs::remove_dir_all(&d);
    }

    /// Real ffmpeg (skipped without one): 30 s of 120 fps buffer pieces written the way the buffer writes them (7 sound
    /// tracks, s302m, MPEG-TS, timestamps from 0 in each), a white flash and a beep at every whole second. Fed through
    /// the Record path and joined: every beep within 2 ms of its flash from the first second to the last (no drift, no
    /// AAC delay), 7 tracks, the whole length. Then a Record cut off mid-way (the encoder never told to finish) must
    /// still join from what's on disk.
    #[test]
    fn record_sound_stays_with_the_picture() {
        let ff = std::env::var("ECHO_TEST_FFMPEG").unwrap_or_else(|_| "ffmpeg".into());
        let d = std::env::temp_dir().join(format!("echo-recfeed-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        let buf = d.join("buf");
        fs::create_dir_all(&buf).unwrap();
        let beep = "if(lt(mod(t\\,1)\\,0.05)\\,sin(2*PI*1000*t)\\,0)";
        let mut c = Command::new(&ff);
        c.args(["-hide_banner", "-loglevel", "error", "-y", "-f", "lavfi", "-i",
            "color=black:s=160x120:r=120:d=30,drawbox=c=white:t=fill:enable='lt(mod(t\\,1)\\,0.05)'",
            "-f", "lavfi", "-i", &format!("aevalsrc={beep}|{beep}:s=48000:d=30"), "-map", "0:v"]);
        for _ in 0..7 {
            c.args(["-map", "1:a"]);
        }
        let made = c.args(["-c:v", "libx264", "-preset", "ultrafast", "-g", "240", "-c:a", "s302m", "-strict", "-2",
            "-f", "segment", "-segment_time", "2", "-reset_timestamps", "1", "-segment_format", "mpegts"])
            .arg(buf.join("seg_%04d.ts")).stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok_and(|s| s.success());
        if !made {
            eprintln!("this ffmpeg can't make test pieces - skipped");
            let _ = fs::remove_dir_all(&d);
            return;
        }
        let mut segs: Vec<PathBuf> = fs::read_dir(&buf).unwrap().flatten().map(|e| e.path()).collect();
        segs.sort();
        let t = piece_timing(&fs::read(&segs[1]).unwrap()).unwrap();
        assert_eq!(t.tracks, 7);
        assert!((t.vlen - 2.0).abs() < 0.01, "{t:?}");
        let run = |name: &str, upto: usize, finish: bool, skip: Option<usize>| -> PathBuf {
            let dir = d.join(name);
            fs::create_dir_all(&dir).unwrap();
            let mut f = Feed::new(dir.clone());
            for (i, p) in segs.iter().take(upto).enumerate().filter(|(i, _)| Some(*i) != skip) {
                assert!(f.take(p, i as f64 * 2.0, None), "piece {i}");
            }
            if finish {
                f.close();
            } else {
                // cut off: the encoder is killed, nothing finishes the file
                if let Some(mut e) = f.enc.take() {
                    let _ = e.child.kill();
                    let _ = e.child.wait();
                    e.stdin = None;
                }
            }
            let (v, raw) = contents(&dir);
            assert!(raw.is_empty());
            let out = d.join(format!("{name}.mp4"));
            join_encoded(&dir, &v, &out, &JoinOpts { hevc_tag: false, names: &[], mix: &[] }, None).unwrap();
            out
        };
        let out = run("whole", segs.len(), true, None);
        let probe = |f: &Path, what: &str| String::from_utf8_lossy(&Command::new(ff.replace("ffmpeg", "ffprobe"))
            .args(["-v", "error", "-show_entries", what, "-of", "csv=p=0"]).arg(f).output().unwrap().stdout).to_string();
        assert_eq!(probe(&out, "stream=codec_type").lines().filter(|l| l.trim() == "audio").count(), 7);
        let len: f64 = probe(&out, "format=duration").trim().parse().unwrap();
        assert!((len - 30.0).abs() < 0.1, "{len} s");
        // beeps vs flashes: (beeps, flashes, the worst gap between them)
        let sync = |out: &Path| {
            let pcm = Command::new(&ff).args(["-v", "error", "-i"]).arg(&out).args(["-map", "0:a:6", "-ac", "1", "-ar", "48000", "-f", "s16le", "-"]).output().unwrap().stdout;
            let s: Vec<i16> = pcm.chunks_exact(2).map(|b| i16::from_le_bytes([b[0], b[1]])).collect();
            let mut beeps = vec![];
            let mut i = 0;
            while i < s.len() {
                if s[i].unsigned_abs() > 8000 { beeps.push(i as f64 / 48000.0); i += 24000; } else { i += 1; }
            }
            let fl = String::from_utf8_lossy(&Command::new(ff.replace("ffmpeg", "ffprobe")).args(["-v", "error", "-f", "lavfi"])
                .arg(format!("movie={},signalstats", out.to_string_lossy())).args(["-show_entries", "frame=pts_time:frame_tags=lavfi.signalstats.YAVG", "-of", "csv=p=0"])
                .output().unwrap().stdout).to_string();
            let mut flashes = vec![];
            let mut prev = 0.0;
            for l in fl.lines() {
                let mut p = l.split(',');
                let (Some(t), Some(y)) = (p.next().and_then(|x| x.parse::<f64>().ok()), p.next().and_then(|x| x.parse::<f64>().ok())) else { continue };
                if y > 100.0 && prev <= 100.0 { flashes.push(t); }
                prev = y;
            }
            let worst = beeps.iter().zip(&flashes).map(|(a, b)| (a - b).abs()).fold(0.0, f64::max);
            (beeps.len(), flashes.len(), worst)
        };
        let (beeps, flashes, worst) = sync(&out);
        assert!(beeps >= 29 && flashes >= 29, "{beeps} beeps, {flashes} flashes");
        assert!(worst < 0.002, "sound {:.1} ms off the picture", worst * 1000.0);
        // 16 Dec 2026: a recorder restart during the Record (now allowed: GPU reset, clock jump) loses the piece being
        // written; every piece starts at time 0 (-reset_timestamps), so the rest joins on and stays in sync
        let (beeps, flashes, worst) = sync(&run("restart", segs.len(), true, Some(7)));
        assert!(beeps >= 27 && flashes >= 27, "after a restart: {beeps} beeps, {flashes} flashes");
        assert!(worst < 0.002, "after a restart the sound is {:.1} ms off the picture", worst * 1000.0);
        // cut off after 10 pieces: still a recording, about 20 s
        let cut = run("cut", 10, false, None);
        let len: f64 = probe(&cut, "format=duration").trim().parse().unwrap_or(0.0);
        assert!(len > 15.0, "the cut-off Record is {len} s");
        let _ = fs::remove_dir_all(&d);
    }
}
