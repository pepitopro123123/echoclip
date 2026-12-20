//! Rainbow Six Siege: the match replays it saves on this PC record every kill, death and defuse.
//! Only the replays written while Echo is running are read. A round's replay arrives shortly after it ends.
use super::{Event, Hit, Src, Stop};
use chrono::{Local, NaiveDateTime, TimeZone};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};
use zstd::zstd_safe;

pub const EVENTS: &[Event] = &[
    ("auto_r6_kill", "Kill", true),
    ("auto_r6_death", "Death", false),
];

const PREP_PHASE_SECONDS: f64 = 45.0;
const ACTION_PHASE_SECONDS: f64 = 180.0;
const DEFUSER_SECONDS: f64 = 44.0;
const MIN_CODE_VERSION: i32 = 9_883_691;
const MAX_PRESIZE: usize = 512 * 1024 * 1024;
const POLL_MS: u64 = 2500;
const TOO_LARGE: &str = "replay is too large";

const ZSTD_MAGIC: [u8; 4] = [0x28, 0xB5, 0x2F, 0xFD];
const TIME_PATTERN: [u8; 4] = [0x1F, 0x07, 0xEF, 0xC9];
const PLAYER_PATTERN: [u8; 5] = [0x22, 0x07, 0x94, 0x9B, 0xDC];
const FEEDBACK_PATTERN: [u8; 5] = [0x59, 0x34, 0xE5, 0x8B, 0x04];
const KILL_INDICATOR: [u8; 5] = [0x22, 0xD9, 0x13, 0x3C, 0xBA];
const PLAYER_OPERATOR_PATTERN: [u8; 4] = [0x40, 0xF2, 0x15, 0x04];
const PLAYER_ID_PATTERN: [u8; 5] = [0x33, 0xD8, 0x3D, 0x4F, 0x23];
const PLAYER_SPAWN_PATTERN: [u8; 4] = [0xAF, 0x98, 0x99, 0xCA];
const PLAYER_UI_ID_PATTERN: [u8; 4] = [0x38, 0xDF, 0xEE, 0x88];
const PLAYER_PROFILE_ID_PATTERN: [u8; 4] = [0x8A, 0x50, 0x9B, 0xD0];

fn folder_has_game(folder: &Path) -> bool {
    folder.join("MatchReplay").is_dir() || folder.join("RainbowSix_BE.exe").is_file()
}

fn find_game_folder() -> Option<PathBuf> {
    candidate_game_folders().into_iter().find(|folder| folder_has_game(folder))
}

fn candidate_game_folders() -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = vec![];
    let mut add = |p: PathBuf| {
        if !out.iter().any(|q| q == &p) {
            out.push(p);
        }
    };
    if let Some(p) = super::steam_game("Tom Clancy's Rainbow Six Siege") {
        add(p);
    }
    #[cfg(windows)]
    for p in registry_game_folders() {
        add(p);
    }
    let prefix = "tom clancy's rainbow six siege";
    for root in super::steam_roots() {
        let mut libs = vec![root.join("steamapps")];
        if let Ok(text) = std::fs::read_to_string(root.join("steamapps").join("libraryfolders.vdf")) {
            libs.extend(super::vdf_paths(&text).into_iter().map(|p| PathBuf::from(p).join("steamapps")));
        }
        for lib in libs {
            let Ok(rd) = std::fs::read_dir(lib.join("common")) else { continue };
            let mut dirs: Vec<PathBuf> = rd.flatten().map(|e| e.path()).filter(|p| p.is_dir()).collect();
            dirs.sort();
            for dir in dirs {
                let name = dir.file_name().and_then(|n| n.to_str()).unwrap_or("");
                if name.to_lowercase().starts_with(prefix) {
                    add(dir);
                }
            }
        }
    }
    out
}

#[cfg(windows)]
fn registry_game_folders() -> Vec<PathBuf> {
    use windows_sys::Win32::System::Registry::{
        RegCloseKey, RegEnumKeyExW, RegGetValueW, RegOpenKeyExW, HKEY, HKEY_LOCAL_MACHINE, KEY_READ, RRF_RT_REG_SZ,
    };
    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain([0]).collect()
    }
    fn subkeys(hive: &str) -> Vec<String> {
        let path = wide(hive);
        let mut key: HKEY = std::ptr::null_mut();
        // SAFETY: path is NUL-terminated and outlives the call; key is only used when opening succeeds.
        let opened = unsafe { RegOpenKeyExW(HKEY_LOCAL_MACHINE, path.as_ptr(), 0, KEY_READ, &mut key) };
        if opened != 0 {
            return vec![];
        }
        let mut names = vec![];
        let mut index = 0u32;
        loop {
            let mut buf = [0u16; 256];
            let mut len = buf.len() as u32;
            // SAFETY: buf and len are valid for the call; the unused output pointers are null.
            let r = unsafe {
                RegEnumKeyExW(
                    key,
                    index,
                    buf.as_mut_ptr(),
                    &mut len,
                    std::ptr::null(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                )
            };
            if r != 0 {
                break;
            }
            names.push(String::from_utf16_lossy(&buf[..(len as usize).min(buf.len())]));
            index += 1;
        }
        // SAFETY: key was opened successfully above.
        unsafe { RegCloseKey(key) };
        names
    }
    fn install_dir(subkey: &str) -> Option<String> {
        let subkey = wide(subkey);
        let value = wide("InstallDir");
        let mut buf = [0u16; 1024];
        let mut len = (buf.len() * 2) as u32;
        // SAFETY: both strings are NUL-terminated and outlive the call; buf is writable for len bytes.
        let r = unsafe {
            RegGetValueW(
                HKEY_LOCAL_MACHINE,
                subkey.as_ptr(),
                value.as_ptr(),
                RRF_RT_REG_SZ,
                std::ptr::null_mut(),
                buf.as_mut_ptr().cast(),
                &mut len,
            )
        };
        if r != 0 {
            return None;
        }
        let chars = (len as usize / 2).saturating_sub(1).min(buf.len());
        Some(String::from_utf16_lossy(&buf[..chars]))
    }
    let mut out = vec![];
    for hive in [r"SOFTWARE\WOW6432Node\Ubisoft\Launcher\Installs", r"SOFTWARE\Ubisoft\Launcher\Installs"] {
        for id in subkeys(hive) {
            if let Some(dir) = install_dir(&format!("{hive}\\{id}")) {
                if dir.to_lowercase().contains("rainbow six siege") {
                    out.push(PathBuf::from(dir));
                }
            }
        }
    }
    out
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EventType {
    Kill,
    Death,
    DefuserPlantComplete,
}

#[derive(Debug, PartialEq)]
struct Player {
    username: String,
    id: u64,
    profile_id: Option<String>,
    #[allow(dead_code)]
    team: Option<i32>,
}

#[derive(Debug, PartialEq)]
struct ReplayEvent {
    kind: EventType,
    username: Option<String>,
    target: Option<String>,
    headshot: bool,
    time: f64,
}

#[derive(Debug, PartialEq)]
struct Round {
    timestamp: f64,
    #[allow(dead_code)]
    code_version: i32,
    #[allow(dead_code)]
    round_number: i32,
    recording_player_id: u64,
    recording_profile_id: Option<String>,
    #[allow(dead_code)]
    world_id: u64,
    #[allow(dead_code)]
    match_type: i32,
    #[allow(dead_code)]
    rounds_per_match: i32,
    #[allow(dead_code)]
    rounds_per_match_overtime: i32,
    #[allow(dead_code)]
    team_scores: [i32; 2],
    players: Vec<Player>,
    events: Vec<ReplayEvent>,
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() {
        return Some(0);
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn scan_frames(data: &[u8], mut offset: usize) -> (Vec<(usize, usize)>, u64) {
    let mut frames = vec![];
    let mut total: u64 = 0;
    loop {
        if offset >= data.len() {
            break;
        }
        let Some(index) = find_subslice(&data[offset..], &ZSTD_MAGIC) else { break };
        let start = offset + index;
        match zstd_safe::find_frame_compressed_size(&data[start..]) {
            Ok(size) if size > 0 && size <= data.len() - start => {
                frames.push((start, size));
                if let Ok(Some(content)) = zstd_safe::get_frame_content_size(&data[start..]) {
                    if total <= MAX_PRESIZE as u64 {
                        total = total.saturating_add(content);
                    }
                }
                offset = start + size;
            }
            _ => offset = start + ZSTD_MAGIC.len(),
        }
    }
    (frames, total)
}

fn decompress_frame(frame: &[u8], remaining: usize) -> Result<Vec<u8>, String> {
    const DST_TOO_SMALL: usize =
        (zstd_safe::zstd_sys::ZSTD_ErrorCode::ZSTD_error_dstSize_tooSmall as usize).wrapping_neg();
    let known = match zstd_safe::get_frame_content_size(frame) {
        Ok(Some(n)) => Some(usize::try_from(n).map_err(|_| TOO_LARGE.to_string())?),
        _ => None,
    };
    if let Some(n) = known {
        if n > remaining {
            return Err(TOO_LARGE.into());
        }
        let mut out = Vec::with_capacity(n.max(1));
        return match zstd_safe::decompress(&mut out, frame) {
            Ok(_) => {
                if out.len() > remaining {
                    Err(TOO_LARGE.into())
                } else {
                    Ok(out)
                }
            }
            Err(e) => Err(format!("Replay data could not be decompressed: {}", zstd_safe::get_error_name(e))),
        };
    }
    let mut cap = 4096usize.min(remaining).max(1);
    loop {
        let mut out = Vec::with_capacity(cap);
        match zstd_safe::decompress(&mut out, frame) {
            Ok(_) => {
                return if out.len() > remaining { Err(TOO_LARGE.into()) } else { Ok(out) };
            }
            Err(e) if e == DST_TOO_SMALL => {
                if cap >= remaining {
                    return Err(TOO_LARGE.into());
                }
                cap = cap.saturating_mul(2).min(remaining);
            }
            Err(e) => return Err(format!("Replay data could not be decompressed: {}", zstd_safe::get_error_name(e))),
        }
    }
}

fn decompress_all(frames: &[(usize, usize)], data: &[u8], total: u64, max: usize) -> Result<Vec<u8>, String> {
    let mut out = Vec::with_capacity(if total <= max as u64 { total as usize } else { 0 });
    for &(start, size) in frames {
        let end = start
            .checked_add(size)
            .filter(|end| *end <= data.len() && *end > start)
            .ok_or_else(|| "replay data ended early".to_string())?;
        let remaining = max.checked_sub(out.len()).ok_or_else(|| TOO_LARGE.to_string())?;
        let part = decompress_frame(&data[start..end], remaining)?;
        if part.len() > remaining {
            return Err(TOO_LARGE.into());
        }
        out.extend_from_slice(&part);
    }
    Ok(out)
}

struct Reader {
    data: Vec<u8>,
    offset: usize,
    round: Round,
    time: f64,
    last_nonzero_time: f64,
    planted: bool,
}

fn eof<T>(r: Result<T, ()>) -> Result<T, String> {
    r.map_err(|_| "replay ended early".to_string())
}

impl Reader {
    fn read_header(&mut self) -> Result<(), String> {
        if eof(self.bytes(7))? != b"dissect" {
            return Err("Not a dissect replay".into());
        }

        let mut zeros = 0;
        let mut runs = 0;
        while runs != 2 {
            if eof(self.byte())? == 0 {
                if zeros != 6 {
                    zeros += 1;
                } else {
                    zeros = 0;
                    runs += 1;
                }
            } else if zeros > 0 {
                zeros = 0;
            }
        }

        let mut props: HashMap<String, String> = HashMap::new();
        let mut current: Option<usize> = None;
        loop {
            let key = self.header_string()?;
            let value = self.header_string()?;
            match key.as_str() {
                "playerid" => {
                    let id: u64 = value.parse().map_err(|_| format!("Invalid player id in replay header: {value}"))?;
                    self.round.players.push(Player { username: String::new(), id, profile_id: None, team: None });
                    current = Some(self.round.players.len() - 1);
                }
                "playername" => {
                    if let Some(i) = current {
                        self.round.players[i].username = value.clone();
                    }
                }
                "team" => {
                    if let Some(i) = current {
                        if let Ok(team) = value.parse::<i32>() {
                            self.round.players[i].team = Some(team);
                        }
                    }
                }
                "playlistcategory" | "id" => current = None,
                _ => {}
            }
            let done = key == "teamscore1";
            props.insert(key, value);
            if done {
                break;
            }
        }

        let required = |key: &str| -> Result<&String, String> {
            props.get(key).ok_or_else(|| format!("missing replay header field {key}"))
        };
        let code_version: i32 =
            required("code")?.parse().map_err(|_| "invalid replay header field code".to_string())?;
        if code_version < MIN_CODE_VERSION {
            return Err(format!("Replay code version {code_version} is older than {MIN_CODE_VERSION}"));
        }
        let datetime = required("datetime")?;
        let naive = NaiveDateTime::parse_from_str(datetime, "%Y-%m-%d-%H-%M-%S")
            .map_err(|_| "invalid replay header field datetime".to_string())?;
        let timestamp = Local
            .from_local_datetime(&naive)
            .earliest()
            .ok_or_else(|| "invalid replay header field datetime".to_string())?
            .timestamp() as f64;
        let round_number: i32 =
            required("roundnumber")?.parse().map_err(|_| "invalid replay header field roundnumber".to_string())?;
        let recording_player_id: u64 = required("recordingplayerid")?
            .parse()
            .map_err(|_| "invalid replay header field recordingplayerid".to_string())?;
        let recording_profile_id = props.get("recordingprofileid").cloned();
        let world_id = props.get("worldid").and_then(|v| v.parse::<u64>().ok()).unwrap_or(0);
        let parse_int = |key: &str| props.get(key).and_then(|v| v.parse::<i32>().ok()).unwrap_or(0);

        self.round.timestamp = timestamp;
        self.round.code_version = code_version;
        self.round.round_number = round_number;
        self.round.recording_player_id = recording_player_id;
        self.round.recording_profile_id = recording_profile_id;
        self.round.world_id = world_id;
        self.round.match_type = parse_int("matchtype");
        self.round.rounds_per_match = parse_int("roundspermatch");
        self.round.rounds_per_match_overtime = parse_int("roundspermatchovertime");
        self.round.team_scores = [parse_int("teamscore0"), parse_int("teamscore1")];
        Ok(())
    }

    fn header_string(&mut self) -> Result<String, String> {
        let size = eof(self.byte())? as usize;
        let sep = eof(self.bytes(7))?;
        if sep.iter().any(|b| *b != 0) {
            return Err("Invalid header string separator".into());
        }
        let bytes = eof(self.bytes(size))?;
        Ok(String::from_utf8_lossy(bytes).into_owned())
    }

    fn decompress(&mut self) -> Result<(), String> {
        let (frames, total) = scan_frames(&self.data, self.offset);
        let data = decompress_all(&frames, &self.data, total, MAX_PRESIZE)?;
        self.data = data;
        self.offset = 0;
        Ok(())
    }

    fn read_events(&mut self) {
        let patterns: [&[u8]; 3] = [&TIME_PATTERN, &PLAYER_PATTERN, &FEEDBACK_PATTERN];
        let mut matches: Vec<(usize, usize)> = vec![];
        for (id, pattern) in patterns.into_iter().enumerate() {
            let mut position = 0usize;
            while let Some(index) = find_subslice(&self.data[position..], pattern) {
                position += index + pattern.len();
                matches.push((position, id));
            }
        }
        // Stable: two markers at the same offset stay in pattern order
        matches.sort_by_key(|m| m.0);
        for (match_offset, id) in matches {
            self.offset = match_offset;
            let _ = match id {
                0 => self.read_time(),
                1 => self.read_player(),
                _ => self.read_feedback(),
            };
        }
    }

    fn read_time(&mut self) -> Result<(), ()> {
        let value = self.u32()?;
        // A plant switches the clock from the action countdown straight to the 45 s defuse countdown
        if !self.planted && (value == 44 || value == 45) && self.time > 0.0 && self.time != (value + 1) as f64 {
            self.planted = true;
            self.round.events.push(ReplayEvent {
                kind: EventType::DefuserPlantComplete,
                username: None,
                target: None,
                headshot: false,
                time: self.time,
            });
        }
        self.time = value as f64;
        if value > 0 {
            self.last_nonzero_time = value as f64;
        }
        Ok(())
    }

    fn read_player(&mut self) -> Result<(), ()> {
        let username = self.string()?;
        self.seek(&PLAYER_OPERATOR_PATTERN)?;
        self.skip(8)?;
        if self.byte()? == 0x9D {
            return Ok(());
        }
        if self.u64()? == 0 {
            return Ok(());
        }
        if self.byte()? != 0x22 {
            return Ok(());
        }

        self.seek(&PLAYER_ID_PATTERN)?;
        self.bytes(4)?;
        self.seek(&PLAYER_SPAWN_PATTERN)?;
        if self.string()?.is_empty() {
            self.skip(10)?;
            if self.byte()? != 0x1B {
                return Ok(());
            }
        }

        self.seek(&PLAYER_UI_ID_PATTERN)?;
        self.skip(13)?;
        self.u64()?;

        if self.round.recording_profile_id.as_deref().unwrap_or("").is_empty() || username.is_empty() {
            return Ok(());
        }

        self.seek(&PLAYER_PROFILE_ID_PATTERN)?;
        let profile_id = self.string()?;
        if let Some(i) = self.round.players.iter().position(|p| p.username == username) {
            self.round.players[i].profile_id = Some(profile_id);
        } else {
            self.round.players.push(Player { username, id: 0, profile_id: Some(profile_id), team: None });
        }
        Ok(())
    }

    fn read_feedback(&mut self) -> Result<(), ()> {
        self.skip(38)?;
        if self.byte()? != 0 {
            return Ok(());
        }
        if self.bytes(5)? != KILL_INDICATOR.as_slice() {
            return Ok(());
        }

        let username = self.string()?;
        self.skip(15)?;
        let target = self.string()?;
        // The clock resets to 0 before the round-ending kill packet is written
        let clock = if self.time > 0.0 { self.time } else { self.last_nonzero_time };
        if username.is_empty() {
            if !target.is_empty() {
                self.round.events.push(ReplayEvent {
                    kind: EventType::Death,
                    username: Some(target),
                    target: None,
                    headshot: false,
                    time: clock,
                });
            }
            return Ok(());
        }

        self.skip(56)?;
        let headshot = self.byte()? == 1;
        let duplicate = self.round.events.iter().any(|e| {
            e.kind == EventType::Kill
                && e.username.as_deref() == Some(username.as_str())
                && e.target.as_deref() == Some(target.as_str())
        });
        if duplicate {
            return Ok(());
        }
        self.round.events.push(ReplayEvent {
            kind: EventType::Kill,
            username: Some(username),
            target: Some(target),
            headshot,
            time: clock,
        });
        Ok(())
    }

    fn seek(&mut self, pattern: &[u8]) -> Result<(), ()> {
        let index = find_subslice(self.data.get(self.offset..).ok_or(())?, pattern).ok_or(())?;
        self.offset += index + pattern.len();
        Ok(())
    }

    fn skip(&mut self, count: usize) -> Result<(), ()> {
        let end = self.offset.checked_add(count).ok_or(())?;
        if end >= self.data.len() {
            return Err(());
        }
        self.offset = end;
        Ok(())
    }

    fn bytes(&mut self, count: usize) -> Result<&[u8], ()> {
        self.skip(count)?;
        let end = self.offset;
        Ok(&self.data[end - count..end])
    }

    fn byte(&mut self) -> Result<u8, ()> {
        Ok(self.bytes(1)?[0])
    }

    fn string(&mut self) -> Result<String, ()> {
        let size = self.byte()? as usize;
        let bytes = self.bytes(size)?;
        Ok(String::from_utf8_lossy(bytes).into_owned())
    }

    fn u32(&mut self) -> Result<u32, ()> {
        self.skip(1)?;
        let b = self.bytes(4)?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    fn u64(&mut self) -> Result<u64, ()> {
        self.skip(1)?;
        let b = self.bytes(8)?;
        Ok(u64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]))
    }
}

fn parse_replay(raw: &[u8]) -> Result<Round, String> {
    let mut reader = Reader {
        data: raw.to_vec(),
        offset: 0,
        round: Round {
            timestamp: 0.0,
            code_version: 0,
            round_number: 0,
            recording_player_id: 0,
            recording_profile_id: None,
            world_id: 0,
            match_type: 0,
            rounds_per_match: 0,
            rounds_per_match_overtime: 0,
            team_scores: [0, 0],
            players: vec![],
            events: vec![],
        },
        time: 0.0,
        last_nonzero_time: 0.0,
        planted: false,
    };
    reader.read_header()?;
    reader.decompress()?;
    reader.read_events();
    Ok(reader.round)
}

fn read_replay(path: &Path) -> Result<Round, String> {
    let raw = std::fs::read(path).map_err(|e| e.to_string())?;
    parse_replay(&raw)
}

fn round_hits(round: &Round) -> Vec<Hit> {
    // The header roster uses the kill feed spelling; the in-stream profile match can carry a different display name
    let me = round
        .players
        .iter()
        .find(|p| p.id != 0 && p.id == round.recording_player_id)
        .map(|p| p.username.clone())
        .or_else(|| {
            let recording = round.recording_profile_id.as_deref()?;
            if recording.is_empty() {
                return None;
            }
            round
                .players
                .iter()
                .find(|p| p.profile_id.as_deref().is_some_and(|id| !id.is_empty() && id == recording))
                .map(|p| p.username.clone())
        });
    let Some(me) = me else { return vec![] };

    let action_start = round.timestamp + PREP_PHASE_SECONDS;
    let mut planted: Option<f64> = None;
    let mut hits = vec![];
    for update in &round.events {
        let time = match planted {
            Some(p) => p + (DEFUSER_SECONDS - update.time),
            None => action_start + (ACTION_PHASE_SECONDS - update.time),
        };
        match update.kind {
            EventType::DefuserPlantComplete => planted = Some(time),
            EventType::Kill
                if update.username.as_deref() == Some(me.as_str()) && update.target.as_deref() != Some(me.as_str()) =>
            {
                let (label, rank) = if update.headshot { ("Headshot", 4) } else { ("Kill", 3) };
                hits.push(Hit { key: "auto_r6_kill", label: label.into(), rank, from: time, at: time, wait: 8.0 });
            }
            EventType::Kill if update.target.as_deref() == Some(me.as_str()) => {
                hits.push(Hit { key: "auto_r6_death", label: "Death".into(), rank: 1, from: time, at: time, wait: 8.0 });
            }
            EventType::Death if update.username.as_deref() == Some(me.as_str()) => {
                hits.push(Hit { key: "auto_r6_death", label: "Death".into(), rank: 1, from: time, at: time, wait: 8.0 });
            }
            _ => {}
        }
    }
    hits
}

fn process_round(file: &Path) {
    match read_replay(file) {
        Ok(round) => {
            for h in round_hits(&round) {
                if super::recent(h.at) {
                    super::hit(Src::R6, h);
                }
            }
        }
        Err(e) => echo_core::recorder::log_line(&format!(
            "auto-clips: Rainbow Six Siege: failed to parse replay {}: {e}",
            file.display()
        )),
    }
}

fn collect_rec(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    for entry in rd.flatten() {
        let path = entry.path();
        let Ok(file_type) = entry.file_type() else { continue };
        if file_type.is_dir() {
            collect_rec(&path, out);
        } else if file_type.is_file()
            && path.extension().and_then(|e| e.to_str()).is_some_and(|e| e.eq_ignore_ascii_case("rec"))
        {
            out.push(path);
        }
    }
}

fn tick(replay_folder: &Path, started: SystemTime, processed: &mut HashSet<PathBuf>, final_tick: bool) {
    if !replay_folder.is_dir() {
        return;
    }
    let mut files = vec![];
    collect_rec(replay_folder, &mut files);
    files.sort();
    for file in files {
        if processed.contains(&file) {
            continue;
        }
        let Ok(meta) = std::fs::metadata(&file) else { continue };
        if meta.created().is_ok_and(|created| created < started) {
            processed.insert(file);
            continue;
        }
        let Ok(modified) = meta.modified() else { continue };
        if !final_tick {
            let young = match SystemTime::now().duration_since(modified) {
                Ok(age) => age < Duration::from_secs(3),
                Err(_) => true,
            };
            if young {
                continue;
            }
        }
        processed.insert(file.clone());
        process_round(&file);
    }
}

pub fn run(stop: Stop) {
    let Some(game_folder) = find_game_folder() else {
        super::set_status(Src::R6, "Rainbow Six Siege isn't installed on this PC");
        return;
    };
    let replay_folder = game_folder.join("MatchReplay");
    let started = SystemTime::now();
    let mut processed: HashSet<PathBuf> = HashSet::new();
    loop {
        super::set_status(Src::R6, if replay_folder.is_dir() { "Ready" } else { "Waiting for the game" });
        tick(&replay_folder, started, &mut processed, false);
        if stop.nap(POLL_MS) {
            // The last round's replay lands about 10 s after the match, often just as the game is closed
            tick(&replay_folder, started, &mut processed, true);
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    const DATE: &str = "2026-12-18-12-00-00";

    fn hs(out: &mut Vec<u8>, s: &str) {
        assert!(s.len() < 256);
        out.push(s.len() as u8);
        out.extend_from_slice(&[0u8; 7]);
        out.extend_from_slice(s.as_bytes());
    }

    fn standard_entries() -> Vec<(&'static str, String)> {
        vec![
            ("code", MIN_CODE_VERSION.to_string()),
            ("datetime", DATE.to_string()),
            ("roundnumber", "1".to_string()),
            ("recordingplayerid", "100".to_string()),
            ("recordingprofileid", "prof-me".to_string()),
            ("worldid", "837214085".to_string()),
            ("matchtype", "2".to_string()),
            ("roundspermatch", "6".to_string()),
            ("roundspermatchovertime", "3".to_string()),
            ("teamscore0", "1".to_string()),
            ("teamscore1", "2".to_string()),
        ]
    }

    fn set(entries: &mut Vec<(&'static str, String)>, key: &'static str, value: &str) {
        if let Some(entry) = entries.iter_mut().find(|(k, _)| *k == key) {
            entry.1 = value.to_string();
        } else {
            entries.push((key, value.to_string()));
        }
    }

    fn add_player(entries: &mut Vec<(&'static str, String)>, id: u64, name: &str, team: Option<i32>) {
        let pos = entries.iter().position(|(k, _)| *k == "teamscore1").unwrap_or(entries.len());
        let mut extra = vec![("playerid", id.to_string()), ("playername", name.to_string())];
        if let Some(t) = team {
            extra.push(("team", t.to_string()));
        }
        extra.push(("id", "next".to_string()));
        for (i, entry) in extra.into_iter().enumerate() {
            entries.insert(pos + i, entry);
        }
    }

    fn header(entries: &[(&str, String)]) -> Vec<u8> {
        let mut v = b"dissect".to_vec();
        v.extend_from_slice(&[0u8; 14]);
        for (key, value) in entries {
            hs(&mut v, key);
            hs(&mut v, value);
        }
        v.push(0);
        v
    }

    fn zstd_frame(data: &[u8]) -> Vec<u8> {
        zstd::bulk::compress(data, 1).unwrap()
    }

    fn replay_bytes(entries: &[(&str, String)], stream: &[u8]) -> Vec<u8> {
        let mut v = header(entries);
        v.extend_from_slice(&zstd_frame(stream));
        v
    }

    fn local_epoch(datetime: &str) -> f64 {
        let naive = NaiveDateTime::parse_from_str(datetime, "%Y-%m-%d-%H-%M-%S").unwrap();
        Local.from_local_datetime(&naive).earliest().unwrap().timestamp() as f64
    }

    fn put_string(v: &mut Vec<u8>, s: &str) {
        assert!(s.len() < 256);
        v.push(s.len() as u8);
        v.extend_from_slice(s.as_bytes());
    }

    fn time_event(v: &mut Vec<u8>, value: u32) {
        v.extend_from_slice(&TIME_PATTERN);
        v.push(0);
        v.extend_from_slice(&value.to_le_bytes());
    }

    fn feedback_event(v: &mut Vec<u8>, username: &str, target: &str, headshot: bool) {
        v.extend_from_slice(&FEEDBACK_PATTERN);
        v.extend_from_slice(&[0u8; 38]);
        v.push(0);
        v.extend_from_slice(&KILL_INDICATOR);
        put_string(v, username);
        v.extend_from_slice(&[0u8; 15]);
        put_string(v, target);
        if !username.is_empty() {
            v.extend_from_slice(&[0u8; 56]);
            v.push(headshot as u8);
        }
    }

    fn player_event(v: &mut Vec<u8>, username: &str, profile_id: &str) {
        v.extend_from_slice(&PLAYER_PATTERN);
        put_string(v, username);
        v.extend_from_slice(&PLAYER_OPERATOR_PATTERN);
        v.extend_from_slice(&[0u8; 8]);
        v.push(0x22);
        v.push(0);
        v.extend_from_slice(&1u64.to_le_bytes());
        v.push(0x22);
        v.extend_from_slice(&PLAYER_ID_PATTERN);
        v.extend_from_slice(&[0u8; 4]);
        v.extend_from_slice(&PLAYER_SPAWN_PATTERN);
        put_string(v, "spawn");
        v.extend_from_slice(&PLAYER_UI_ID_PATTERN);
        v.extend_from_slice(&[0u8; 13]);
        v.push(0);
        v.extend_from_slice(&[0u8; 8]);
        v.extend_from_slice(&PLAYER_PROFILE_ID_PATTERN);
        put_string(v, profile_id);
    }

    #[test]
    fn header_validation_and_defaults() {
        assert_eq!(parse_replay(b"not a replay").unwrap_err(), "Not a dissect replay");
        assert!(parse_replay(b"short").is_err());

        let mut bad_sep = b"dissect".to_vec();
        bad_sep.extend_from_slice(&[0u8; 14]);
        bad_sep.push(3);
        bad_sep.extend_from_slice(&[0, 0, 0, 0, 0, 0, 1]);
        bad_sep.extend_from_slice(b"abc");
        bad_sep.extend_from_slice(&[0u8; 64]);
        assert_eq!(parse_replay(&bad_sep).unwrap_err(), "Invalid header string separator");

        let mut old = standard_entries();
        set(&mut old, "code", &(MIN_CODE_VERSION - 1).to_string());
        assert!(parse_replay(&header(&old)).unwrap_err().contains("older than"));

        let mut bad_date = standard_entries();
        set(&mut bad_date, "datetime", "2026-99-99-99-99-99");
        assert!(parse_replay(&header(&bad_date)).is_err());

        let mut entries = standard_entries();
        add_player(&mut entries, 10, "Alice", Some(0));
        add_player(&mut entries, 20, "Bob", Some(1));
        let round = parse_replay(&header(&entries)).unwrap();
        assert_eq!(round.timestamp, local_epoch(DATE));
        assert_eq!((round.code_version, round.round_number), (MIN_CODE_VERSION, 1));
        assert_eq!((round.recording_player_id, round.recording_profile_id.as_deref()), (100, Some("prof-me")));
        assert_eq!((round.world_id, round.match_type), (837214085, 2));
        assert_eq!((round.rounds_per_match, round.rounds_per_match_overtime, round.team_scores), (6, 3, [1, 2]));
        assert_eq!(
            round.players,
            vec![
                Player { username: "Alice".into(), id: 10, profile_id: None, team: Some(0) },
                Player { username: "Bob".into(), id: 20, profile_id: None, team: Some(1) },
            ]
        );
        assert!(round.events.is_empty());

        // optional fields default to zero / none
        let minimal = vec![
            ("code", MIN_CODE_VERSION.to_string()),
            ("datetime", DATE.to_string()),
            ("roundnumber", "3".to_string()),
            ("recordingplayerid", "7".to_string()),
            ("teamscore1", "4".to_string()),
        ];
        let round = parse_replay(&header(&minimal)).unwrap();
        assert_eq!((round.world_id, round.recording_profile_id.as_deref()), (0, None));
        assert_eq!((round.match_type, round.rounds_per_match, round.rounds_per_match_overtime), (0, 0, 0));
        assert_eq!(round.team_scores, [0, 4]);
    }

    #[test]
    fn zstd_frames_are_found_and_decompressed_with_a_size_cap() {
        let a = b"hello ".to_vec();
        let b = b"world".to_vec();
        let fa = zstd_frame(&a);
        let fb = zstd_frame(&b);
        // bulk compression writes the content size, so the known-size path is used
        assert!(matches!(zstd_safe::get_frame_content_size(&fa), Ok(Some(n)) if n == a.len() as u64));

        let mut data = vec![1, 2, 3];
        let start_a = data.len();
        data.extend_from_slice(&fa);
        data.extend_from_slice(&[0xAA, 0xBB]);
        let start_b = data.len();
        data.extend_from_slice(&fb);
        // a false magic fails the frame size check and the scan resumes after it
        data.extend_from_slice(&ZSTD_MAGIC);
        data.extend_from_slice(&[0, 0, 0, 0]);
        let start_c = data.len();
        data.extend_from_slice(&zstd_frame(b"!"));
        let (frames, total) = scan_frames(&data, 0);
        assert_eq!(frames, vec![(start_a, fa.len()), (start_b, fb.len()), (start_c, data.len() - start_c)]);
        assert_eq!(total, (a.len() + b.len() + 1) as u64);
        let out = decompress_all(&frames, &data, total, MAX_PRESIZE).unwrap();
        assert_eq!(out, b"hello world!");

        // total output is capped
        assert_eq!(decompress_all(&frames[..2], &data, total, 8).unwrap_err(), TOO_LARGE);
        assert_eq!(decompress_all(&frames[..2], &data, total, 11).unwrap(), b"hello world");
        assert_eq!(decompress_frame(&fa, 3).unwrap_err(), TOO_LARGE);
        assert_eq!(decompress_frame(&fa, a.len()).unwrap(), a);

        // unknown content size: the buffer grows from 4096 until the frame fits or the cap would pass
        let payload: Vec<u8> = (0..10_000u32).map(|i| (i % 251) as u8).collect();
        let mut enc = zstd::stream::write::Encoder::new(Vec::new(), 1).unwrap();
        enc.write_all(&payload).unwrap();
        let unknown = enc.finish().unwrap();
        assert!(matches!(zstd_safe::get_frame_content_size(&unknown), Ok(None)));
        assert_eq!(decompress_frame(&unknown, payload.len()).unwrap(), payload);
        assert_eq!(decompress_frame(&unknown, 5_000).unwrap_err(), TOO_LARGE);
        assert_eq!(decompress_frame(&unknown, 5).unwrap_err(), TOO_LARGE);
    }

    #[test]
    fn events_round_clock_and_hits() {
        let mut entries = standard_entries();
        add_player(&mut entries, 100, "Me", Some(0));
        add_player(&mut entries, 200, "Enemy", Some(1));

        let mut s = vec![];
        let mut parts: Vec<Vec<u8>> = vec![];
        let mut push = |bytes: Vec<u8>| parts.push(bytes);
        let mut t = vec![];
        time_event(&mut t, 120);
        push(t);
        let mut f = vec![];
        feedback_event(&mut f, "Me", "Enemy", true);
        push(f);
        // the same kill is shown twice: the second one is ignored
        let mut f = vec![];
        feedback_event(&mut f, "Me", "Enemy", false);
        push(f);
        let mut f = vec![];
        feedback_event(&mut f, "Enemy", "Me", false);
        push(f);
        let mut f = vec![];
        feedback_event(&mut f, "Me", "", true);
        push(f);
        let mut t = vec![];
        time_event(&mut t, 100);
        push(t);
        let mut f = vec![];
        feedback_event(&mut f, "Me", "Enemy2", false);
        push(f);
        // the plant jumps the action countdown to 44: the plant itself is at the previous clock
        let mut t = vec![];
        time_event(&mut t, 44);
        push(t);
        let mut f = vec![];
        feedback_event(&mut f, "Me", "Enemy3", false);
        push(f);
        let mut t = vec![];
        time_event(&mut t, 30);
        push(t);
        let mut f = vec![];
        feedback_event(&mut f, "Enemy", "Me", false);
        push(f);
        // empty username: a death report with the victim as target
        let mut f = vec![];
        feedback_event(&mut f, "", "Me", false);
        push(f);
        let mut f = vec![];
        feedback_event(&mut f, "Enemy", "Other", false);
        push(f);
        // clock 0 before the round-ending kill uses the last non-zero clock
        let mut t = vec![];
        time_event(&mut t, 0);
        push(t);
        let mut f = vec![];
        feedback_event(&mut f, "Me", "Enemy4", true);
        push(f);
        let mut f = vec![];
        feedback_event(&mut f, "Me", "Me", false);
        push(f);
        let mut f = vec![];
        feedback_event(&mut f, "", "Other", false);
        push(f);
        for part in &parts {
            s.extend_from_slice(part);
        }
        s.push(0);

        let round = parse_replay(&replay_bytes(&entries, &s)).unwrap();
        let ev = |kind, user: Option<&str>, target: Option<&str>, headshot, time| ReplayEvent {
            kind,
            username: user.map(String::from),
            target: target.map(String::from),
            headshot,
            time,
        };
        assert_eq!(
            round.events,
            vec![
                ev(EventType::Kill, Some("Me"), Some("Enemy"), true, 120.0),
                ev(EventType::Kill, Some("Enemy"), Some("Me"), false, 120.0),
                ev(EventType::Kill, Some("Me"), Some(""), true, 120.0),
                ev(EventType::Kill, Some("Me"), Some("Enemy2"), false, 100.0),
                ev(EventType::DefuserPlantComplete, None, None, false, 100.0),
                ev(EventType::Kill, Some("Me"), Some("Enemy3"), false, 44.0),
                ev(EventType::Death, Some("Me"), None, false, 30.0),
                ev(EventType::Kill, Some("Enemy"), Some("Other"), false, 30.0),
                ev(EventType::Kill, Some("Me"), Some("Enemy4"), true, 30.0),
                ev(EventType::Kill, Some("Me"), Some("Me"), false, 30.0),
                ev(EventType::Death, Some("Other"), None, false, 30.0),
            ]
        );

        let a = local_epoch(DATE) + PREP_PHASE_SECONDS;
        let hits = round_hits(&round);
        // action clock 120 -> a + 60; clock 100 -> a + 80; plant at a + 80;
        // clock 44 after plant -> a + 80; clock 30 after plant -> a + 80 + 14 = a + 94.
        // Enemy -> Me at clock 30 is the same kill feed entry as at clock 120 and is dropped; Me -> Me counts as a death.
        let expected = [
            ("auto_r6_kill", "Headshot", 4, a + 60.0),
            ("auto_r6_death", "Death", 1, a + 60.0),
            ("auto_r6_kill", "Headshot", 4, a + 60.0),
            ("auto_r6_kill", "Kill", 3, a + 80.0),
            ("auto_r6_kill", "Kill", 3, a + 80.0),
            ("auto_r6_death", "Death", 1, a + 94.0),
            ("auto_r6_kill", "Headshot", 4, a + 94.0),
            ("auto_r6_death", "Death", 1, a + 94.0),
        ];
        assert_eq!(hits.len(), expected.len());
        for (hit, (key, label, rank, at)) in hits.iter().zip(expected) {
            assert_eq!((hit.key, hit.label.as_str(), hit.rank), (key, label, rank));
            assert_eq!((hit.from, hit.at, hit.wait), (at, at, 8.0));
        }
    }

    #[test]
    fn plant_needs_a_jump_to_the_defuse_clock() {
        let mut entries = standard_entries();
        add_player(&mut entries, 100, "Me", None);
        let build = |values: &[u32]| {
            let mut s = vec![];
            for value in values {
                time_event(&mut s, *value);
            }
            feedback_event(&mut s, "Me", "Enemy", false);
            s.push(0);
            parse_replay(&replay_bytes(&entries, &s)).unwrap()
        };

        // a normal countdown through 46, 45, 44 is not a plant
        let round = build(&[46, 45, 44]);
        assert_eq!(round.events.len(), 1);
        assert_eq!(round.events[0].kind, EventType::Kill);
        let a = local_epoch(DATE) + PREP_PHASE_SECONDS;
        let hits = round_hits(&round);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].at, a + ACTION_PHASE_SECONDS - 44.0);

        // no previous clock yet: not a plant
        let round = build(&[0, 44]);
        assert_eq!(round.events.len(), 1);
        assert_eq!(round.events[0].kind, EventType::Kill);

        // 45 after a previous clock other than 46 is a plant (the plant itself takes the previous clock, 100)
        let round = build(&[100, 45]);
        assert_eq!(round.events.iter().map(|e| e.kind).collect::<Vec<_>>(), [EventType::DefuserPlantComplete, EventType::Kill]);
        assert_eq!((round.events[0].time, round.events[1].time), (100.0, 45.0));
        let hits = round_hits(&round);
        assert_eq!(hits.len(), 1);
        assert_eq!((hits[0].key, hits[0].at), ("auto_r6_kill", a + 79.0));
    }

    #[test]
    fn in_stream_profile_finds_the_recording_player() {
        let mut entries = standard_entries();
        set(&mut entries, "recordingplayerid", "999");
        set(&mut entries, "recordingprofileid", "prof-stream");
        add_player(&mut entries, 5, "Roster", None);

        let mut s = vec![];
        player_event(&mut s, "StreamMe", "prof-stream");
        let mut t = vec![];
        time_event(&mut t, 100);
        s.extend_from_slice(&t);
        let mut f = vec![];
        feedback_event(&mut f, "StreamMe", "Enemy", true);
        s.extend_from_slice(&f);
        let mut f = vec![];
        feedback_event(&mut f, "Enemy", "StreamMe", false);
        s.extend_from_slice(&f);
        s.push(0);

        let round = parse_replay(&replay_bytes(&entries, &s)).unwrap();
        assert_eq!(round.players.len(), 2);
        assert_eq!(round.players[0], Player { username: "Roster".into(), id: 5, profile_id: None, team: None });
        assert_eq!(
            round.players[1],
            Player { username: "StreamMe".into(), id: 0, profile_id: Some("prof-stream".into()), team: None }
        );
        let a = local_epoch(DATE) + PREP_PHASE_SECONDS;
        let hits = round_hits(&round);
        assert_eq!(hits.len(), 2);
        assert_eq!((hits[0].key, hits[0].at), ("auto_r6_kill", a + 80.0));
        assert_eq!((hits[1].key, hits[1].at), ("auto_r6_death", a + 80.0));

        // an existing roster player with the same name gets the profile id instead of a duplicate
        let mut entries = standard_entries();
        add_player(&mut entries, 100, "Me", Some(0));
        let mut s = vec![];
        player_event(&mut s, "Me", "prof-new");
        s.push(0);
        let round = parse_replay(&replay_bytes(&entries, &s)).unwrap();
        assert_eq!(
            round.players,
            vec![Player { username: "Me".into(), id: 100, profile_id: Some("prof-new".into()), team: Some(0) }]
        );

        // nobody matches the recording id or profile: no hits
        let mut entries = standard_entries();
        set(&mut entries, "recordingplayerid", "999");
        set(&mut entries, "recordingprofileid", "missing");
        add_player(&mut entries, 100, "Me", Some(0));
        let mut s = vec![];
        let mut t = vec![];
        time_event(&mut t, 100);
        s.extend_from_slice(&t);
        let mut f = vec![];
        feedback_event(&mut f, "Me", "Enemy", false);
        s.extend_from_slice(&f);
        s.push(0);
        let round = parse_replay(&replay_bytes(&entries, &s)).unwrap();
        assert!(round_hits(&round).is_empty());
    }

    #[test]
    fn replay_files_are_collected_and_filtered() {
        let dir = std::env::temp_dir().join(format!("echo-r6-{}-files", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let sub = dir.join("MatchReplay").join("match-1");
        std::fs::create_dir_all(&sub).unwrap();
        let nested = sub.join("round.REC");
        let top = dir.join("MatchReplay").join("top.rec");
        let ignored = dir.join("MatchReplay").join("note.txt");
        for path in [&nested, &top, &ignored] {
            std::fs::write(path, b"x").unwrap();
        }
        let mut files = vec![];
        collect_rec(&dir.join("MatchReplay"), &mut files);
        files.sort();
        assert_eq!(files, vec![nested.clone(), top.clone()]);

        // valid replay with no events so processing stays quiet
        let minimal = vec![
            ("code", MIN_CODE_VERSION.to_string()),
            ("datetime", DATE.to_string()),
            ("roundnumber", "0".to_string()),
            ("recordingplayerid", "1".to_string()),
            ("teamscore1", "0".to_string()),
        ];
        let valid = header(&minimal);
        let folder = dir.join("MatchReplay");

        // files created before Echo started are marked as seen without parsing
        let mut processed = HashSet::new();
        let future = SystemTime::now() + Duration::from_secs(60);
        tick(&folder, future, &mut processed, false);
        assert_eq!(processed, HashSet::from([nested.clone(), top.clone()]));

        // fresh files are left for the next ticks, unless it is the final tick
        let fresh = dir.join("MatchReplay").join("fresh.rec");
        std::fs::write(&fresh, &valid).unwrap();
        let past = SystemTime::now() - Duration::from_secs(3600);
        let mut processed = HashSet::new();
        let replay_folder = dir.join("MatchReplay").join("empty");
        std::fs::create_dir_all(&replay_folder).unwrap();
        tick(&replay_folder, past, &mut processed, false);
        assert!(processed.is_empty());
        tick(&folder, past, &mut processed, false);
        assert!(processed.is_empty()); // all of them were just created (younger than 3 s)
        tick(&folder, past, &mut processed, true);
        assert_eq!(processed, HashSet::from([fresh.clone(), nested, top]));

        // an old modification time lets a file through on a normal tick
        let old = dir.join("MatchReplay").join("old.rec");
        std::fs::write(&old, &valid).unwrap();
        let ten_seconds_ago = SystemTime::now() - Duration::from_secs(10);
        std::fs::File::options().write(true).open(&old).unwrap().set_modified(ten_seconds_ago).unwrap();
        let mut processed = HashSet::new();
        tick(&folder, past, &mut processed, false);
        assert!(processed.contains(&old));
        assert!(!processed.contains(&fresh));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn game_folder_check() {
        let dir = std::env::temp_dir().join(format!("echo-r6-{}-folder", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        assert!(!folder_has_game(&dir));
        std::fs::create_dir_all(dir.join("MatchReplay")).unwrap();
        assert!(folder_has_game(&dir));

        let other = dir.join("other");
        std::fs::create_dir_all(&other).unwrap();
        assert!(!folder_has_game(&other));
        std::fs::write(other.join("RainbowSix_BE.exe"), b"").unwrap();
        assert!(folder_has_game(&other));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
