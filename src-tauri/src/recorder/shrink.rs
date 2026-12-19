//! Smaller copies of saved clips: "fit under N MB" for Discord (two passes, dark clips get more bits), shrinking a
//! clip or old clips to AV1, the H.264 copy an AV1 clip gets for sharing, and putting AV1 sample headers back into an
//! uploaded copy. A child module of recorder.rs: the same `impl Recorder`, and it sees the recorder's private helpers.

use super::*;

/// aim at this share of the limit
const FIT_AIM: f64 = 0.95;

/// a copy under this share of the limit (of a clip that was bigger) is redone with more bitrate
const FIT_LOW: f64 = 0.85;

/// a cached copy under this share of the limit is made again (old copies could be 25 %)
pub const FIT_REUSE: f64 = 0.80;

/// at most this many encodes per copy
const FIT_PASSES: usize = 3;

/// H.264 encoders for the size-fitting copies, tried in this order (CBR: the size follows the bitrate)
/// (VA-API: Linux AMD / Intel - the copy took 33 s on the processor with libx264 on a 9800X3D, 3 Dec 2026)
/// AMD's -frame_skipping 0 (everywhere Echo uses AMF): left to the driver it dropped 3 of every 5 frames to stay under
/// the bitrate, and a 60 fps Discord copy played like 12 fps on an RX 580 (5 Dec 2026)
pub const FIT_ENCS: [&[&str]; 5] = [
    &["-c:v", "h264_amf", "-frame_skipping", "0", "-quality", "quality", "-rc", "cbr"],
    &["-c:v", "h264_nvenc", "-preset", "p5", "-rc", "cbr"],
    &["-c:v", "h264_qsv"],
    &["-c:v", "h264_vaapi", "-rc_mode", "CBR"],
    &["-c:v", "libx264", "-preset", "veryfast"],
];

/// Night / dark clips (12 Nov 2026): 70 % of the picture darker than luma 48 (~15 % grey) on the clip's keyframes
/// (FiveM night clips 80-92 %, a dusk drive 65 %, daytime 15-35 %).
/// Small copies smear dark low-contrast detail into blocks first, so their shrinks spend a bit more there (AQ, a
/// finer QP). Decodes only keyframes at 32x18: ~0.3 s for a short clip, ~2 s for a 3-minute one. False when unsure.
pub fn clip_is_dark(ff: &dyn Fn() -> Command, src: &Path) -> bool {
    let o = ff().args(["-hide_banner", "-loglevel", "error", "-nostdin", "-skip_frame", "nokey", "-i"]).arg(src)
        .args(["-map", "0:v:0", "-vf", "scale=32:18:flags=area,format=gray", "-fps_mode", "passthrough", "-frames:v", "150",
               "-f", "rawvideo", "-"])
        .stdin(Stdio::null()).stderr(Stdio::null()).output();
    let px = o.map(|o| o.stdout).unwrap_or_default();
    px.len() >= 32 * 18 && px.iter().filter(|&&v| v < 48).count() * 100 >= px.len() * 70
}

/// Extra encoder options for a dark clip's shrunk copy: adaptive quantization, which gives flat dark areas more bits
/// (AMF VBAQ: measured on an RX 9070 XT, 720p Discord copies: dark +0.2-0.8 dB XPSNR, bright -0.2 dB - so dark clips
/// only). Ignored in constant-QP mode. ⚠ NVENC spatial AQ not tried (no NVIDIA here); callers retry without it.
pub fn dark_aq(venc: &[&str]) -> &'static [&'static str] {
    match venc.get(1).copied() {
        Some(e) if e.ends_with("_amf") => &["-vbaq", "1"],
        Some(e) if e.ends_with("_nvenc") => &["-spatial-aq", "1"],
        _ => &[],
    }
}

/// A clip's frame rate (avg_frame_rate; 0 = unknown). Copies of 120 / 144 fps clips keep at most 60: at twice the
/// frames a 1440p copy came out as big as the clip (3 Dec 2026), so Echo Cloud's smaller copy gave up.
pub fn src_fps(clip: &Path) -> f64 {
    let o = hidden("ffprobe").args(["-v", "error", "-select_streams", "v:0", "-show_entries", "stream=avg_frame_rate", "-of", "csv=p=0"]).arg(clip).output();
    let s = o.map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string()).unwrap_or_default();
    let mut it = s.split('/').map(|x| x.trim().parse::<f64>().unwrap_or(0.0));
    match (it.next(), it.next()) { (Some(a), Some(b)) if b > 0.0 => a / b, (Some(a), None) => a, _ => 0.0 }
}

/// "Cancel" on a share link whose Discord copy is being made (shares.rs upload_and_link)
fn link_cancelled() -> bool { LINK_STAGE.load(Ordering::Relaxed) && super::up_cancelled(&super::LINK_REL.lock().map(|r| r.clone()).unwrap_or_default()) }

/// a clip's length in seconds, from the file itself
pub fn probe_len(clip: &Path) -> Option<f64> {
    let o = hidden("ffprobe").args(["-v", "error", "-show_entries", "format=duration", "-of", "csv=p=0"]).arg(clip).output().ok()?;
    String::from_utf8_lossy(&o.stdout).trim().parse::<f64>().ok().filter(|d| *d > 0.0)
}

/// Re-encode `src` (`dur` s, `h` px high) into `out` so it lands between FIT_LOW and 100 % of `limit` bytes:
/// up to FIT_PASSES encodes, each one's video bitrate scaled by how far the one before missed, the same encoder
/// every pass (the first of `encs` that works); when a pass's own length shows `dur` was wrong, the next pass starts
/// again from the right length. Keeps the biggest copy that fits. `wm(th)` = Echo's watermark graph
/// ("[v0]..[out]") for an output `th` px high. Returns (size, passes).
#[allow(clippy::too_many_arguments)]
/// the temp file a copy into `out` is made in (its own per clip)
pub fn shrink_tmp(out: &Path) -> PathBuf {
    PathBuf::from(format!("{}.shrinking.tmp", out.to_string_lossy()))
}

pub fn fit_to_size(ff: &dyn Fn() -> Command, src: &Path, tmp: &Path, out: &Path, limit: u64, dur: f64, h: u32, audio: bool,
                   encs: &[&[&str]], wm: &dyn Fn(u32) -> Option<String>, progress: &dyn Fn(f64)) -> Result<(u64, usize), String> {
    // 16 Dec 2026: one copy into `out` at a time (a Copy for Discord and a share link of the same clip at once wrote
    // into each other); the callers give each clip its own `tmp` - all clips shared one "shrinking.tmp"
    let _one = super::copyonce::making(&out.to_string_lossy(), &|| false)?;
    let mb = limit as f64 / 1e6;
    let name = src.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    let aim = limit as f64 * FIT_AIM;
    let dark = clip_is_dark(ff, src);
    let fast = src_fps(src) > 65.0;
    let mut dur = dur;
    let (mut scale, mut enc, mut best, mut passes, mut prev) = (1.0f64, None::<usize>, 0u64, 0usize, None::<(f64, u64)>);
    let t0 = Instant::now();
    let done = |r: Result<(u64, usize), String>| {
        let _ = fs::remove_file(tmp);
        progress(1.0);
        r
    };
    for attempt in 0..FIT_PASSES {
        let total = aim * 8.0 / 1000.0 / dur;   // kbit/s for everything at the aim
        let a_kbps = if !audio { 0.0 } else if total > 3000.0 { 160.0 } else if total > 800.0 { 96.0 } else { 64.0 };
        let v_kbps = (total - a_kbps) * scale;
        if v_kbps < 120.0 {
            if best > 0 { break; }
            return done(Err(format!("this clip is too long to fit in {mb} MB - trim it first")));
        }
        // lower resolution / fps when the bitrate is low, so it stays sharp instead of blocky
        let th = if v_kbps >= 8000.0 { h } else if v_kbps >= 4000.0 { 1080 } else if v_kbps >= 1800.0 { 720 } else if v_kbps >= 800.0 { 540 } else { 360 }.min(h);
        let mut vf: Vec<String> = Vec::new();
        if th < h { vf.push(format!("scale=-2:{th}")); }
        if v_kbps < 1800.0 { vf.push("fps=30".into()); } else if fast { vf.push("fps=60".into()); }
        vf.push(TV_YUV.into());
        let ek = v_kbps * fit_under();
        let (b, buf, ab) = (format!("{}k", ek as u64), format!("{}k", (ek * 2.0) as u64), format!("{}k", a_kbps as u64));
        let run = |venc: &[&str], aq: &[&str]| -> Result<bool, String> {
            if skip_enc(venc) { return Ok(false); }
            // VA-API: the frames go up to the graphics card after the filters, and no -pix_fmt (they're on the card)
            let vaapi = venc.get(1) == Some(&"h264_vaapi");
            let dev = if vaapi { match vaapi_device() { Some(d) if cfg!(target_os = "linux") => Some(d), _ => return Ok(false) } } else { None };
            let mut c = ff();
            c.args(["-hide_banner", "-loglevel", "error", "-y"]);
            if let Some(d) = &dev { c.args(["-vaapi_device", d]); }
            c.arg("-i").arg(src).args(["-map", "0:v:0", "-map", "0:a:0?"]);
            let up = if vaapi { ",format=nv12,hwupload" } else { "" };
            match wm(th) {
                // the watermark graph ends in its named pad: the upload to the graphics card goes after it
                Some(w) => { c.args(["-vf", &format!("[in]{}[v0];{w}{}", vf.join(","), if vaapi { ";[out]format=nv12,hwupload" } else { "" })]); }
                None => { c.args(["-vf", &format!("{}{up}", vf.join(","))]); }
            }
            c.args(venc).args(aq).args(["-b:v", &b, "-maxrate", &b, "-bufsize", &buf]);
            if !vaapi { c.args(["-pix_fmt", "yuv420p"]); }
            c.args(TV_TAGS);
            if audio { c.args(["-c:a", "aac", "-b:a", &ab, "-ac", "2"]); }
            let mut child = c.args(["-movflags", "+faststart", "-progress", "pipe:1", "-nostats", "-f", "mp4"]).arg(tmp)
                .stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().map_err(err)?;
            // ffmpeg reports "out_time_us=<microseconds>" while encoding
            if let Some(o) = child.stdout.take() {
                use std::io::BufRead;
                for line in std::io::BufReader::new(o).lines().map_while(Result::ok) {
                    if let Some(v) = line.strip_prefix("out_time_us=").and_then(|v| v.trim().parse::<f64>().ok()) {
                        let f = (v / 1e6 / dur).clamp(0.0, 1.0);
                        progress(((attempt as f64 + f) / (attempt as f64 + 1.0)).min(0.99));
                    }
                    if link_cancelled() { let _ = child.kill(); break; }
                }
            }
            let st = child.wait().map_err(err)?;
            if link_cancelled() { return Err("Upload cancelled".into()); }
            Ok(st.success() && fs::metadata(tmp).map_or(false, |m| m.len() > 0))
        };
        // the encoder that worked first comes first again (same encoder = the miss is a good correction)
        let order: Vec<usize> = enc.into_iter().chain((0..encs.len()).filter(|i| Some(*i) != enc)).collect();
        let mut ok = false;
        for i in order {
            // a dark clip tries the encoder with AQ first, then without (a driver that doesn't take the option)
            let aq = if dark { dark_aq(encs[i]) } else { &[] };
            if (!aq.is_empty() && run(encs[i], aq)?) || run(encs[i], &[])? {
                enc = Some(i);
                ok = true;
                break;
            }
        }
        if !ok {
            if best > 0 { break; }
            return done(Err("ffmpeg could not shrink this clip".into()));
        }
        passes += 1;
        let got = fs::metadata(tmp).map(|m| m.len()).unwrap_or(u64::MAX);
        // the copy's own length: when the clip's length was read wrong, every bitrate above was off by as much
        let real = probe_len(tmp).filter(|r| (r / dur - 1.0).abs() > 0.05);
        log_line(&format!("shrink: {name} -> {:.1} MB ({:.0} % of {mb} MB, {v_kbps:.0} kbps, {th}p, {}{}, pass {passes}{}) in {:.1}s",
            got as f64 / 1e6, got as f64 * 100.0 / limit as f64, enc.map_or("?", |i| encs[i][1]), if dark { ", dark clip" } else { "" },
            real.map_or(String::new(), |r| format!(", length {dur:.1}s was wrong: {r:.1}s")), t0.elapsed().as_secs_f32()));
        if let Some(t) = crate::framesteps::clip_timing(ff(), tmp, 30) {
            log_line(&format!("shrink: frames {t}"));
        }
        if got <= limit && got > best {
            let _ = fs::remove_file(out);
            if let Err(e) = fs::rename(tmp, out) { return done(Err(err(e))); }
            best = got;
        }
        if got <= limit && got as f64 >= limit as f64 * FIT_LOW {
            break;   // close enough
        }
        if let Some(r) = real {
            dur = r;   // start again from the right length
            scale = 1.0;
            prev = None;
            continue;
        }
        // more bitrate didn't make it bigger: the encoder can't fill it (simple picture) - keep the best one
        if got <= limit && prev.is_some_and(|(pv, pg)| v_kbps > pv * 1.1 && (got as f64) < pg as f64 * 1.05) {
            break;
        }
        prev = Some((v_kbps, got));
        // next pass: scale the video bitrate by this pass's miss (video only - the audio lands where it's told)
        let a_bytes = a_kbps * 1000.0 / 8.0 * dur;
        let miss = ((aim - a_bytes) / (got as f64 - a_bytes).max(1.0)).clamp(0.25, 6.0);
        scale *= if got > limit { miss * 0.98 } else { miss };
    }
    if best > 0 { done(Ok((best, passes))) } else { done(Err(format!("could not get this clip under {mb} MB"))) }
}

/// test hook: ECHO_FIT_UNDER=0.25 gives the encoder a quarter of the bitrate (= an encoder that undershoots 4x)
#[cfg(test)]
fn fit_under() -> f64 {
    std::env::var("ECHO_FIT_UNDER").ok().and_then(|v| v.parse().ok()).unwrap_or(1.0)
}

#[cfg(not(test))]
fn fit_under() -> f64 {
    1.0
}

/// Set by the UI at start: Echo's video player decodes AV1 smoothly (in hardware). Without it Echo never makes AV1 files,
/// so PCs with older graphics cards never end up with clips that stutter.
pub static AV1_PLAYS: AtomicBool = AtomicBool::new(false);

static AV1_ENC: std::sync::OnceLock<Option<&'static str>> = std::sync::OnceLock::new();

/// The hardware AV1 encoder of this PC (Radeon RX 7000+, GeForce RTX 40+, Intel Arc), tested once with a tiny encode
/// that Echo's own ffmpeg must also be able to read back (thumbnails, editor, exports). None on Linux for now.
pub fn av1_encoder() -> Option<&'static str> {
    *AV1_ENC.get_or_init(|| {
        let tmp = std::env::temp_dir().join("echo_av1_test.mp4");
        // Windows: AMD AMF / NVIDIA NVENC / Intel QSV. Linux: VA-API (AMD RX 7000+, Intel Arc) and NVENC.
        // A real 10-frame test encode decides - cards without an AV1 encoder simply fail it and never see the option.
        let list: &[&str] = if cfg!(windows) { &["av1_amf", "av1_nvenc", "av1_qsv"] }
            else if cfg!(target_os = "linux") { &["av1_vaapi", "av1_nvenc"] } else { &[] };
        let dev = vaapi_device();
        for &enc in list {
            let mut cmd = ffmpeg();
            cmd.args(["-hide_banner", "-loglevel", "error", "-y"]);
            if enc == "av1_vaapi" {
                let Some(d) = dev.as_deref() else { continue };
                cmd.args(["-vaapi_device", d]);
            }
            cmd.args(["-f", "lavfi", "-i", "testsrc2=s=640x360:r=30", "-frames:v", "10"]);
            if enc == "av1_vaapi" { cmd.args(["-vf", "format=nv12,hwupload"]); } else { cmd.args(["-pix_fmt", "yuv420p"]); }
            let ok = cmd.args(["-c:v", enc, "-b:v", "1M", "-f", "mp4"]).arg(&tmp)
                .stdout(Stdio::null()).stderr(Stdio::null()).status().map_or(false, |s| s.success())
                && fs::metadata(&tmp).map_or(false, |m| m.len() > 0)
                && ffmpeg().args(["-hide_banner", "-loglevel", "error", "-i"]).arg(&tmp).args(["-f", "null", "-"])
                    .stdout(Stdio::null()).stderr(Stdio::null()).status().map_or(false, |s| s.success());
            let _ = fs::remove_file(&tmp);
            if ok {
                log_line(&format!("av1: hardware encoder {enc} works"));
                return Some(enc);
            }
        }
        log_line("av1: no hardware AV1 encoder - shrinking stays H.264");
        None
    })
}

/// AV1 is used only when the GPU encodes it AND the player decodes it in hardware.
pub fn av1_ready() -> bool {
    AV1_PLAYS.load(Ordering::Relaxed) && av1_encoder().is_some()
}

/// which clip file a cached Discord-size copy was made from (11 Nov 2026): full path + size + time
pub fn shrink_sig(src: &Path, meta: &fs::Metadata) -> String {
    let t = meta.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0, |d| d.as_secs());
    // "|keep-frames": copies made before AMD's frame skipping was turned off (5 Dec 2026) could be choppy - each is
    // made again once
    format!("{}|{}:{}|keep-frames", src.to_string_lossy(), meta.len(), t)
}

/// AV1 in MP4 without temporal delimiter (2) and padding (15) OBUs - older GStreamer (AppImage) choked on them
const AV1_PACK: &str = "filter_units=remove_types=2|15";

/// Linux GPU encoders (mesa av1_vaapi) write every AV1 frame as a FRAME_HEADER OBU + a TILE_GROUP OBU. The older
/// GStreamer in the AppImage (1.20) can't parse that ("already seen a frame header") and shows the clip black.
/// This rewrites each pair into one FRAME OBU (what software encoders write) INSIDE the MP4: every sample keeps its
/// exact length (the size field of the new OBU is padded to fill the bytes saved), so nothing else in the file moves,
/// and a stop half-way leaves a valid clip. Returns (frames merged, frames left as they were).
pub fn av1_merge_headers(path: &std::path::Path) -> Result<(u32, u32), String> {
    use std::io::{Read, Seek, SeekFrom, Write};
    let e = |x: std::io::Error| x.to_string();
    let mut f = std::fs::OpenOptions::new().read(true).write(true).open(path).map_err(e)?;
    let len = f.metadata().map_err(e)?.len();
    // top-level boxes -> moov
    let mut pos = 0u64;
    let mut moov: Option<Vec<u8>> = None;
    while pos + 8 <= len {
        let mut h = [0u8; 16];
        f.seek(SeekFrom::Start(pos)).map_err(e)?;
        f.read_exact(&mut h[..8]).map_err(e)?;
        let mut size = u32::from_be_bytes([h[0], h[1], h[2], h[3]]) as u64;
        let mut hl = 8u64;
        if size == 1 { f.read_exact(&mut h[8..16]).map_err(e)?; size = u64::from_be_bytes(h[8..16].try_into().unwrap()); hl = 16; }
        if size == 0 { size = len - pos; }
        if size < hl { return Err("broken mp4 box".into()); }
        if &h[4..8] == b"moov" {
            if size > 64 << 20 { return Err("moov too big".into()); }
            let mut b = vec![0u8; (size - hl) as usize];
            f.read_exact(&mut b).map_err(e)?;
            moov = Some(b);
            break;
        }
        pos = match pos.checked_add(size) { Some(p) => p, None => break };
    }
    let moov = moov.ok_or("no moov box")?;
    fn boxes(b: &[u8]) -> Vec<([u8; 4], &[u8])> {
        let mut v = Vec::new();
        let mut i = 0usize;
        while i + 8 <= b.len() {
            let mut size = u32::from_be_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]]) as usize;
            let t: [u8; 4] = b[i + 4..i + 8].try_into().unwrap();
            let mut hl = 8;
            if size == 1 && i + 16 <= b.len() { size = u64::from_be_bytes(b[i + 8..i + 16].try_into().unwrap()) as usize; hl = 16; }
            if size == 0 { size = b.len() - i; }
            if size < hl || size > b.len() - i { break; }
            v.push((t, &b[i + hl..i + size]));
            i += size;
        }
        v
    }
    fn child<'a>(b: &'a [u8], t: &[u8; 4]) -> Option<&'a [u8]> { boxes(b).into_iter().find(|(x, _)| x == t).map(|(_, c)| c) }
    let be32 = |b: &[u8], i: usize| -> Option<u64> { b.get(i..i + 4).map(|x| u32::from_be_bytes(x.try_into().unwrap()) as u64) };
    let mut samples: Vec<(u64, u64)> = Vec::new();   // (offset, size) of every AV1 video sample
    for (t, trak) in boxes(&moov) {
        if &t != b"trak" { continue; }
        let Some(stbl) = child(trak, b"mdia").and_then(|m| child(m, b"minf")).and_then(|m| child(m, b"stbl")) else { continue };
        // first sample entry must be av01 (stsd: version/flags 4, count 4, then entries)
        let Some(stsd) = child(stbl, b"stsd") else { continue };
        if stsd.get(12..16) != Some(b"av01") { continue; }
        let stsz = child(stbl, b"stsz").ok_or("no stsz")?;
        let fixed = be32(stsz, 4).ok_or("bad stsz")?;
        let count = be32(stsz, 8).ok_or("bad stsz")? as usize;
        let sizes: Vec<u64> = if fixed != 0 { vec![fixed; count] } else {
            (0..count).map(|i| be32(stsz, 12 + 4 * i)).collect::<Option<_>>().ok_or("bad stsz")?
        };
        let chunks: Vec<u64> = if let Some(c) = child(stbl, b"stco") {
            let n = be32(c, 4).ok_or("bad stco")? as usize;
            (0..n).map(|i| be32(c, 8 + 4 * i)).collect::<Option<_>>().ok_or("bad stco")?
        } else if let Some(c) = child(stbl, b"co64") {
            let n = be32(c, 4).ok_or("bad co64")? as usize;
            (0..n).map(|i| c.get(8 + 8 * i..16 + 8 * i).map(|x| u64::from_be_bytes(x.try_into().unwrap()))).collect::<Option<_>>().ok_or("bad co64")?
        } else { return Err("no chunk offsets".into()) };
        let stsc = child(stbl, b"stsc").ok_or("no stsc")?;
        let n = be32(stsc, 4).ok_or("bad stsc")? as usize;
        let runs: Vec<(u64, u64)> = (0..n).map(|i| Some((be32(stsc, 8 + 12 * i)?, be32(stsc, 12 + 12 * i)?))).collect::<Option<_>>().ok_or("bad stsc")?;
        let mut s = 0usize;
        for (ci, &off) in chunks.iter().enumerate() {
            let c1 = ci as u64 + 1;
            let per = runs.iter().rev().find(|(first, _)| *first <= c1).map(|r| r.1).unwrap_or(0);
            let mut o = off;
            for _ in 0..per {
                if s >= sizes.len() { break; }
                samples.push((o, sizes[s]));
                o = o.saturating_add(sizes[s]);
                s += 1;
            }
        }
        if s != sizes.len() { return Err("sample table doesn't add up".into()); }
        break;
    }
    if samples.is_empty() { return Err("no AV1 video track".into()); }
    // check every sample first: a cut-off / broken file is left completely untouched
    if samples.iter().any(|&(off, size)| size == 0 || size > 64 << 20 || off.checked_add(size).map_or(true, |end| end > len)) {
        return Err("sample outside the file".into());
    }
    let (mut merged, mut left) = (0u32, 0u32);
    let mut buf = Vec::new();
    for (off, size) in samples {
        if size == 0 || size > 64 << 20 || off.checked_add(size).map_or(true, |end| end > len) { return Err("sample outside the file".into()); }
        buf.resize(size as usize, 0);
        f.seek(SeekFrom::Start(off)).map_err(e)?;
        f.read_exact(&mut buf).map_err(e)?;
        let (m, l) = merge_sample(&mut buf);
        if m > 0 {
            f.seek(SeekFrom::Start(off)).map_err(e)?;
            f.write_all(&buf).map_err(e)?;
        }
        merged += m;
        left += l;
    }
    f.flush().map_err(e)?;
    Ok((merged, left))
}

/// one OBU in a sample: (type, header byte, extension byte?, payload start, payload end)
fn obu_list(b: &[u8]) -> Option<Vec<(u8, u8, Option<u8>, usize, usize)>> {
    let mut v = Vec::new();
    let mut i = 0usize;
    while i < b.len() {
        let h = b[i];
        let ext = h & 4 != 0;
        if h & 2 == 0 || h & 0x80 != 0 { return None; }   // no size field / forbidden bit: leave this sample alone
        let e = if ext { Some(*b.get(i + 1)?) } else { None };
        let mut j = i + 1 + ext as usize;
        let mut size = 0u64;
        for k in 0..8 {
            let x = *b.get(j)?;
            j += 1;
            size |= ((x & 0x7f) as u64) << (7 * k);
            if x & 0x80 == 0 { break; }
            if k == 7 { return None; }
        }
        let end = j.checked_add(size as usize)?;
        if end > b.len() { return None; }
        v.push(((h >> 3) & 15, h, e, j, end));
        i = end;
    }
    Some(v)
}

/// rewrites FRAME_HEADER + TILE_GROUP pairs of one sample into FRAME OBUs, same total length. (merged, left)
fn merge_sample(b: &mut Vec<u8>) -> (u32, u32) {
    let Some(obus) = obu_list(b) else { return (0, 0) };
    let mut out: Vec<u8> = Vec::with_capacity(b.len());
    let (mut merged, mut left) = (0u32, 0u32);
    let mut start = 0usize;   // where the current OBU starts in b
    let mut i = 0usize;
    while i < obus.len() {
        let (t, h, e, ps, pe) = obus[i];
        if t == 3 && i + 1 < obus.len() && obus[i + 1].0 == 4 {
            let (_, _, _, ts, te) = obus[i + 1];
            let span = te - start;   // bytes the two OBUs take now
            // frame header payload minus its trailing bits (a 1 bit + zeros) = header + byte_alignment
            let mut fh = b[ps..pe].to_vec();
            while fh.last() == Some(&0) { fh.pop(); }
            if let Some(&last) = fh.last() {
                let bit = last & last.wrapping_neg();
                if last == 0x80 { fh.pop(); } else { *fh.last_mut().unwrap() = last & !bit; }
            }
            let body = fh.len() + (te - ts);
            let hl = 1 + e.is_some() as usize;
            let l = span as i64 - hl as i64 - body as i64;   // bytes left for the size field
            if (1..=8).contains(&l) && (body as u64) < (1u64 << (7 * l as u32)) {
                out.push((h & !(15 << 3)) | (6 << 3) | 2);
                if let Some(x) = e { out.push(x); }
                for k in 0..l {
                    let x = ((body as u64 >> (7 * k)) & 0x7f) as u8;
                    out.push(if k + 1 < l { x | 0x80 } else { x });
                }
                out.extend_from_slice(&fh);
                out.extend_from_slice(&b[ts..te]);
                merged += 1;
            } else {
                out.extend_from_slice(&b[start..te]);
                left += 1;
            }
            start = te;
            i += 2;
            continue;
        }
        out.extend_from_slice(&b[start..pe]);
        start = pe;
        i += 1;
    }
    if out.len() != b.len() { return (0, merged + left); }   // never change a sample's length
    *b = out;
    (merged, left)
}

impl Recorder {
    /// Cut `start..end` (seconds) out of a clip.
    /// fast: stream copy (instant, snaps to the keyframe before `start`, every 2s).
    /// exact: re-encode (AMF, falls back to x264) for frame-accurate cuts.
    /// replace: overwrite the original instead of saving "<name> (trim).mp4".
    /// Re-encode a clip so it fits in `target_mb` megabytes (Discord upload limits). Returns the file to copy:
    /// the original when it already fits, otherwise a cached copy with the same name in .thumbs/discord/<mb>/.
    pub fn shrink_clip(&self, path: &str, target_mb: f64, progress: &dyn Fn(f64)) -> Result<String, String> {
        let src = PathBuf::from(path);
        let limit = (target_mb * 1_000_000.0) as u64;
        let src_meta = fs::metadata(&src).map_err(err)?;
        if src_meta.len() <= limit {
            return Ok(path.into());
        }
        let name = src.file_name().ok_or("bad clip path")?.to_owned();
        let dir = self.thumbs_dir().join("discord").join(format!("{}", target_mb.round() as u64));
        fs::create_dir_all(&dir).map_err(err)?;
        let out = dir.join(&name);
        // 11 Nov 2026: the copy is cached by file name only, so two clips with the same name in different folders
        // ("Clip 2026-11-11 18-00-00" in Valorant and in Apex Legends) shared it - Copy for Discord pasted the OTHER
        // clip. A copy is reused only when it was made from this exact file (path + size + time, like shareable's .sig).
        let sig = shrink_sig(&src, &src_meta);
        let sig_file = PathBuf::from(format!("{}.sig", out.to_string_lossy()));
        if let (Ok(m), Ok(sm)) = (fs::metadata(&out), src_meta.modified()) {
            // older copies could have broken (too dark) colours: only reuse ones tagged BT.709
            let colours_ok = hidden("ffprobe").args(["-v", "error", "-select_streams", "v:0", "-show_entries", "stream=color_space", "-of", "csv=p=0"])
                .arg(&out).output().map_or(false, |o| String::from_utf8_lossy(&o.stdout).trim() == "bt709");
            let same_src = fs::read_to_string(&sig_file).map_or(false, |s| s.trim() == sig);
            // fit-size: a copy far under the limit (made before 11 Nov 2026) is made again
            if m.len() > 0 && m.len() <= limit && m.len() as f64 >= limit as f64 * FIT_REUSE && m.modified().map_or(false, |t| t >= sm) && colours_ok && same_src {
                return Ok(out.to_string_lossy().into());   // made earlier
            }
        }
        let _ = fs::remove_file(&sig_file);
        // 11 Nov 2026: the length from the file itself, not the cached .dur - a stale, too long .dur
        // made the bitrate (and the copy) far too small
        let dur = probe_len(&src).or_else(|| self.thumb(path).ok().map(|t| t.duration)).unwrap_or(0.0);
        if dur <= 0.0 {
            return Err("could not read the clip length".into());
        }
        let (_w, h, audio) = self.probe(&src);
        let wm = |th: u32| self.watermark_graph("v0", "out", th);
        fit_to_size(&ffmpeg, &src, &shrink_tmp(&out), &out, limit, dur, h, audio, &FIT_ENCS, &wm, progress)?;
        let _ = fs::write(&sig_file, &sig);
        Ok(out.to_string_lossy().into())
    }

    /// shareable() with the conversion's progress (0..1, first called when converting starts - a cached copy calls
    /// it never) and a way to stop it (Err("Upload cancelled")).
    pub fn shareable_with(&self, path: &str, progress: &dyn Fn(f64), cancel: &dyn Fn() -> bool) -> Result<String, String> {
        if !is_av1(path) {
            return Ok(path.into());
        }
        let src = PathBuf::from(path);
        let dir = self.thumbs_dir().join("h264");
        fs::create_dir_all(&dir).map_err(err)?;
        let name = src.file_name().ok_or("bad clip path")?;
        let out = dir.join(h264_cache_name(self.rel_of(path).as_deref(), &name.to_string_lossy()));
        let sm = fs::metadata(&src).map_err(err)?;
        // the copy is named after the clip's place in the library (two "Clip_1.mp4" in different
        // folders shared one copy - the newer file's copy went out for both) and checked against the clip's size +
        // time (.sig), not only "newer than the clip"
        let sig = format!("{}:{}", sm.len(), sm.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0, |d| d.as_secs()));
        let sig_file = PathBuf::from(format!("{}.sig", out.to_string_lossy()));
        if let Ok(m) = fs::metadata(&out) {
            if m.len() > 0 && m.modified().ok() >= sm.modified().ok() && fs::read_to_string(&sig_file).map_or(false, |s| s.trim() == sig) {
                return Ok(out.to_string_lossy().into());
            }
        }
        let _ = fs::remove_file(&sig_file);
        let dur = self.thumb(path).map(|t| t.duration).unwrap_or(0.0);
        self.make_h264(&src, &out, dur, progress, cancel)?;
        let _ = fs::write(&sig_file, &sig);
        Ok(out.to_string_lossy().into())
    }

    /// The H.264 copy of AV1 clip `src` into `out` (shareable(), and a cloud-only clip fetched for its share link).
    /// `dur` = the clip's length (0 = ask ffprobe). Err("Upload cancelled") when `cancel` says so.
    pub(super) fn make_h264(&self, src: &Path, out: &Path, dur: f64, progress: &dyn Fn(f64), cancel: &dyn Fn() -> bool) -> Result<(), String> {
        let name = src.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
        let sm = fs::metadata(src).map_err(err)?;
        let dur = if dur > 0.0 { dur } else {
            hidden("ffprobe").args(["-v", "error", "-show_entries", "format=duration", "-of", "csv=p=0"]).arg(src).output().ok()
                .and_then(|o| String::from_utf8_lossy(&o.stdout).trim().parse::<f64>().ok()).unwrap_or(0.0)
        }.max(1.0);
        // H.264 needs about twice the bitrate of AV1 for the same quality
        let kbps = ((sm.len() as f64 * 8.0 / dur / 1000.0 - 192.0 * self.audio_tracks(&src.to_string_lossy()).max(1) as f64) * 2.0).clamp(4000.0, 60000.0) as u64;
        let b = format!("{kbps}k");
        let tmp = PathBuf::from(format!("{}.tmp", out.to_string_lossy()));
        let t0 = Instant::now();
        progress(0.0);
        // hw: the AV1 clip is decoded on the GPU too (faster-share-links, 11 Nov 2026: this ffmpeg decodes AV1 on the CPU
        // with libaom - 60 s for a 3 min clip, 33 s on the GPU, same file); the CPU is the fallback
        let run = |venc: &[&str], vaapi: bool, hw: bool| -> bool {
            if skip_enc(venc) || cancel() { return false; }
            let mut c = ffmpeg();
            c.args(["-hide_banner", "-loglevel", "error", "-progress", "pipe:1", "-nostats", "-y"]);
            if vaapi {
                let Some(d) = vaapi_device() else { return false };
                c.args(["-vaapi_device", &d]);
            }
            if hw { c.args(cloudsave::AMF_DEC); }
            c.arg("-i").arg(src).args(["-map", "0", "-c:a", "copy"]);
            if vaapi { c.args(["-vf", "format=nv12,hwupload"]); }
            c.args(venc).args(["-movflags", "+faststart", "-f", "mp4"]).arg(&tmp).stderr(Stdio::null());
            ffmpeg_watch(&mut c, dur, progress, cancel) && fs::metadata(&tmp).map_or(false, |m| m.len() > 0)
                && (!hw || cloudsave::video_secs(&tmp) >= cloudsave::video_secs(src) * 0.97)
        };
        // Linux: VA-API (AMD / Intel GPU) like Echo Cloud's copy (cloudsave.rs, constant QP 23 there too) - libx264 on
        // the CPU took 51 s for a 3 min 1080p clip, VA-API 31 s and 40 % smaller (10 Nov 2026)
        let amf = ["-c:v", "h264_amf", "-frame_skipping", "0", "-quality", "quality", "-b:v", &b, "-maxrate", &b];
        let ok = (cfg!(windows) && run(&amf, false, true)) || run(&amf, false, false)
            || run(&["-c:v", "h264_nvenc", "-preset", "p5", "-b:v", &b, "-maxrate", &b], false, false)
            || run(&["-c:v", "h264_qsv", "-b:v", &b, "-maxrate", &b], false, false)
            || (cfg!(target_os = "linux") && run(&["-c:v", "h264_vaapi", "-rc_mode", "CQP", "-qp", "23"], true, false))
            || run(&["-c:v", "libx264", "-preset", "veryfast", "-b:v", &b, "-maxrate", &b, "-bufsize", &b, "-pix_fmt", "yuv420p"], false, false);
        if cancel() {
            let _ = fs::remove_file(&tmp);
            log_line(&format!("av1: H.264 copy of {name} stopped (cancelled)"));
            return Err("Upload cancelled".into());
        }
        if !ok {
            let _ = fs::remove_file(&tmp);
            return Err("Couldn't make a playable copy of this AV1 clip - see the log".into());
        }
        let _ = fs::remove_file(out);
        fs::rename(&tmp, out).map_err(err)?;
        progress(1.0);
        log_line(&format!("av1: H.264 copy of {name} for sharing in {:.0}s", t0.elapsed().as_secs_f32()));
        Ok(())
    }

    /// Make a clip smaller in place: re-encode the video at `factor` of its bitrate (all audio tracks kept, length unchanged).
    /// av1: use the GPU's AV1 encoder when av1_ready() (same quality at `factor` 0.5); the cloud copy then stays H.264.
    pub fn compress_clip(&self, path: &str, factor: f64, av1: bool, progress: &dyn Fn(f64)) -> Result<(u64, u64), String> {
        let src = PathBuf::from(path);
        if !self.is_clip(&src) {
            return Err("not an Echo clip".into());
        }
        // AV1 already: converting again gains nothing, and H.264 at half its bitrate would look much worse
        if is_av1(path) {
            return Err("This clip is already AV1 - it's as small as it gets".into());
        }
        let before = fs::metadata(&src).map_err(err)?.len();
        let mtime = fs::metadata(&src).and_then(|m| m.modified()).ok();
        let dur = self.thumb(path)?.duration.max(1.0);
        let kbps = ((before as f64 * 8.0 / dur / 1000.0 - 192.0 * self.audio_tracks(path).max(1) as f64) * factor.clamp(0.1, 0.9)).max(800.0) as u64;
        let b = format!("{kbps}k");
        let tmp = src.with_extension("compress.tmp");
        let t0 = Instant::now();
        // ffmpeg reports "out_time_us=<microseconds>" on stdout while encoding -> progress 0..1
        let run = |venc: &[&str]| -> bool {
            if skip_enc(venc) { return false; }
            progress(0.0);
            let child = ffmpeg().args(["-hide_banner", "-loglevel", "error", "-y", "-i"]).arg(&src)
                .args(["-map", "0", "-c:a", "copy"]).args(venc)
                .args(["-movflags", "+faststart", "-progress", "pipe:1", "-nostats", "-f", "mp4"]).arg(&tmp)
                .stdout(Stdio::piped()).stderr(Stdio::null()).spawn();
            let Ok(mut child) = child else { return false };
            if let Some(out) = child.stdout.take() {
                use std::io::BufRead;
                for line in std::io::BufReader::new(out).lines().map_while(Result::ok) {
                    if let Some(v) = line.strip_prefix("out_time_us=").and_then(|v| v.trim().parse::<f64>().ok()) {
                        progress((v / 1e6 / dur).clamp(0.0, 1.0));
                    }
                }
            }
            child.wait().map_or(false, |s| s.success()) && fs::metadata(&tmp).map_or(false, |m| m.len() > 0)
        };
        let enc = if av1 && av1_ready() { av1_encoder() } else { None };
        let peak = format!("{}k", kbps * 3 / 2);
        // factor 0 = "steady quality": calm clips shrink a lot, busy ones less, every clip looks about the same
        // (auto shrink of old clips). The ceiling is the clip's own bitrate, so nothing gets bigger.
        let quality = factor <= 0.0 && enc.is_none();
        let orig = format!("{}k", (before as f64 * 8.0 / dur / 1000.0) as u64);
        let orig2 = format!("{}k", (before as f64 * 16.0 / dur / 1000.0) as u64);
        let ok = if quality {
            run(&["-c:v", "h264_amf", "-frame_skipping", "0", "-quality", "quality", "-rc", "qvbr", "-qvbr_quality_level", "27", "-b:v", &orig, "-maxrate", &orig])
                || run(&["-c:v", "h264_nvenc", "-preset", "p5", "-rc", "vbr", "-cq", "27", "-b:v", "0", "-maxrate", &orig, "-bufsize", &orig2])
                || run(&["-c:v", "h264_qsv", "-global_quality", "27"])
                || run(&["-c:v", "libx264", "-preset", "veryfast", "-crf", "24", "-maxrate", &orig, "-bufsize", &orig2, "-pix_fmt", "yuv420p"])
        } else { match enc {
            // AV1_PACK: no temporal delimiters / padding OBUs in the MP4 (as the AV1-in-MP4 spec asks) - older GStreamer
            // (the AppImage) showed such clips black
            Some("av1_amf") => run(&["-c:v", "av1_amf", "-skip_frame", "0", "-quality", "quality", "-rc", "vbr_peak", "-b:v", &b, "-maxrate", &peak, "-pix_fmt", "yuv420p", "-bsf:v", AV1_PACK]),
            Some("av1_nvenc") => run(&["-c:v", "av1_nvenc", "-preset", "p5", "-rc", "vbr", "-b:v", &b, "-maxrate", &peak, "-pix_fmt", "yuv420p", "-bsf:v", AV1_PACK]),
            // Linux VA-API: frames go up to the GPU (format=nv12,hwupload); peak-limited VBR like the others
            Some("av1_vaapi") => { let dev = vaapi_device().unwrap_or_else(|| "/dev/dri/renderD128".into());
                run(&["-vaapi_device", &dev, "-vf", "format=nv12,hwupload", "-c:v", "av1_vaapi", "-rc_mode", "VBR", "-b:v", &b, "-maxrate", &peak, "-bsf:v", AV1_PACK]) }
            Some(e) => run(&["-c:v", e, "-b:v", &b, "-maxrate", &peak, "-pix_fmt", "yuv420p", "-bsf:v", AV1_PACK]),
            None => run(&["-c:v", "h264_amf", "-frame_skipping", "0", "-quality", "quality", "-b:v", &b, "-maxrate", &b])
                || run(&["-c:v", "h264_nvenc", "-preset", "p5", "-b:v", &b, "-maxrate", &b])
                || run(&["-c:v", "h264_qsv", "-b:v", &b, "-maxrate", &b])
                || run(&["-c:v", "libx264", "-preset", "veryfast", "-b:v", &b, "-maxrate", &b, "-bufsize", &b]),
        } };
        let after = fs::metadata(&tmp).map(|m| m.len()).unwrap_or(0);
        // steady quality: not worth replacing the clip for less than 15% saved
        if !ok || after == 0 || after >= before || (quality && after as f64 > before as f64 * 0.85) {
            let _ = fs::remove_file(&tmp);
            return Err(if ok { "It's already about as small as it gets".into() } else { "Couldn't re-encode the clip - see the log".into() });
        }
        fs::rename(&tmp, &src).map_err(err)?;
        // Linux GPU AV1 (av1_vaapi) writes split frame headers that the AppImage's player can't read - merge them now
        // and mark the clip so av1_repack doesn't look at it again
        if cfg!(target_os = "linux") && enc.is_some() {
            match av1_merge_headers(&src) {
                Ok((m, l)) => { if m > 0 || l > 0 { log_line(&format!("compress: AV1 frame headers merged ({m} frames, {l} left)")); } }
                Err(e) => log_line(&format!("compress: merging AV1 frame headers failed ({e})")),
            }
            if let (Some(stem), Ok(n)) = (src.file_stem(), fs::metadata(&src).map(|m| m.len())) {
                let _ = fs::write(self.thumbs_dir().join(format!("{}.av1fix.{n}", stem.to_string_lossy())), b"");
            }
        }
        // keep its date so it stays in place in the library
        if let (Some(t), Ok(f)) = (mtime, fs::File::options().write(true).open(&src)) {
            let _ = f.set_modified(t);
        }
        if let Some(stem) = src.file_stem() {
            let stem = stem.to_string_lossy();
            for x in ["strip.jpg", "strip2.jpg", "strip3.jpg", "levels.json", "a1.m4a", "a2.m4a", "a3.m4a", "a4.m4a", "a5.m4a"] {
                let _ = fs::remove_file(self.thumbs_dir().join(format!("{stem}.{x}")));
            }
        }
        log_line(&format!("compress: {} MB -> {} MB{} in {:.0}s", before / 1_000_000, after / 1_000_000,
            if enc.is_some() { " (AV1)" } else { "" }, t0.elapsed().as_secs_f32()));
        // AV1: the cloud keeps its copy, so its size isn't this file's any more - remembered as the same clip, or it
        // looked cloud-only and "Download" put the cloud's mix-only 1080p copy over it (16 Dec 2026, bug hunt C2)
        if enc.is_some() {
            if let (Some(rel), Ok(now)) = (self.rel_of(path), fs::metadata(&src).map(|m| m.len())) {
                let held = super::statelock::hold();
                let mut st = self.cloud_state();
                if let Some(c) = st.files.iter().find(|f| f.rel == rel).map(|f| f.size).filter(|&c| self.same_clip(&st, &rel, c, before)) {
                    st.smaller.insert(rel.clone(), [c, now]);
                    self.save_cloud_state(&st);
                }
                drop(held);
            }
        }
        // the cloud copy gets the smaller version too - but not AV1: the cloud copy stays H.264 so links play everywhere
        if self.cloud_on() && enc.is_none() {
            if let Some(rel) = self.rel_of(path) {
                if self.cloud_state().files.iter().any(|f| f.rel == rel) {
                    let _ = self.cloud_upload(path);
                }
            }
        }
        Ok((before, after))
    }

    /// Shrinks clips older than `days` (not favourites, each only once) to about half their size.
    /// `keep_going` is checked between clips (stops when you are back / a game starts).
    pub fn shrink_old_clips(&self, days: u32, keep_going: impl Fn() -> bool) -> u32 {
        let list = self.thumbs_dir().join("shrunk.json");
        let mut done: std::collections::BTreeSet<String> = fs::read_to_string(&list).ok()
            .and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default();
        let favs = self.favorites();
        let cutoff = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
            .saturating_sub(days.max(1) as u64 * 86400);
        let mut n = 0;
        let mut old: Vec<ClipInfo> = self.list_clips().into_iter()
            .filter(|c| c.modified < cutoff && !favs.contains(&c.name) && !done.contains(&c.path)).collect();
        old.sort_by_key(|c| std::cmp::Reverse(c.size));
        for c in old {
            if !keep_going() {
                break;
            }
            // AV1 PCs: AV1 at half the bitrate (same quality); others: H.264 at steady quality
            let av1 = self.settings().shrink_av1 && av1_ready();
            match self.compress_clip(&c.path, if av1 { 0.5 } else { 0.0 }, av1, &|_| {}) {
                Ok(_) => n += 1,
                Err(e) => log_line(&format!("shrink: skipped {} ({e})", c.name)),
            }
            done.insert(c.path.clone());
            let _ = fs::write(&list, serde_json::to_string(&done).unwrap_or_default());
        }
        if n > 0 {
            log_line(&format!("shrink: {n} old clips made smaller"));
        }
        n
    }
}

#[cfg(test)]
mod fit_size_tests {
    use super::*;

    /// 11 Nov 2026: real Discord copies of every .mp4 in ECHO_FIT_DIR (scratch copies, never the real clips)
    /// for every size in ECHO_FIT_MB (default 20,50,100) with AMF and x264; prints a table, checks 85-100 %.
    /// cargo test -p echo-core --release --lib fit_real_clips -- --ignored --nocapture
    #[test]
    #[ignore]
    fn fit_real_clips() {
        let Ok(dir) = std::env::var("ECHO_FIT_DIR") else { return };
        let mbs: Vec<f64> = std::env::var("ECHO_FIT_MB").unwrap_or("20,50,100".into()).split(',').filter_map(|x| x.trim().parse().ok()).collect();
        let encs: Vec<(&str, usize)> = std::env::var("ECHO_FIT_ENC").unwrap_or("amf,x264".into()).split(',')
            .filter_map(|e| match e.trim() { "amf" => Some(("amf", 0)), "nvenc" => Some(("nvenc", 1)), "qsv" => Some(("qsv", 2)), "vaapi" => Some(("vaapi", 3)), "x264" => Some(("x264", 4)), _ => None }).collect();
        let out_dir = Path::new(&dir).join("out");
        let _ = fs::create_dir_all(&out_dir);
        let mut clips: Vec<PathBuf> = fs::read_dir(&dir).unwrap().flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|x| x == "mp4")).collect();
        clips.sort();
        println!("| clip | source | length | target | encoder | result | % of target | passes | time |");
        println!("|---|---|---|---|---|---|---|---|---|");
        let mut bad = vec![];
        for src in &clips {
            let len = fs::metadata(src).unwrap().len();
            let dur = probe_len(src).unwrap();
            // ECHO_FIT_DURX=4: pretend the clip is 4x as long (a stale length / an encoder that undershoots 4x)
            let dur_x: f64 = std::env::var("ECHO_FIT_DURX").ok().and_then(|v| v.parse().ok()).unwrap_or(1.0);
            let o = hidden("ffprobe").args(["-v", "error", "-show_entries", "stream=codec_type,height", "-of", "csv=p=0"]).arg(src).output().unwrap();
            let s = String::from_utf8_lossy(&o.stdout).to_string();
            let h = s.lines().find_map(|l| l.strip_prefix("video,").and_then(|v| v.trim().parse().ok())).unwrap_or(1080);
            let audio = s.lines().any(|l| l.starts_with("audio"));
            let name = src.file_name().unwrap().to_string_lossy().to_string();
            for &mb in &mbs {
                let limit = (mb * 1e6) as u64;
                if len <= limit {
                    println!("| {name} | {:.1} MB | {dur:.0} s | {mb} MB | - | fits, copied as is | - | 0 | - |", len as f64 / 1e6);
                    continue;
                }
                for &(en, i) in &encs {
                    let out = out_dir.join(format!("{en}-{mb}-{name}"));
                    let t = Instant::now();
                    let r = fit_to_size(&ffmpeg, src, &out_dir.join("t.tmp"), &out, limit, dur * dur_x, h, audio, &FIT_ENCS[i..=i], &|_| None, &|_| {});
                    let secs = t.elapsed().as_secs_f32();
                    match r {
                        Ok((got, passes)) => {
                            let pct = got as f64 * 100.0 / limit as f64;
                            println!("| {name} | {:.1} MB | {dur:.0} s | {mb} MB | {en} | {:.2} MB | {pct:.1} % | {passes} | {secs:.0} s |", len as f64 / 1e6, got as f64 / 1e6);
                            if !(85.0..=100.0).contains(&pct) { bad.push(format!("{name} {mb} {en}: {pct:.1} %")); }
                        }
                        Err(e) => {
                            println!("| {name} | {:.1} MB | {dur:.0} s | {mb} MB | {en} | ERROR {e} | - | - | {secs:.0} s |", len as f64 / 1e6);
                            bad.push(format!("{name} {mb} {en}: {e}"));
                        }
                    }
                    let _ = fs::remove_file(&out);
                }
            }
        }
        assert!(bad.is_empty(), "outside 85-100 %: {bad:?}");
    }
}

#[cfg(test)]
mod av1_upload_tests {
    use super::*;

    #[test]
    fn h264_copy_is_named_after_the_clips_place() {
        // two "Clip_1.mp4" in different folders must not share one H.264 copy
        assert_eq!(h264_cache_name(Some("Valorant/Clip_1.mp4"), "Clip_1.mp4"), "Valorant~Clip_1.mp4");
        assert_eq!(h264_cache_name(Some("Minecraft/Clip_1.mp4"), "Clip_1.mp4"), "Minecraft~Clip_1.mp4");
        assert_eq!(h264_cache_name(None, "Clip_1.mp4"), "Clip_1.mp4");
    }

    /// ffmpeg_watch: progress goes up to ~1 on a generated 4 s video, and cancel stops it. Skipped without ffmpeg.
    #[test]
    fn ffmpeg_watch_reports_progress_and_cancels() {
        if hidden("ffmpeg").arg("-version").output().map_or(true, |o| !o.status.success()) { return; }
        let dir = std::env::temp_dir().join(format!("echo-av1-test-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let out = dir.join("t.mp4");
        // -re: reads the generated video in real time, so the 200 ms polls see it move
        let cmd = |secs: &str| {
            let mut c = hidden("ffmpeg");
            c.args(["-hide_banner", "-loglevel", "error", "-progress", "pipe:1", "-nostats", "-y", "-re", "-f", "lavfi", "-i"])
                .arg(format!("testsrc=size=320x240:rate=30:duration={secs}"))
                .args(["-c:v", "libx264", "-preset", "ultrafast", "-f", "mp4"]).arg(&out).stderr(Stdio::null());
            c
        };
        let last = std::cell::Cell::new(0.0f64);
        let ok = ffmpeg_watch(&mut cmd("2"), 2.0, &|f| last.set(last.get().max(f)), &|| false);
        assert!(ok, "ffmpeg failed");
        assert!(fs::metadata(&out).map_or(0, |m| m.len()) > 0);
        // the last progress line may land after the final poll: well on the way is enough
        assert!(last.get() > 0.3 && last.get() <= 1.0, "progress {}", last.get());
        let t0 = Instant::now();
        let ok = ffmpeg_watch(&mut cmd("600"), 600.0, &|_| {}, &|| t0.elapsed() > Duration::from_millis(300));
        assert!(!ok, "cancel didn't stop ffmpeg");
        assert!(t0.elapsed() < Duration::from_secs(10));
        let _ = fs::remove_dir_all(&dir);
        eprintln!("progress seen: {:.2}", last.get());
    }
}

#[cfg(test)]
mod shrink_tmp_tests {
    use std::path::Path;

    /// 16 Dec 2026: two clips' Discord copies never share a temp file (all used .thumbs/discord/<mb>/shrinking.tmp)
    #[test]
    fn two_shrinks_use_their_own_tmp() {
        let d = Path::new("/c/.thumbs/discord/10");
        let (a, b) = (super::shrink_tmp(&d.join("CS2 a (Echo).mp4")), super::shrink_tmp(&d.join("CS2 b (Echo).mp4")));
        assert_ne!(a, b);
        assert_eq!(a.parent(), Some(d), "next to the copy, where the old one was");
        assert!(a.to_string_lossy().ends_with(".shrinking.tmp"));
    }

    /// Real ffmpeg (skipped without one): a watermark in a folder with an apostrophe and a colon (C:\Users\O'Brien) loads
    #[test]
    fn ff_path_escapes_an_apostrophe() {
        use std::process::Command;
        // 18 Dec 2026: Windows reads "c:x O'Brien" as a drive-relative path (C: + x O'Brien): join() replaced the temp
        // folder, the files landed in the crate folder and remove_dir_all(parent) wiped it. On Windows the temp path
        // already has a colon (C:\...); elsewhere the folder can keep the colon in its name.
        let root = std::env::temp_dir().join(format!("echo-ffpath-{}", std::process::id()));
        let d = root.join(if cfg!(windows) { "x O'Brien" } else { "c:x O'Brien" });
        let _ = std::fs::create_dir_all(&d);
        let wm = d.join("wm.png");
        let made = Command::new("ffmpeg").args(["-v", "error", "-y", "-f", "lavfi", "-i", "color=red:s=32x32:r=2", "-frames:v", "3", "-plays", "0", "-f", "apng"]).arg(&wm)
            .output().is_ok_and(|o| o.status.success());
        if !made {
            eprintln!("no ffmpeg here - skipped");
            let _ = std::fs::remove_dir_all(&root);
            return;
        }
        let graph = format!("color=black:s=64x64:d=1[v];movie='{}':f=apng[l];[v][l]overlay", crate::recorder::ff_path(&wm));
        let o = Command::new("ffmpeg").args(["-v", "error", "-filter_complex", &graph, "-frames:v", "1", "-f", "null", "-"]).output().unwrap();
        let _ = std::fs::remove_dir_all(&root);
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        assert_eq!(crate::recorder::ff_path(Path::new("C:\\Users\\x.png")), "C\\:/Users/x.png", "the drive colon as before");
    }
}
