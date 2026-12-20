//! Rust: any version of the game the player runs on this PC (Steam or another install).
//! Deaths come from the game's log; player kills come from the combat log, which Echo turns on with a key bind.
use super::{now_secs, Event, Hit, Src, Stop};
use std::ffi::OsString;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

pub const EVENTS: &[Event] = &[
    ("auto_rust_kill", "You killed a player", true),
    ("auto_rust_death", "You died", false),
];

const DEATH_PIPE: &str = "|You died:";
const DEATH_PLAIN: &str = "You died:";
const TRIGGERS: [&str; 3] = ["+jump", "+reload", "inventory.toggle"];
const COMBATLOG: &str = "combatlog";
/// Rows can show up in several dumps, so the same target within this window is one kill.
const DUPLICATE_SECS: f64 = 1.5;
/// How long a missing/found Steam install lookup is reused.
const STEAM_LOOKUP_SECS: f64 = 30.0;

fn with_suffix(p: &Path, suffix: &str) -> PathBuf {
    let mut s: OsString = p.as_os_str().to_owned();
    s.push(suffix);
    PathBuf::from(s)
}

fn fnv1a_hex(bytes: &[u8]) -> String {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in bytes {
        h ^= *b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    format!("{h:016x}")
}

/// The file with `combatlog` added to jump, reload and inventory binds (none already having it).
/// Modern Rust writes binds unquoted (`bind space +jump`); older clients quote them (`bind space "+jump"`).
fn patched(text: &str) -> Option<String> {
    if !TRIGGERS.iter().any(|t| text.contains(t)) {
        return None;
    }
    let newline = if text.contains("\r\n") { "\r\n" } else { "\n" };
    let mut lines: Vec<String> = text.split(newline).map(String::from).collect();
    let mut changed = 0usize;
    for line in &mut lines {
        let mut parts = line.splitn(3, ' ');
        let (Some(p0), Some(_), Some(raw)) = (parts.next(), parts.next(), parts.next()) else { continue };
        if p0 != "bind" { continue; }
        let (inner, quoted) = if let Some(s) = raw.strip_prefix('"') {
            let Some(s) = s.strip_suffix('"') else { continue };
            // quoted binds with chat or escapes are never touched
            if s.contains('"') || s.contains('\\') || s.to_ascii_lowercase().contains("say") { continue; }
            (s, true)
        } else {
            if raw.contains('"') { continue; }
            (raw, false)
        };
        if inner.starts_with('~') { continue; }
        let list: Vec<&str> = inner.split(';').collect();
        if !list.iter().any(|c| TRIGGERS.contains(c)) || list.contains(&COMBATLOG) { continue; }
        if quoted {
            line.pop();
            line.push_str(";combatlog\"");
        } else {
            line.push(';');
            line.push_str(COMBATLOG);
        }
        changed += 1;
    }
    (changed > 0).then(|| lines.join(newline))
}

/// Writes the patched keys.cfg; returns the new text when it changed something.
fn patch_file(keys: &Path) -> Option<String> {
    let text = std::fs::read_to_string(keys).ok()?;
    let new_text = patched(&text)?;
    let backup = with_suffix(keys, ".echo-backup");
    if !backup.exists() && std::fs::copy(keys, &backup).is_err() {
        return None;
    }
    let tmp = with_suffix(keys, ".echo-tmp");
    if std::fs::write(&tmp, new_text.as_bytes()).is_err() {
        let _ = std::fs::remove_file(&tmp);
        return None;
    }
    if std::fs::rename(&tmp, keys).is_err() {
        let _ = std::fs::remove_file(&tmp);
        return None;
    }
    Some(new_text)
}

fn restore_at(keys: &Path, backup: &Path, hash: &str) {
    let Ok(cur) = std::fs::read(keys) else { return };
    if fnv1a_hex(&cur) != hash {
        return;
    }
    if let Ok(old) = std::fs::read(backup) {
        let _ = std::fs::write(keys, old);
    }
    let _ = std::fs::remove_file(backup);
}

/// (keys.cfg, backup, patched hash) of every file Echo has changed, so turning Rust off puts each one back.
fn patched_list() -> Vec<(String, String, String)> {
    let Some(raw) = super::remembered("rust_keys") else { return vec![] };
    let Ok(v) = serde_json::from_str::<serde_json::Value>(&raw) else { return vec![] };
    v.as_array().into_iter().flatten().filter_map(|e| {
        Some((e.get("keys")?.as_str()?.to_string(), e.get("backup")?.as_str()?.to_string(), e.get("hash")?.as_str()?.to_string()))
    }).collect()
}

fn save_patched(list: &[(String, String, String)]) {
    let arr: Vec<serde_json::Value> = list.iter().map(|(k, b, h)| serde_json::json!({"keys": k, "backup": b, "hash": h})).collect();
    super::remember("rust_keys", &serde_json::Value::Array(arr).to_string());
}

fn remember_patch(keys: &Path, backup: &Path, hash: &str) {
    let mut list = patched_list();
    let k = keys.to_string_lossy().to_string();
    let b = backup.to_string_lossy().to_string();
    if let Some(e) = list.iter_mut().find(|(ek, _, _)| *ek == k) {
        e.1 = b;
        e.2 = hash.to_string();
    } else {
        list.push((k, b, hash.to_string()));
    }
    save_patched(&list);
}

fn patch_keys(keys: &Path) {
    if let Some(new_text) = patch_file(keys) {
        remember_patch(keys, &with_suffix(keys, ".echo-backup"), &fnv1a_hex(new_text.as_bytes()));
    }
}

/// Turned off: puts the player's own key binds back in every install Echo changed (when Echo's change is still in them).
pub fn restore() {
    for (keys, backup, hash) in patched_list() {
        restore_at(Path::new(&keys), Path::new(&backup), &hash);
    }
    super::remember("rust_keys", "");
    // older builds kept one bulk hash for the Steam install only
    if let Some(hash) = super::remembered("rust_keys_hash") {
        if let Some(game) = super::steam_game("Rust") {
            let keys = game.join("cfg").join("keys.cfg");
            restore_at(&keys, &with_suffix(&keys, ".echo-backup"), &hash);
        }
        super::remember("rust_keys_hash", "");
    }
}

/// Windows-like argument split (quotes group spaces; `\"` inside quotes is a literal quote).
fn split_command_line(cmd: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quoted = false;
    let mut chars = cmd.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '"' => quoted = !quoted,
            '\\' if quoted && chars.peek() == Some(&'"') => {
                cur.push('"');
                chars.next();
            }
            c if c.is_whitespace() && !quoted => {
                if !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
            }
            c => cur.push(c),
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// `-logFile <path>` (or `/logFile`, `-logFile=<path>`) from a Unity command line.
fn logfile_arg(cmd: &str) -> Option<String> {
    let args = split_command_line(cmd);
    for (i, a) in args.iter().enumerate() {
        if a.eq_ignore_ascii_case("-logfile") || a.eq_ignore_ascii_case("/logfile") {
            if let Some(v) = args.get(i + 1) {
                if !v.is_empty() {
                    return Some(v.clone());
                }
            }
        } else if let Some((name, value)) = a.split_once('=') {
            if (name.eq_ignore_ascii_case("-logfile") || name.eq_ignore_ascii_case("/logfile")) && !value.is_empty() {
                return Some(value.to_string());
            }
        }
    }
    None
}

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME")).map(PathBuf::from)
}

/// Default logs a Rust install may write to without any command-line flag:
/// `output_log.txt` in the game folder (modern Rust), `output_log.txt` in `<name>_Data`
/// (older Unity builds with player log next to data) and Unity's `Player.log` in LocalLow (old clients).
fn log_candidates(game_dir: &Path, home: Option<&Path>) -> Vec<PathBuf> {
    let mut out = vec![game_dir.join("output_log.txt")];
    if let Ok(rd) = std::fs::read_dir(game_dir) {
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() && p.file_name().and_then(|n| n.to_str()).map_or(false, |n| n.ends_with("_Data")) {
                out.push(p.join("output_log.txt"));
            }
        }
    }
    if let Some(home) = home {
        out.push(home.join("AppData").join("LocalLow").join("Facepunch Studios LTD").join("Rust").join("Player.log"));
    }
    out.sort();
    out.dedup();
    out
}

/// The default log of this install that changed most recently (the one truly being written wins).
fn pick_log(game_dir: &Path, home: Option<&Path>) -> PathBuf {
    let mut best: Option<(SystemTime, PathBuf)> = None;
    for p in log_candidates(game_dir, home) {
        let Ok(m) = std::fs::metadata(&p) else { continue };
        if !m.is_file() {
            continue;
        }
        let t = m.modified().unwrap_or(UNIX_EPOCH);
        if best.as_ref().map_or(true, |(bt, _)| t > *bt) {
            best = Some((t, p));
        }
    }
    best.map(|(_, p)| p).unwrap_or_else(|| game_dir.join("output_log.txt"))
}

#[derive(Clone, Debug, PartialEq)]
struct Target {
    keys: PathBuf,
    log: PathBuf,
}

fn target_for(game_dir: PathBuf, log_arg: Option<String>) -> Target {
    let keys = game_dir.join("cfg").join("keys.cfg");
    let custom = log_arg.as_deref().map(str::trim).map(|s| s.trim_matches('"')).filter(|s| !s.is_empty() && *s != "-");
    let log = match custom {
        Some(a) => {
            let p = PathBuf::from(a);
            if p.is_absolute() { p } else { game_dir.join(p) }
        }
        None => {
            let home = home_dir();
            pick_log(&game_dir, home.as_deref())
        }
    };
    Target { keys, log }
}

/// Full command line of a process (x64 Windows: PEB -> ProcessParameters -> CommandLine).
#[cfg(all(windows, target_pointer_width = "64"))]
fn process_command_line(pid: u32) -> Option<String> {
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::System::Diagnostics::Debug::ReadProcessMemory;
    use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_QUERY_INFORMATION, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_VM_READ};
    use windows_sys::Wdk::System::Threading::NtQueryInformationProcess;

    #[repr(C)]
    struct BasicInfo {
        exit_status: i32,
        peb: *mut core::ffi::c_void,
        affinity: usize,
        base_priority: i32,
        unique_pid: usize,
        inherited_pid: usize,
    }
    #[repr(C)]
    struct UnicodeString {
        length: u16,
        maximum_length: u16,
        buffer: *mut u16,
    }

    unsafe fn read<T>(h: HANDLE, addr: usize, out: &mut T) -> bool {
        let size = std::mem::size_of::<T>();
        let mut got = 0usize;
        ReadProcessMemory(h, addr as *const core::ffi::c_void, out as *mut T as *mut core::ffi::c_void, size, &mut got) != 0 && got == size
    }

    // SAFETY: reads plain pointers/strings from the target process; every read is size-checked and the handle is closed.
    unsafe {
        let mut h = OpenProcess(PROCESS_QUERY_INFORMATION | PROCESS_VM_READ, 0, pid);
        if h.is_null() {
            h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_VM_READ, 0, pid);
        }
        if h.is_null() {
            return None;
        }
        let mut out = None;
        let mut bi: BasicInfo = std::mem::zeroed();
        let mut ret = 0u32;
        // ProcessBasicInformation = 0
        let status = NtQueryInformationProcess(h, 0, &mut bi as *mut BasicInfo as *mut core::ffi::c_void, std::mem::size_of::<BasicInfo>() as u32, &mut ret);
        if status >= 0 && !bi.peb.is_null() {
            // x64 PEB->ProcessParameters (0x20); RTL_USER_PROCESS_PARAMETERS->CommandLine (0x70)
            let mut params: usize = 0;
            if read(h, bi.peb as usize + 0x20, &mut params) && params != 0 {
                let mut us: UnicodeString = std::mem::zeroed();
                if read(h, params + 0x70, &mut us) && !us.buffer.is_null() && us.length > 0 && us.length % 2 == 0 {
                    let mut buf = vec![0u16; (us.length / 2) as usize];
                    let mut got = 0usize;
                    if ReadProcessMemory(h, us.buffer as *const core::ffi::c_void, buf.as_mut_ptr() as *mut core::ffi::c_void, us.length as usize, &mut got) != 0 && got == us.length as usize {
                        out = Some(String::from_utf16_lossy(&buf));
                    }
                }
            }
        }
        CloseHandle(h);
        out
    }
}

#[cfg(not(all(windows, target_pointer_width = "64")))]
fn process_command_line(_pid: u32) -> Option<String> {
    None
}

/// The running Rust client (any install/version), its game folder and its `-logFile` if it has one.
#[cfg(windows)]
fn running_game() -> Option<(PathBuf, Option<String>)> {
    let procs = echo_core::winutil::processes();
    let mut pids = Vec::new();
    for want in ["rustclient.exe", "rust.exe"] {
        pids.extend(procs.iter().filter(|(_, _, name)| name == want).map(|(pid, _, _)| *pid));
    }
    for pid in pids {
        let Some(exe) = echo_core::winutil::exe_path(pid) else { continue };
        let path = PathBuf::from(exe);
        let Some(dir) = path.parent() else { continue };
        let cmd = process_command_line(pid);
        return Some((dir.to_path_buf(), cmd.as_deref().and_then(logfile_arg)));
    }
    None
}

#[cfg(not(windows))]
fn running_game() -> Option<(PathBuf, Option<String>)> {
    None
}

/// Any Rust running now (whatever folder or version), else the Steam install.
fn detect(steam: &mut Option<(f64, Option<PathBuf>)>, now: f64) -> Option<Target> {
    if let Some((dir, log_arg)) = running_game() {
        return Some(target_for(dir, log_arg));
    }
    steam_rust(steam, now, || super::steam_game("Rust")).map(|dir| target_for(dir, None))
}

/// Registry and library-folders lookups are not free, so the Steam install found (or missing) is reused.
fn steam_rust(
    cache: &mut Option<(f64, Option<PathBuf>)>,
    now: f64,
    lookup: impl FnOnce() -> Option<PathBuf>,
) -> Option<PathBuf> {
    if let Some((at, found)) = cache.as_ref() {
        if now - *at < STEAM_LOOKUP_SECS {
            match found {
                Some(dir) if dir.is_dir() => return Some(dir.clone()),
                Some(_) => {}
                None => return None,
            }
        }
    }
    let found = lookup();
    *cache = Some((now, found.clone()));
    found
}

/// Seconds since the epoch of the line's leading timestamp.
fn parse_line_time(line: &str) -> Option<f64> {
    let bar = line.find('|')?;
    let count = line[..bar].chars().count();
    if !(20..=30).contains(&count) || !line[bar + 1..].contains('|') {
        return None;
    }
    let stamp = &line[..bar];
    if let Ok(t) = chrono::DateTime::parse_from_rfc3339(stamp) {
        return Some(t.timestamp_millis() as f64 / 1000.0);
    }
    let naive = chrono::NaiveDateTime::parse_from_str(stamp, "%Y-%m-%dT%H:%M:%S%.f").ok()?;
    Some(naive.and_utc().timestamp_millis() as f64 / 1000.0)
}

#[derive(Default)]
struct Parser {
    combatlog_time: Option<f64>,
    kills: Vec<(String, f64)>,
}

impl Parser {
    fn feed(&mut self, line: &str) -> Option<Hit> {
        if let Some(time) = parse_line_time(line) {
            let bar = line.find('|')?;
            let second = line[bar + 1..].find('|')? + bar + 1;
            let message = &line[second + 1..];
            self.combatlog_time = (message.starts_with("time ") && message.contains(" attacker ")).then_some(time);
            if line.contains(DEATH_PIPE) {
                return Some(Hit { key: "auto_rust_death", label: "Death".into(), rank: 1, from: time, at: time, wait: 8.0 });
            }
            return None;
        }
        // Older clients log plain Unity lines without a timestamp.
        if line.trim_start().starts_with(DEATH_PLAIN) {
            let at = now_secs();
            return Some(Hit { key: "auto_rust_death", label: "Death".into(), rank: 1, from: at, at, wait: 8.0 });
        }
        let dump = self.combatlog_time.unwrap_or_else(now_secs);
        self.combat_row(line, dump)
    }

    // Columns: time attacker [id] target [id] weapon ammo area distance old_hp new_hp info hits integrity travel mismatch desync
    fn combat_row(&mut self, line: &str, dump: f64) -> Option<Hit> {
        // Ordinary log lines are far more common than combat rows: reject them before splitting into columns.
        if !line.trim_start().as_bytes().first().map_or(false, |b| b.is_ascii_digit())
            || !line.contains(" you ")
            || !(line.contains(" killed ") || line.contains(" (killed) "))
        {
            return None;
        }
        let cols: Vec<&str> = line.split(' ').filter(|c| !c.is_empty()).collect();
        if cols.len() < 14 || cols[1] != "you" || !cols[0].ends_with('s') {
            return None;
        }
        // The server formats the age with its own culture, so it can use a comma
        let ago: f64 = cols[0][..cols[0].len() - 1].replace(',', ".").parse().ok()?;
        // Players show as player_<id>, other prefabs like player_corpse must not count
        let target = if cols[2].starts_with("player_") {
            cols[2].to_string()
        } else if cols[3] == "player" {
            format!("player_{}", cols[4])
        } else {
            String::new()
        };
        if target.len() <= 7 || !target.as_bytes()[7..].iter().all(|b| b.is_ascii_digit()) {
            return None;
        }
        if !cols[3..cols.len() - 5].iter().any(|c| *c == "killed" || *c == "(killed)") {
            return None;
        }
        let kill_time = dump - ago;
        if self.kills.iter().any(|(t, kt)| t == &target && (kt - kill_time).abs() < DUPLICATE_SECS) {
            return None;
        }
        self.kills.push((target, kill_time));
        // area: the normal dump has time attacker target weapon ammo area..., the short form (target as "player <id>")
        // has the area later. A hit to the head is marked as a headshot.
        let area = if cols[3] == "player" { cols.get(7).copied().unwrap_or("") } else { cols.get(5).copied().unwrap_or("") };
        let (label, rank) = if area.eq_ignore_ascii_case("head") { ("Headshot", 4) } else { ("Kill", 3) };
        Some(Hit { key: "auto_rust_kill", label: label.into(), rank, from: kill_time, at: kill_time, wait: 8.0 })
    }
}

pub fn run(stop: Stop) {
    super::set_status(Src::Rust, "Waiting for the game");
    let mut current: Option<Target> = None;
    let mut next_detect = 0.0;
    let mut next_binds = 0.0;
    let mut steam_cache: Option<(f64, Option<PathBuf>)> = None;
    let mut watched: Option<PathBuf> = None;
    let mut open: Option<u64> = None;
    let mut rest: Vec<u8> = vec![];
    let mut parser = Parser::default();
    while !stop.nap(500) {
        let now = now_secs();
        if now >= next_detect {
            current = detect(&mut steam_cache, now);
            next_detect = now + 2.0;
        }
        let Some(t) = current.as_ref() else {
            watched = None;
            open = None;
            rest.clear();
            parser = Parser::default();
            super::set_status(Src::Rust, "Waiting for the game");
            continue;
        };
        if now >= next_binds {
            // the game may have rewritten keys.cfg on exit or start
            patch_keys(&t.keys);
            next_binds = now + 5.0;
        }
        if watched.as_ref() != Some(&t.log) {
            watched = Some(t.log.clone());
            open = None;
            rest.clear();
            parser = Parser::default();
        }
        let Some(len) = std::fs::metadata(&t.log).ok().map(|m| m.len()) else {
            if open.take().is_some() {
                rest.clear();
                parser = Parser::default();
            }
            super::set_status(Src::Rust, "Waiting for the game");
            continue;
        };
        let Some(pos) = open.as_mut() else {
            // what happened before now is old
            open = Some(len);
            super::set_status(Src::Rust, "Reading the game's log");
            continue;
        };
        if len < *pos {
            *pos = 0;
            rest.clear();
            parser = Parser::default();
        }
        if len == *pos {
            continue;
        }
        let Ok(mut f) = std::fs::File::open(&t.log) else { continue };
        let mut t_buf = vec![];
        if f.seek(SeekFrom::Start(*pos)).is_err() || f.take(1 << 20).read_to_end(&mut t_buf).is_err() {
            continue;
        }
        *pos += t_buf.len() as u64;
        rest.extend_from_slice(&t_buf);
        let Some(end) = rest.iter().rposition(|c| *c == b'\n') else { continue };
        let tail = rest.split_off(end + 1);
        let chunk = std::mem::replace(&mut rest, tail);
        for line in String::from_utf8_lossy(&chunk).lines() {
            let line = line.trim_end_matches('\r');
            if let Some(h) = parser.feed(line) {
                if super::recent(h.at) {
                    super::hit(Src::Rust, h);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ts() -> f64 {
        chrono::DateTime::parse_from_rfc3339("2026-05-18T21:29:29.994Z").unwrap().timestamp_millis() as f64 / 1000.0
    }

    #[test]
    fn binds_patched_and_restored() {
        let src = "bind z +jump;\r\nbind x ~+reload;\r\nbind c \"say hi;+jump\";\r\nbind v +reload;combatlog\r\nbind b +jump;+reload\r\nbind tab \"inventory.toggle\"\r\nbind r \"+reload\"\r\nbind z2 \"forward;sprint\"\r\nbind 0 \"chat.say \\\"/mycar destroy\\\"\"\r\nplain line";
        let out = patched(src).unwrap();
        assert_eq!(out, "bind z +jump;;combatlog\r\nbind x ~+reload;\r\nbind c \"say hi;+jump\";\r\nbind v +reload;combatlog\r\nbind b +jump;+reload;combatlog\r\nbind tab \"inventory.toggle;combatlog\"\r\nbind r \"+reload;combatlog\"\r\nbind z2 \"forward;sprint\"\r\nbind 0 \"chat.say \\\"/mycar destroy\\\"\"\r\nplain line");
        assert!(patched(&out).is_none());
        assert!(patched("bind z +forward\n").is_none());

        let dir = std::env::temp_dir().join(format!("echo-rust-bind-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let keys = dir.join("keys.cfg");
        let _ = std::fs::write(&keys, src);
        let new_text = patch_file(&keys).unwrap();
        assert_eq!(std::fs::read_to_string(&keys).unwrap(), new_text);
        assert_eq!(std::fs::read_to_string(with_suffix(&keys, ".echo-backup")).unwrap(), src);
        assert!(!with_suffix(&keys, ".echo-tmp").exists());
        restore_at(&keys, &with_suffix(&keys, ".echo-backup"), "wrong");
        assert_eq!(std::fs::read_to_string(&keys).unwrap(), new_text);
        restore_at(&keys, &with_suffix(&keys, ".echo-backup"), &fnv1a_hex(new_text.as_bytes()));
        assert_eq!(std::fs::read_to_string(&keys).unwrap(), src);
        assert!(!with_suffix(&keys, ".echo-backup").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn death_row_and_combat_rows() {
        let mut p = Parser::default();
        assert!(p.feed("server: You died: killed by you").is_none());
        let before = now_secs();
        let plain = p.feed("You died: killed by Suicide").unwrap();
        assert_eq!((plain.key, plain.label.as_str(), plain.rank), ("auto_rust_death", "Death", 1));
        assert!(plain.at >= before && plain.at <= now_secs());
        let line = "2026-05-18T21:29:29.994Z|0xad1c|You died: by wolf";
        let h = p.feed(line).unwrap();
        assert_eq!((h.key, h.label.as_str(), h.at), ("auto_rust_death", "Death", ts()));
        assert!(p.feed("2026-05-18T21:29:29.994Z|0xad1c|random message").is_none());
        // a combat row logged plain (old log, no dump header yet) is timed from now
        let before = now_secs();
        let h = p.feed("3.50s you player_76561198012345678 killed 1 2 3 4 5 6 7 8 9 10").unwrap();
        assert_eq!((h.key, h.label.as_str(), h.rank), ("auto_rust_kill", "Kill", 3));
        assert!(h.at >= before - 3.5 - 0.01 && h.at <= now_secs() - 3.5 + 0.01);
        assert!(p.feed("2026-05-18T21:29:29.994Z|0xad1c|time 21:29:29 attacker you").is_none());

        let row = "3,50s you player_76561198012345678 killed a b c d e f g h i j";
        let h = p.feed(row).unwrap();
        assert_eq!((h.key, h.label.as_str(), h.rank, h.at), ("auto_rust_kill", "Kill", 3, ts() - 3.5));
        // same target shortly after is the same dump again
        let row2 = "3,90s you player_76561198012345678 killed a b c d e f g h i j";
        assert!(p.feed(row2).is_none());
        // a different target (second column form) counts, a prefab does not
        let row3 = "1.00s you hits player 76561198000000002 killed a b c d e f g h";
        let h = p.feed(row3).unwrap();
        assert_eq!(h.key, "auto_rust_kill");
        assert_eq!(h.at, ts() - 1.0);
        let row4 = "0.50s you player_corpse killed a b c d e f g h i j";
        assert!(p.feed(row4).is_none());
        let row5 = "0.50s you corpse box killed a b c d e f g h i j";
        assert!(p.feed(row5).is_none());
        // without a timestamped dump header (old plain log) the row's own age is used from now
        let mut q = Parser::default();
        let before = now_secs();
        let h = q.feed(row).unwrap();
        assert_eq!((h.key, h.label.as_str(), h.rank), ("auto_rust_kill", "Kill", 3));
        assert!(h.at >= before - 3.5 - 0.01 && h.at <= now_secs() - 3.5 + 0.01);
    }

    #[test]
    fn combat_rows_mark_headshots() {
        let mut p = Parser::default();
        assert!(p.feed("2026-05-18T21:29:29.994Z|0xad1c|time 21:29:29 attacker you").is_none());
        // the real dump layout: time attacker target weapon ammo area distance old_hp new_hp info hits ...
        let head = "7.50s you player_76561198099999999 bow_hunting.entity arrow_wooden head 30.8m 60.2 25.8 killed 0 1.00 0.62s 0.00m 113";
        let h = p.feed(head).unwrap();
        assert_eq!((h.key, h.label.as_str(), h.rank, h.at), ("auto_rust_kill", "Headshot", 4, ts() - 7.5));
        let leg = "8.50s you player_76561198088888888 bow_hunting.entity arrow_wooden leg 30.8m 60.2 25.8 killed 0 1.00 0.62s 0.00m 113";
        let h = p.feed(leg).unwrap();
        assert_eq!((h.key, h.label.as_str(), h.rank, h.at), ("auto_rust_kill", "Kill", 3, ts() - 8.5));
        // a headshot that only wounded (not killed) is no kill
        assert!(p.feed("9.00s you player_76561198077777777 bow_hunting.entity arrow_wooden head 30.8m 60.2 25.8 wounded 0 1.00 0.62s 0.00m 113").is_none());
        // short form (cols[3] == "player", id in cols[4]): the area is cols[7]
        let short = "1.00s you hits player 76561198066666666 killed x head b c d e f g";
        let h = p.feed(short).unwrap();
        assert_eq!((h.key, h.label.as_str(), h.rank, h.at), ("auto_rust_kill", "Headshot", 4, ts() - 1.0));
    }

    #[test]
    fn steam_fallback_lookup_is_reused() {
        let dir = std::env::temp_dir().join(format!("echo-rust-steam-cache-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::create_dir_all(&dir);
        let mut cache = None;
        let lookups = std::cell::Cell::new(0usize);
        let run = |cache: &mut Option<(f64, Option<PathBuf>)>, at: f64, found: Option<PathBuf>| {
            steam_rust(cache, at, || {
                lookups.set(lookups.get() + 1);
                found
            })
        };
        assert_eq!(run(&mut cache, 100.0, Some(dir.clone())), Some(dir.clone()));
        assert_eq!(run(&mut cache, 110.0, Some(dir.clone())), Some(dir.clone()));
        assert_eq!(lookups.get(), 1);
        // past the window it is looked up again
        assert_eq!(run(&mut cache, 131.0, Some(dir.clone())), Some(dir.clone()));
        assert_eq!(lookups.get(), 2);
        // an install that went away is looked up again right away
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(run(&mut cache, 132.0, None), None);
        assert_eq!(lookups.get(), 3);
        // and a missing one is not looked up again until the window passes
        assert_eq!(run(&mut cache, 140.0, Some(dir.clone())), None);
        assert_eq!(lookups.get(), 3);
    }

    #[test]
    fn logfile_argument_parsing() {
        let cmd = "\"C:\\Temp\\rust_test_clone\\Game\\RustClient.exe\" +connect 127.0.0.1:28037 -logFile \"C:\\Temp\\opencode\\client_test20.log\"";
        assert_eq!(logfile_arg(cmd).as_deref(), Some("C:\\Temp\\opencode\\client_test20.log"));
        assert_eq!(logfile_arg("RustClient.exe -logfile /tmp/rust.log").as_deref(), Some("/tmp/rust.log"));
        assert_eq!(logfile_arg("RustClient.exe -logFile=\"C:\\a b\\out.log\"").as_deref(), Some("C:\\a b\\out.log"));
        assert_eq!(logfile_arg("RustClient.exe /logfile C:\\log.txt").as_deref(), Some("C:\\log.txt"));
        assert!(logfile_arg("RustClient.exe +connect 127.0.0.1:28037").is_none());
    }

    #[test]
    fn target_uses_logfile_or_install_log() {
        let dir = std::env::temp_dir().join(format!("echo-rust-target-{}", std::process::id()));
        let _ = std::fs::create_dir_all(dir.join("cfg"));
        let _ = std::fs::write(dir.join("output_log.txt"), "x");
        let _ = std::fs::write(dir.join("cfg").join("keys.cfg"), "bind z +jump");
        let t = target_for(dir.clone(), None);
        assert_eq!(t.log, dir.join("output_log.txt"));
        assert_eq!(t.keys, dir.join("cfg").join("keys.cfg"));
        let t = target_for(dir.clone(), Some("custom.log".into()));
        assert_eq!(t.log, dir.join("custom.log"));
        let abs = if cfg!(windows) { "C:\\Temp\\rust-custom.log" } else { "/tmp/rust-custom.log" };
        let t = target_for(dir.clone(), Some(abs.into()));
        assert_eq!(t.log, PathBuf::from(abs));
        let t = target_for(dir.clone(), Some("-".into()));
        assert_eq!(t.log, dir.join("output_log.txt"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn old_install_without_logfile_uses_unity_player_log() {
        let root = std::env::temp_dir().join(format!("echo-rust-old-{}", std::process::id()));
        let game = root.join("Game");
        let home = root.join("home");
        let local = home.join("AppData").join("LocalLow").join("Facepunch Studios LTD").join("Rust");
        let _ = std::fs::create_dir_all(game.join("cfg"));
        let _ = std::fs::create_dir_all(game.join("RustClient_Data"));
        let _ = std::fs::create_dir_all(&local);
        let player = local.join("Player.log");
        let text = "Initialize engine version: 2019.4.7f1\r\nYou died: killed by LEOMESSI (76561198649767885)\r\n";
        let _ = std::fs::write(&player, text);
        let _ = std::fs::write(game.join("cfg").join("keys.cfg"), "bind z +jump");
        // without -logFile the old client writes Unity's default Player.log, not output_log.txt
        assert_eq!(pick_log(&game, Some(&home)), player);
        let mut p = Parser::default();
        let hit = text.lines().filter_map(|l| p.feed(l.trim_end_matches('\r'))).next().unwrap();
        assert_eq!((hit.key, hit.label.as_str()), ("auto_rust_death", "Death"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(all(windows, target_pointer_width = "64"))]
    #[test]
    fn own_command_line_is_readable() {
        let cmd = process_command_line(std::process::id()).expect("own command line");
        assert!(!cmd.trim().is_empty());
    }

    /// Manual check against a live Rust client: `cargo test rust:: -- --include-ignored --nocapture`.
    #[cfg(windows)]
    #[test]
    #[ignore]
    fn live_detect_sees_running_game() {
        let procs = echo_core::winutil::processes();
        let running: Vec<_> = procs.iter().filter(|(_, _, n)| n == "rustclient.exe" || n == "rust.exe").collect();
        if running.is_empty() {
            eprintln!("no Rust running; nothing to check");
            return;
        }
        let (dir, log_arg) = running_game().expect("running game dir");
        let mut steam_cache = None;
        let t = detect(&mut steam_cache, now_secs()).expect("target");
        println!("live dir={} log_arg={:?} keys={} log={}", dir.display(), log_arg, t.keys.display(), t.log.display());
        assert!(t.keys.exists(), "missing keys {}", t.keys.display());
        assert!(t.log.exists(), "missing log {}", t.log.display());
        let text = std::fs::read_to_string(&t.log).unwrap();
        let mut p = Parser::default();
        let hits: Vec<_> = text.lines().filter_map(|l| p.feed(l.trim_end_matches('\r'))).collect();
        let keys: Vec<_> = hits.iter().map(|h| (h.key, h.label.as_str())).collect();
        println!("parsed {} hits: {:?}", hits.len(), keys);
        if let Some(a) = log_arg {
            assert_eq!(t.log, PathBuf::from(a), "target should use the process's -logFile");
        }
    }
}
