//! Auto captions: whisper.cpp and its speech model (downloaded on first use - the Windows release with the Visual C++
//! runtime, a Linux build), finding where someone speaks, and whisper's JSON turned into words with their times
//! (`transcribe`). A child module of recorder.rs: the same `impl Recorder`, and it sees the recorder's private helpers.

use super::*;

/// One spoken word with its time in the SOURCE clip (seconds).
#[derive(Serialize, Clone)]
pub struct Word {
    pub text: String,
    pub start: f64,
    pub end: f64,
}

fn whisper_dir() -> PathBuf {
    crate::settings::data_dir().join("whisper")
}

/// whisper.cpp needs the Microsoft Visual C++ runtime, which Windows LTSC doesn't include.
fn ensure_vc_runtime() -> Result<(), String> {
    #[cfg(windows)]
    {
        let sys = PathBuf::from(std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into())).join("System32");
        let missing: Vec<&str> = ["msvcp140.dll", "vcruntime140_1.dll", "vcomp140.dll"]
            .into_iter().filter(|d| !sys.join(d).exists()).collect();
        if missing.is_empty() {
            return Ok(());
        }
        log_line(&format!("captions: Visual C++ runtime missing ({}), installing", missing.join(", ")));
        let exe = whisper_dir().join("vc_redist.x64.exe");
        if !exe.exists() {
            download("https://aka.ms/vs/17/release/vc_redist.x64.exe", &exe)
                .map_err(|e| format!("Couldn't download the Microsoft Visual C++ runtime ({e})"))?;
        }
        // needs admin: Windows shows one permission prompt
        let code = crate::winutil::run_elevated(&exe.to_string_lossy(), "/install /quiet /norestart", true).unwrap_or(-1);
        log_line(&format!("captions: vc_redist exit code {code}"));
        // 0 = ok, 3010 = ok (restart recommended), 1638 = newer version already installed
        if ![0, 3010, 1638].contains(&code) && !sys.join("msvcp140.dll").exists() {
            return Err("The Microsoft Visual C++ runtime wasn't installed (the permission prompt was declined?)".into());
        }
    }
    Ok(())
}

/// whisper.cpp command-line tool, downloaded the first time captions are used.
fn whisper_cli() -> Result<PathBuf, String> {
    if let Ok(p) = std::env::var("CLIPPER_WHISPER_CLI") {
        return Ok(PathBuf::from(p));
    }
    #[cfg(not(windows))]
    {
        // Linux: a whisper-cli already on the system (or downloaded before), else Echo's own build from the
        // echoclip release (Fedora's whisper-cpp package has only the library, no command-line tool)
        if let Some(p) = linux_whisper() {
            return Ok(p);
        }
        if crate::linuxutil::in_flatpak() { return Err("Speech recognition is missing from this Echo build".into()); }
        return linux_whisper_download();
    }
    #[allow(unreachable_code)]
    let dir = whisper_dir();
    // prefer whisper-cli.exe: in new releases main.exe is only a stub that says "renamed" and exits
    let find = |d: &Path| find_file(d, &["whisper-cli.exe"]).or_else(|| find_file(d, &["main.exe"]));
    if let Some(p) = find(&dir) {
        return Ok(p);
    }
    fs::create_dir_all(&dir).map_err(err)?;
    let zip = dir.join("whisper.zip");
    // pinned + fingerprint-checked ("latest" can't be checked)
    let urls = ["https://github.com/ggml-org/whisper.cpp/releases/download/v1.9.2/whisper-bin-x64.zip"];
    let mut last = String::new();
    for u in urls {
        match download_checked(u, &zip, "sha256:49dcc16de826f20bd53d44f947a1ae49dfa81f86cad67a64d80820cb192d674a") {
            Ok(()) => {
                log_line(&format!("captions: downloaded {u}"));
                last.clear();
                break;
            }
            Err(e) => last = e,
        }
    }
    if !last.is_empty() {
        return Err(format!("Couldn't download the speech tool ({last})"));
    }
    let ok = unzip_to(&zip, &dir).map_err(|e| log_line(&format!("unpack failed: {e}"))).is_ok();
    let _ = fs::remove_file(&zip);
    if !ok {
        return Err("couldn't unpack the speech tool".into());
    }
    find(&dir).ok_or_else(|| "speech tool not found after download".into())
}

/// Download Echo's whisper-cli (built by the public repo's Linux job, release file whisper-cli-x86_64-linux) into
/// the whisper folder, checked against GitHub's SHA-256 of the file.
#[cfg(not(windows))]
fn linux_whisper_download() -> Result<PathBuf, String> {
    if !cfg!(target_arch = "x86_64") { return Err("Speech recognition isn't available for this processor yet".into()); }
    let dir = whisper_dir();
    fs::create_dir_all(&dir).map_err(err)?;
    let exe = dir.join("whisper-cli");
    log_line("captions: downloading whisper-cli (Echo's Linux build)");
    let v = crate::net::get_json("https://api.github.com/repos/Resister0/echoclip/releases/latest")
        .map_err(|e| { log_line(&format!("captions: {e}")); "Couldn't reach GitHub to get the speech tool".to_string() })?;
    let asset = v["assets"].as_array().into_iter().flatten()
        .find(|a| a["name"].as_str() == Some("whisper-cli-x86_64-linux"))
        .ok_or("The speech tool isn't in the newest Echo release yet - try again after the next update")?;
    let url = asset["browser_download_url"].as_str().unwrap_or_default().to_string();
    let digest = asset["digest"].as_str().unwrap_or_default().to_string();
    if digest.is_empty() { return Err("GitHub gave no fingerprint for the speech tool - try again later".into()); }
    let tmp = dir.join("whisper-cli.download");
    download_checked(&url, &tmp, &digest).map_err(|e| format!("Couldn't download the speech tool ({e})"))?;
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&tmp, fs::Permissions::from_mode(0o755)).map_err(err)?;
    }
    fs::rename(&tmp, &exe).map_err(err)?;
    log_line(&format!("captions: downloaded {url}"));
    Ok(exe)
}

/// The ggml file of a speech model: "base" / "small" (Auto captions), "tiny.en" / "base.en" (Echo Clip It, 18 Dec
/// 2026; "tiny.en-q8_0" = the compressed copy Echo Clip It downloads, about half the size and faster on the CPU).
fn whisper_model(name: &str) -> Result<PathBuf, String> {
    if let Ok(p) = std::env::var("CLIPPER_WHISPER_MODEL") {
        return Ok(PathBuf::from(p));
    }
    let name = match name {
        "small" => "small",
        "tiny.en" => "tiny.en",
        "tiny.en-q8_0" => "tiny.en-q8_0",
        "base.en" => "base.en",
        "base-q8_0" => "base-q8_0",
        _ => "base",
    };
    let dir = whisper_dir().join("models");
    fs::create_dir_all(&dir).map_err(err)?;
    let f = dir.join(format!("ggml-{name}.bin"));
    if !f.exists() {
        // checksums as published in whisper.cpp's models/README.md (SHA-1), q8_0 by Hugging Face's file hash (SHA-256)
        let want = match name {
            "small" => "sha1:55356645c2b361a969dfd0ef2c5a50d530afd8d5",
            "tiny.en" => "sha1:c78c86eb1a8faa21b369bcd33207cc90d64ae9df",
            "tiny.en-q8_0" => "sha256:5bc2b3860aa151a4c6e7bb095e1fcce7cf12c7b020ca08dcec0c6d018bb7dd94",
            "base.en" => "sha1:137c40403d78fd54d454da0f9bd998f78703390c",
            "base-q8_0" => "sha256:c577b9a86e7e048a0b7eada054f4dd79a56bbfa911fbdacf900ac5b567cbb7d9",
            _ => "sha1:465707469ff3a37a2b9b8d8f89f2f99de7299dac",
        };
        download_checked(&format!("https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-{name}.bin"), &f, want)
            .map_err(|e| format!("Couldn't download the speech model ({e})"))?;
        log_line(&format!("captions: downloaded model {name}"));
    }
    Ok(f)
}

/// Is everything for captions already downloaded? (so the UI can warn about the first-time download)
/// whisper.cpp's command-line tool on PATH (Linux packages name it differently).
#[cfg(not(windows))]
fn linux_whisper() -> Option<PathBuf> {
    let path = std::env::var_os("PATH").unwrap_or_default();
    for name in ["whisper-cli", "whisper-cpp", "whisper.cpp", "whisper-cpp-cli"] {
        for d in std::env::split_paths(&path).chain([PathBuf::from("/usr/bin"), PathBuf::from("/usr/local/bin")]) {
            let f = d.join(name);
            if f.is_file() {
                return Some(f);
            }
        }
    }
    // other package names: any whisper*cli* in /usr/bin
    if let Ok(rd) = fs::read_dir("/usr/bin") {
        for e in rd.flatten() {
            let n = e.file_name().to_string_lossy().to_lowercase();
            if n.starts_with("whisper") && n.contains("cli") {
                return Some(e.path());
            }
        }
    }
    find_file(&whisper_dir(), &["whisper-cli"])
}

pub fn captions_ready(model: &str) -> bool {
    let m = match model {
        "small" => "small",
        "tiny.en" => "tiny.en",
        "tiny.en-q8_0" => "tiny.en-q8_0",
        "base.en" => "base.en",
        "base-q8_0" => "base-q8_0",
        _ => "base",
    };
    #[cfg(not(windows))]
    let tool = linux_whisper().is_some();
    #[cfg(windows)]
    let tool = find_file(&whisper_dir(), &["whisper-cli.exe", "main.exe"]).is_some();
    tool
        && whisper_dir().join("models").join(format!("ggml-{m}.bin")).exists()
}

// ---------- Echo Clip It: "Echo clip it" / "Echo clip that" (voicecmd.rs, 18 Dec 2026) ----------
// 19 Dec 2026: every UI language gets its own phrase and speech language. English keeps tiny.en-q8_0 (~45 MB, fast);
// the other 20 languages use the multilingual base-q8_0 (~82 MB) with -l <code>, still about 2 s per short phrase.

/// Echo Clip It's speech language: one of Echo's 20 non-English UI codes, or "en" (also for anything unknown -
/// the English command keeps working in every language).
pub fn voice_lang(lang: &str) -> &'static str {
    match lang {
        "cs" => "cs", "da" => "da", "de" => "de", "es" => "es", "fo" => "fo", "fr" => "fr", "hu" => "hu",
        "it" => "it", "ja" => "ja", "lt" => "lt", "lv" => "lv", "nl" => "nl", "no" => "no", "pl" => "pl",
        "pt" => "pt", "ru" => "ru", "sv" => "sv", "tr" => "tr", "uk" => "uk", "vi" => "vi",
        _ => "en",
    }
}

/// Echo Clip It's model for that language: tiny.en-q8_0 for English (compressed to 8 bits, ~44 MB instead of ~78 MB
/// and about a fifth less CPU), base-q8_0 for the other languages (multilingual, ~82 MB). It runs at below-normal
/// priority on at most two threads, so a game never waits for it.
pub fn voice_model(lang: &str) -> &'static str {
    if voice_lang(lang) == "en" { "tiny.en-q8_0" } else { "base-q8_0" }
}

/// Echo Clip It: the speech tool and the model for `lang` are both here (nothing to download).
pub fn voice_ready(lang: &str) -> bool {
    let tool = if let Ok(p) = std::env::var("CLIPPER_WHISPER_CLI") {
        PathBuf::from(p).is_file()
    } else {
        #[cfg(not(windows))]
        { linux_whisper().is_some() }
        #[cfg(windows)]
        { find_file(&whisper_dir(), &["whisper-cli.exe", "main.exe"]).is_some() }
    };
    let model = if let Ok(p) = std::env::var("CLIPPER_WHISPER_MODEL") {
        PathBuf::from(p).is_file()
    } else {
        let name = voice_model(lang);
        whisper_dir().join("models").join(format!("ggml-{name}.bin")).is_file()
    };
    tool && model
}

/// Echo Clip It: downloads whisper.cpp and the model for `lang` the first time the switch is turned on (or the
/// test button is used). One download at a time, even if the test and the switch ask together.
pub fn voice_prepare(lang: &str) -> Result<(), String> {
    static ONE_AT_A_TIME: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _one = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    whisper_cli()?;
    whisper_model(voice_model(lang))?;
    Ok(())
}

/// Echo Clip It: what was said in one short utterance (16 kHz mono), heard as `lang` (English with tiny.en-q8_0,
/// the other languages with the multilingual base-q8_0). The text is never logged: only the command matcher
/// (voicecmd.rs) reads it. Temporary files carry this process' id so two Echos don't clash.
pub fn voice_hear(pcm: &[i16], lang: &str) -> Result<String, String> {
    let lang = voice_lang(lang);
    if !voice_ready(lang) {
        return Err("speech recognition isn't ready yet".into());
    }
    let cli = whisper_cli()?;
    let model = whisper_model(voice_model(lang))?;
    ensure_vc_runtime()?;
    let mut pcm = pcm.to_vec();
    pcm.resize(pcm.len().max(24000), 0); // whisper wants at least about 1.5 s
    let base = std::env::temp_dir().join(format!("clipper_voicecmd_{}", std::process::id()));
    let wav = base.with_extension("wav");
    let json = base.with_extension("json");
    write_wav16(&wav, &pcm, 16000)?;
    let _ = fs::remove_file(&json);
    let threads = std::thread::available_parallelism().map(|n| n.get().min(2)).unwrap_or(1).to_string();
    let mut cmd = hidden(&cli.to_string_lossy());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000 | 0x0000_4000); // CREATE_NO_WINDOW | BELOW_NORMAL_PRIORITY_CLASS
    }
    let run = cmd
        .current_dir(cli.parent().unwrap_or(Path::new(".")))
        .args(["-m"]).arg(&model).args(["-f"]).arg(&wav)
        .args(["-l", lang, "-ml", "1", "-sow", "-sns", "-mc", "0", "-oj", "-t", &threads, "-of"]).arg(&base)
        .stdout(Stdio::piped()).stderr(Stdio::piped()).output();
    let _ = fs::remove_file(&wav);
    let result = match run {
        Ok(o) if o.status.success() => Ok(parse_whisper_json(&fs::read_to_string(&json).unwrap_or_default())
            .into_iter().map(|w| w.text.trim().to_string()).filter(|t| !t.is_empty()).collect::<Vec<_>>().join(" ")),
        Ok(o) => {
            let code = o.status.code().unwrap_or(-1);
            let all = format!("{}\n{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr));
            let tail: Vec<&str> = all.lines().filter(|l| !l.trim().is_empty()).collect();
            log_line(&format!("voice: whisper failed (exit {code:#x}): {}", tail[tail.len().saturating_sub(6)..].join(" | ")));
            if code as u32 == 0xC000_0135 {
                Err("A Windows runtime file is missing for speech recognition - see the log".into())
            } else {
                Err("speech recognition failed - see the log".into())
            }
        }
        Err(e) => Err(format!("Couldn't run speech recognition ({e})")),
    };
    let _ = fs::remove_file(&json);
    result
}

/// 16-bit mono PCM from a WAV file made by ffmpeg.
fn read_wav16(p: &Path) -> Vec<i16> {
    let b = fs::read(p).unwrap_or_default();
    let mut i = 12;
    while i + 8 <= b.len() {
        let id = &b[i..i + 4];
        let len = u32::from_le_bytes([b[i + 4], b[i + 5], b[i + 6], b[i + 7]]) as usize;
        if id == b"data" {
            let end = (i + 8 + len).min(b.len());
            return b[i + 8..end].chunks_exact(2).map(|c| i16::from_le_bytes([c[0], c[1]])).collect();
        }
        i += 8 + len + (len & 1);
    }
    Vec::new()
}

fn write_wav16(p: &Path, pcm: &[i16], rate: u32) -> Result<(), String> {
    let n = (pcm.len() * 2) as u32;
    let mut v = Vec::with_capacity(44 + n as usize);
    v.extend_from_slice(b"RIFF");
    v.extend_from_slice(&(36 + n).to_le_bytes());
    v.extend_from_slice(b"WAVEfmt ");
    for x in [16u32.to_le_bytes().as_slice(), &1u16.to_le_bytes(), &1u16.to_le_bytes(), &rate.to_le_bytes(),
              &(rate * 2).to_le_bytes(), &2u16.to_le_bytes(), &16u16.to_le_bytes()] {
        v.extend_from_slice(x);
    }
    v.extend_from_slice(b"data");
    v.extend_from_slice(&n.to_le_bytes());
    for s in pcm {
        v.extend_from_slice(&s.to_le_bytes());
    }
    fs::write(p, v).map_err(err)
}

/// Where someone is actually talking (seconds), from the loudness of the mic audio.
/// Whisper invents text for silence and smears timestamps, so only these parts are sent to it.
fn speech_regions(pcm: &[i16], rate: u32) -> Vec<(f64, f64)> {
    let hop = (rate / 50) as usize; // 20 ms frames
    if pcm.len() < hop {
        return Vec::new();
    }
    let db: Vec<f64> = pcm.chunks(hop).map(|c| {
        let e = c.iter().map(|&s| (s as f64 / 32768.0).powi(2)).sum::<f64>() / c.len() as f64;
        10.0 * (e + 1e-12).log10()
    }).collect();
    let mut sorted = db.clone();
    sorted.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let floor = sorted[sorted.len() / 5];            // background noise level
    // above the background, but never higher than normal speaking level (so non-stop talking still counts)
    let thr = (floor + 14.0).max(-48.0).min(-34.0);
    let fs = hop as f64 / rate as f64;
    let mut regs: Vec<(f64, f64)> = Vec::new();
    for (i, &d) in db.iter().enumerate() {
        if d > thr {
            let t = i as f64 * fs;
            match regs.last_mut() {
                Some(r) if t - r.1 < 0.6 => r.1 = t + fs,  // bridge short pauses between words
                _ => regs.push((t, t + fs)),
            }
        }
    }
    let total = pcm.len() as f64 / rate as f64;
    let mut out: Vec<(f64, f64)> = regs.into_iter()
        .filter(|r| r.1 - r.0 >= 0.25)
        .map(|(a, b)| ((a - 0.3).max(0.0), (b + 0.3).min(total)))
        .collect();
    // merge overlaps, and keep the number of whisper runs small
    out.dedup_by(|b, a| if b.0 <= a.1 { a.1 = a.1.max(b.1); true } else { false });
    while out.len() > 10 {
        let k = (1..out.len()).min_by(|&x, &y| (out[x].0 - out[x - 1].1).partial_cmp(&(out[y].0 - out[y - 1].1)).unwrap()).unwrap();
        out[k - 1].1 = out[k].1;
        out.remove(k);
    }
    out
}

fn parse_whisper_json(s: &str) -> Vec<Word> {
    let v: serde_json::Value = match serde_json::from_str(s) {
        Ok(v) => v,
        Err(_) => return Vec::new(),
    };
    let mut out = Vec::new();
    for seg in v["transcription"].as_array().cloned().unwrap_or_default() {
        let text = seg["text"].as_str().unwrap_or("").trim().to_string();
        let (a, b) = (seg["offsets"]["from"].as_f64(), seg["offsets"]["to"].as_f64());
        // skip empty bits and whisper's non-speech tags like [MUSIC] / (laughs)
        if text.is_empty() || text.starts_with('[') || (text.starts_with('(') && text.ends_with(')')) {
            continue;
        }
        if let (Some(a), Some(b)) = (a, b) {
            out.push(Word { text, start: a / 1000.0, end: (b / 1000.0).max(a / 1000.0 + 0.05) });
        }
    }
    out
}

/// whisper sometimes makes up a loop over non-speech (typing: "1-2-3-4-4-4-4…" for 38 s). It can come as one
/// word, many tiny words ("-4", "-4-4") or anything between, so look at the words' text glued together: where a 1-6
/// character piece repeats 6+ times in a row, everything after its first 2 repeats is the loop; words lying fully
/// mostly inside it are dropped.
fn drop_repeats(words: &mut Vec<Word>) {
    let mut chars: Vec<char> = Vec::new();
    let mut owner: Vec<usize> = Vec::new();
    for (k, w) in words.iter().enumerate() {
        for c in w.text.trim().chars() { chars.push(c); owner.push(k); }
    }
    let mut marked = vec![false; chars.len()];
    let mut i = 0;
    while i < chars.len() {
        let mut jump = 1;
        for p in 1..=6 {
            if i + p * 6 > chars.len() { break; }
            let unit = &chars[i..i + p];
            if !unit.iter().any(|c| c.is_alphanumeric()) { continue; }
            // "hahahaha", "loooooool" are speech
            if p <= 2 && unit.iter().all(|c| c.is_alphabetic()) { continue; }
            let mut reps = 1;
            while i + (reps + 1) * p <= chars.len() && chars[i + reps * p..i + (reps + 1) * p] == *unit { reps += 1; }
            // and at least 16 characters long ("1000000" stays)
            if reps >= 6 && reps * p >= 16 {
                for m in &mut marked[i + 2 * p..i + reps * p] { *m = true; }
                jump = reps * p;
                break;
            }
        }
        i += jump;
    }
    let mut keep = vec![true; words.len()];
    for k in 0..words.len() {
        let mine: Vec<bool> = owner.iter().zip(&marked).filter(|(o, _)| **o == k).map(|(_, m)| *m).collect();
        if !mine.is_empty() && mine.iter().filter(|m| **m).count() * 2 > mine.len() { keep[k] = false; }
    }
    let mut it = keep.iter();
    words.retain(|_| *it.next().unwrap());
}

impl Recorder {
    /// Speech-to-text for a clip: listens to the Mic track (falls back to the full mix), returns words.
    pub fn transcribe(&self, clip: &str, model: &str) -> Result<Vec<Word>, String> {
        let cli = whisper_cli()?;
        let model = whisper_model(model)?;
        ensure_vc_runtime()?;
        let tracks = self.audio_tracks(clip);
        if tracks == 0 {
            return Err("this clip has no audio".into());
        }
        let threads = std::thread::available_parallelism().map(|n| n.get().min(8)).unwrap_or(4).to_string();
        // what to listen to: your mic + the Discord track when Discord had sound (so friends' voices are captioned too);
        // otherwise the full mix (Linux puts Discord in the desktop sound) or the mic. Tracks: 0 mix, 1 desktop, 2 mic, 4 Discord.
        let levels = if tracks >= 5 { self.track_levels(clip) } else { Vec::new() };
        let discord = levels.get(4).map_or(false, |&l| l > -50.0);
        let candidates: Vec<(&str, String)> = if discord {
            vec![("mic + Discord", "[0:a:2][0:a:4]amix=inputs=2:normalize=0,".into()), ("mix", "[0:a:0]".into())]
        } else if tracks >= 3 && cfg!(windows) {
            vec![("mic", "[0:a:2]".into()), ("mix", "[0:a:0]".into())]
        } else if tracks >= 3 {
            vec![("mix", "[0:a:0]".into()), ("mic", "[0:a:2]".into())]
        } else {
            vec![("track 0", "[0:a:0]".into())]
        };
        for (label, input) in candidates {
            let wav = std::env::temp_dir().join("clipper_caption.wav");
            // voice band + level out quiet voices (Discord friends are often much quieter than your mic)
            let graph = format!("{input}aformat=channel_layouts=mono,highpass=f=80,lowpass=f=7500,dynaudnorm=f=150:g=15:p=0.9,aresample=16000[o]");
            let ok = ffmpeg()
                .args(["-hide_banner", "-loglevel", "error", "-y", "-i"]).arg(clip)
                .args(["-filter_complex", &graph, "-map", "[o]", "-ac", "1", "-c:a", "pcm_s16le"])
                .arg(&wav).stdout(Stdio::null()).stderr(Stdio::null()).status().map_err(err)?.success();
            if !ok {
                continue;
            }
            let pcm = read_wav16(&wav);
            let _ = fs::remove_file(&wav);
            let regions = speech_regions(&pcm, 16000);
            log_line(&format!("captions: {label}: speech at {}", regions.iter().map(|r| format!("{:.1}-{:.1}s", r.0, r.1)).collect::<Vec<_>>().join(", ")));
            if regions.is_empty() {
                continue;
            }
            let t0 = Instant::now();
            // all speech joined into ONE file (short silences between) -> one whisper run: it sees whole
            // sentences and detects the language once, which is much more accurate than many tiny pieces
            const GAP: f64 = 0.4;
            let mut joined: Vec<i16> = Vec::new();
            let mut map: Vec<(f64, f64, f64)> = Vec::new(); // (start in joined, start in clip, length)
            for (a, b) in &regions {
                let part = &pcm[(a * 16000.0) as usize..((b * 16000.0) as usize).min(pcm.len())];
                map.push((joined.len() as f64 / 16000.0, *a, part.len() as f64 / 16000.0));
                joined.extend_from_slice(part);
                joined.extend(std::iter::repeat(0i16).take((GAP * 16000.0) as usize));
            }
            joined.resize(joined.len().max(16000 * 3 / 2), 0); // whisper wants >= ~1 s
            let to_clip = |t: f64| -> Option<f64> {
                let k = map.iter().rposition(|m| m.0 <= t + 0.05)?;
                let (j0, c0, len) = map[k];
                Some(c0 + (t - j0).clamp(0.0, len))
            };
            let rw = std::env::temp_dir().join("clipper_caption_part.wav");
            write_wav16(&rw, &joined, 16000)?;
            let base = std::env::temp_dir().join("clipper_caption");
            let _ = fs::remove_file(base.with_extension("json"));
            let o = hidden(&cli.to_string_lossy())
                .current_dir(cli.parent().unwrap_or(Path::new(".")))
                .args(["-m"]).arg(&model).args(["-f"]).arg(&rw)
                .args(["-l", "auto", "-ml", "1", "-sow", "-sns", "-mc", "0", "-oj", "-t", &threads, "-of"]).arg(&base)
                .stdout(Stdio::piped()).stderr(Stdio::piped()).output().map_err(err)?;
            let _ = fs::remove_file(&rw);
            if !o.status.success() {
                let code = o.status.code().unwrap_or(-1);
                let all = format!("{}\n{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr));
                let tail: Vec<&str> = all.lines().filter(|l| !l.trim().is_empty()).collect();
                log_line(&format!("captions: whisper failed (exit {code:#x}): {}", tail[tail.len().saturating_sub(6)..].join(" | ")));
                if code as u32 == 0xC000_0135 {
                    return Err("A Windows runtime file is missing for speech recognition - see the log".into());
                }
                return Err("speech recognition failed - see the log".into());
            }
            let mut words: Vec<Word> = Vec::new();
            for w in parse_whisper_json(&fs::read_to_string(base.with_extension("json")).unwrap_or_default()) {
                // back to clip time; drop anything whisper placed in the silence padding
                if let (Some(s0), Some(e0)) = (to_clip(w.start), to_clip(w.end)) {
                    words.push(Word { text: w.text, start: s0, end: e0.max(s0 + 0.05) });
                }
            }
            let before = words.len();
            log_line(&format!("captions: whisper said: {}", words.iter().map(|w| w.text.trim()).collect::<Vec<_>>().join("|").chars().take(300).collect::<String>()));
            drop_repeats(&mut words);
            if words.len() < before { log_line(&format!("captions: dropped {} repeated words (whisper loop)", before - words.len())); }
            log_line(&format!("captions: {label}: {} words in {:.1}s", words.len(), t0.elapsed().as_secs_f32()));
            if !words.is_empty() {
                // kept so the library search can find clips by what was said
                if let Some(stem) = Path::new(clip).file_stem() {
                    let text = words.iter().map(|w| w.text.trim()).collect::<Vec<_>>().join(" ");
                    let _ = fs::write(self.thumbs_dir().join(format!("{}.words.json", stem.to_string_lossy())), serde_json::to_string(&text).unwrap_or_default());
                }
                return Ok(words);
            }
        }
        Ok(Vec::new())
    }
}
