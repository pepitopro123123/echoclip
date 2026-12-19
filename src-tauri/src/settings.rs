//! User settings, stored as JSON in Echo's folder: %APPDATA%\EchoClip\settings.json (was %APPDATA%\Clipper before
//! 24 Nov 2026 - see data_dir).

use serde::{Deserialize, Serialize};
use std::{fs, path::PathBuf};

#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
pub struct ClipHotkey {
    /// e.g. "Alt+F10", "Shift+KeyC" (KeyboardEvent.code names)
    pub keys: String,
    /// how many seconds this hotkey saves
    pub seconds: u32,
}

/// Per-game choices (Settings > Games).
#[derive(Serialize, Deserialize, Clone, PartialEq, Debug, Default)]
#[serde(default)]
pub struct GameRule {
    pub name: String,
    /// false = pause the replay buffer while this game runs
    pub record: bool,
    /// false = this game's clips stay in the main folder
    pub folder: bool,
}

/// A game added by hand (Settings > Games > Add a game): its program, so Echo treats it as a game even in a window.
#[derive(Serialize, Deserialize, Clone, PartialEq, Debug, Default)]
#[serde(default)]
pub struct MyGame {
    /// the program's file name without ".exe", lower case ("mygame")
    pub exe: String,
    /// the name clips and the game folder get
    pub name: String,
}

/// An app you put on a sound track yourself (Settings > Audio > Add an app).
#[derive(Serialize, Deserialize, Clone, PartialEq, Debug, Default)]
#[serde(default)]
pub struct MyApp {
    /// the program's file name without ".exe", lower case ("sonora"); on Linux the stream's name when it has no program
    pub exe: String,
    pub name: String,
    /// "music", "voice" or "browser"
    pub track: String,
}

/// One cloud account: provider ("filen", "gdrive", "mega", "pcloud", "webdav", "sftp", "s3", "folder"),
/// a label for the UI (email / server), and the folder inside it that holds Echo/.
#[derive(Serialize, Deserialize, Clone, PartialEq, Debug, Default)]
#[serde(default)]
pub struct CloudAccount {
    pub id: u32,
    pub provider: String,
    pub label: String,
    pub root: String,
}

/// Rate control for a recording (Settings > Quality > Recording, 29 Nov 2026). mode "" = the usual way.
#[derive(Clone, PartialEq, Debug, Default)]
pub struct RateCtl {
    pub mode: String,
    pub kbps: u32,
    pub max_kbps: u32,
    pub qp: u32,
    pub cq: u32,
    pub preset: String,
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
#[serde(default)]
pub struct Settings {
    pub hotkeys: Vec<ClipHotkey>,
    /// "native" or a target height like "1440", "1080", "720"
    pub resolution: String,
    pub fps: u32,
    pub bitrate_mbps: u32,
    pub desktop_audio: bool,
    pub desktop_volume: f32,
    pub mic: bool,
    pub mic_volume: f32,
    /// microphone name ("" = Windows default recording device)
    pub mic_device: String,
    /// GitHub #6 (10 Dec 2026, recorder/outdev.rs): the output device desktop sound comes from ("" = the system default)
    /// and the one voice chat comes from ("" = voice apps by name, as before) - for Wave Link, Sonar, VoiceMeeter...
    pub desktop_device: String,
    pub voice_device: String,
    /// extra audio tracks for the game, Discord and browsers (Windows 10 2004+ per-app capture)
    pub app_tracks: bool,
    pub clips_dir: String,
    /// 0 = unlimited
    pub max_storage_gb: u32,
    pub start_with_windows: bool,
    /// Windows: Echo runs as administrator, so its keys reach games that do (adminrun.rs)
    pub run_as_admin: bool,
    /// Windows: when a game runs as administrator and Echo doesn't, Echo restarts itself with admin rights
    /// (one Windows prompt, starts in the tray) - adminrun.rs, 18 Dec 2026
    pub auto_elevate: bool,
    pub start_minimized: bool,
    pub close_to_tray: bool,
    /// Discord status "Playing Echo / Clipping <game>" (discord.rs)
    pub discord_presence: bool,
    /// only while a game is detected (off = all the time Echo runs, the default)
    pub discord_game_only: bool,
    /// the FiveM server and the Counter-Strike 2 mode in the status (playinfo.rs)
    pub discord_details: bool,
    pub sound_on_save: bool,
    pub sound_on_fail: bool,
    /// 0..1
    pub sound_volume: f32,
    /// name clips after the game in front ("Valorant 2026-...") instead of "Clip ..."
    pub name_by_game: bool,
    /// save game clips into <clips>/<Game>/
    pub game_folders: bool,
    /// speech model for auto captions: "base" (fast, ~150 MB) or "small" (more accurate, ~470 MB)
    pub caption_model: String,
    /// "Echo Clip It" (18 Dec 2026): saying "Echo clip it" / "Echo clip that" in the mic saves a clip like a key
    /// (voicecmd.rs)
    pub voice_clip: bool,
    /// screenshot hotkey ("" = off)
    pub screenshot_key: String,
    /// hotkey that drops a bookmark into the buffer ("" = off)
    pub bookmark_key: String,
    /// small "clip saved" popup over games
    pub show_overlay: bool,
    /// library: "On this day" bar with a clip from the same date in an earlier year
    pub on_this_day: bool,
    /// pause the replay buffer after this many idle minutes (0 = never)
    pub idle_pause_min: u32,
    /// what the plain Copy button does: "full", "free", "basic", "nitro" or "custom"
    pub copy_default: String,
    /// Discord upload limits in MB for the Copy menu
    pub discord_free_mb: f64,
    pub discord_basic_mb: f64,
    pub discord_nitro_mb: f64,
    pub discord_custom_mb: f64,
    /// per-game rules (games not listed: record + own folder)
    pub games: Vec<GameRule>,
    /// only keep the replay buffer running while a game is open
    pub only_while_game: bool,
    /// with only_while_game: also record while Discord is in a voice call (29 Nov 2026)
    pub record_discord_calls: bool,
    pub sound_on_mark: bool,
    pub sound_on_shot: bool,
    /// warning sound when the recorder stops by itself
    pub sound_on_stop: bool,
    /// auto-clips: "auto" (a sound of their own), "saved" (the one of a clip), "off"; with a volume of its own
    pub auto_sound: String,
    pub auto_volume: f32,
    /// custom .wav per event ("saved", "failed", "mark", "shot", "stopped", "auto"); missing = built-in sound
    pub sound_files: std::collections::BTreeMap<String, String>,
    /// hotkey that starts / stops a long (full-session) recording ("" = off)
    pub session_key: String,
    /// Share button: Cloudflare R2 bucket
    pub r2_account: String,
    pub r2_key: String,
    pub r2_secret: String,
    pub r2_bucket: String,
    /// public URL of the bucket (r2.dev or custom domain)
    pub r2_url: String,
    /// hotkey that mutes / unmutes the mic ("" = off)
    pub mic_mute_key: String,
    /// hotkey that shows Echo's window / sends it back to the tray ("" = off)
    pub show_key: String,
    /// privacy hotkey: pauses recording and empties the replay buffer, press again to record again ("" = off;
    /// 29 Nov 2026, from iKoch)
    pub privacy_key: String,
    /// empty the replay buffer after every saved clip, so the next clip never repeats the same moments
    pub clear_after_clip: bool,
    /// the app's language ("" = the system's; "en", "de", ... = prototype-native/src/i18n.rs LANGS). 29 Nov 2026
    pub language: String,
    /// push-to-talk: mic is only recorded while this key is held
    pub push_to_talk: bool,
    pub ptt_key: String,
    /// a second and third push-to-talk key (8 Dec 2026: a game's voice chat and its radio). Fields of their own, so
    /// an older Echo reading the file still finds its one key
    pub ptt_key2: String,
    pub ptt_key3: String,
    /// remove background noise (keyboard, fans) from the mic
    pub mic_denoise: bool,
    /// delete clips older than this many days (0 = never); favourites are kept
    pub cleanup_days: u32,
    /// library view: "grid" or "list"
    pub lib_view: String,
    /// monitor to record: Windows device name like "\\.\DISPLAY2", Linux connector like "DP-2" (linuxmon.rs); "" = the main one
    pub monitor: String,
    /// Windows: the graphics card that encodes, by maker ("10de"; "" = Auto, the monitor's card) - encgpu.rs
    pub encoder_gpu: String,
    /// "screen" = whole monitor, "game" = only the game window while a game runs
    pub capture: String,
    /// "h264" (plays everywhere), "hevc" (smaller), "av1" (smallest, newest GPUs)
    pub codec: String,
    /// cloud library: "" (off), "pcloud" or "mega" (login lives in %APPDATA%\\Clipper\\rclone\\echo.conf)
    pub cloud: String,
    /// cloud accounts (rclone remotes acc_<id> in echo.conf); "echo" is an alias (1) or union (2+) over them
    pub cloud_accounts: Vec<CloudAccount>,
    /// Echo Cloud: sign-in token (from the email code), the email, and the server address ("" = built-in)
    pub ec_token: String,
    pub ec_email: String,
    pub ec_api: String,
    /// which clips upload by themselves: "off", "favs" (favourites) or "all" (every new clip + favourites)
    pub cloud_upload: String,
    /// download clips that other PCs (Windows / Linux) uploaded. OFF by default (12 Nov 2026): a clip from another
    /// PC stays in the cloud and streams when it's played; it only lands on this PC when you ask
    pub cloud_download: bool,
    /// 0 = file from when cloud_download was on by default (switched off once in load())
    #[serde(default)]
    pub dl_v: u32,
    /// unix time the cloud was connected: "all" only uploads clips newer than this, sync only downloads newer ones
    pub cloud_since: u64,
    /// what players hear (track 1): "all" = everything on the PC, "apps" = only the apps ticked below (+ mic)
    pub mix_mode: String,
    /// per-app volume (0..2) for the Game / Discord / Browser tracks and the mix
    pub vol_game: f32,
    pub vol_discord: f32,
    pub vol_browser: f32,
    /// music apps (Spotify…) track, a:6
    pub vol_music: f32,
    /// in "apps" mode: which apps go into the mix
    pub mix_game: bool,
    pub mix_discord: bool,
    pub mix_browser: bool,
    pub mix_music: bool,
    /// mic only sends one channel: copy it to both ears
    pub mic_mono: bool,
    /// cloud: delete the PC copy after an automatic upload
    pub cloud_free_after: bool,
    /// cloud share links expire after this many days (0 = never)
    pub link_days: u32,
    /// uploads (cloud, share links) use at most this many Mbit/s; 0 = as fast as the line goes
    pub up_limit: u32,
    /// Echo Premium: copies in Echo Cloud keep up to 1440 lines (off = 1080)
    pub cloud_1440: bool,
    /// with several clouds: where new uploads go. "" = the one with the most free space (old behaviour),
    /// "echocloud" = Echo Cloud while it has room (Discord share links), or a cloud account id ("3")
    pub cloud_target: String,
    /// copy the share link after uploading a clip by hand. OFF by default: a link puts a copy in
    /// Echo Cloud, and Echo Cloud should only fill up when you ask for it
    pub auto_copy_link: bool,
    /// 0 = file from when auto_copy_link was on by default (switched off once in load())
    #[serde(default)]
    pub link_v: u32,
    /// renamed / merged game folders: game (or old folder) name -> folder name ("" = main folder)
    pub folder_alias: std::collections::BTreeMap<String, String>,
    /// apps you removed from "Your games" and never wants treated as a game
    pub not_games: Vec<String>,
    /// games added by hand (8 Dec 2026: a player's game was never noticed - not full screen, not on Echo's list)
    pub my_games: Vec<MyGame>,
    /// apps put on a sound track by hand (Settings > Audio > Add an app; recorder/myapps.rs)
    pub my_apps: Vec<MyApp>,
    /// a full-screen program Echo doesn't know counts as a game (off = only Echo's known games + my_games; 8 Dec 2026,
    /// a player: "annoyed that it starts recording anything that has been fullscreened")
    pub fullscreen_games: bool,
    /// the first-start setup was shown
    pub setup_done: bool,
    /// re-encode clips older than shrink_days to about half their size while the PC is idle
    pub shrink_old: bool,
    pub shrink_days: u32,
    /// shrink with AV1 instead of H.264 when this PC can encode AND play AV1 in hardware (same quality at about half the size)
    pub shrink_av1: bool,
    /// record with constant quality capped at bitrate_mbps instead of a constant bitrate (smaller clips, same sharpness in action)
    pub smart_bitrate: bool,
    /// show the mouse pointer in recordings (games that hide it stay without; menus, phones, inventories show it)
    pub capture_cursor: bool,
    /// share links play a copy with the watermark (slower to make); off = the clip itself, fast
    pub share_watermark: bool,
    /// quality level for smart bitrate (0-100, higher = sharper and bigger): 72 balanced, 82 high, 90 very high
    pub smart_quality: u32,
    /// settings version for smart bitrate: 0 = file from before it existed (migrated once in load())
    #[serde(default)]
    pub smart_v: u32,
    /// 0 = file from before the Linux screenshot key moved off Shift+F10 (migrated once in load())
    #[serde(default)]
    pub shot_key_v: u32,
    /// 0 = file from before "Pause when idle" was on by default (migrated once in load())
    #[serde(default)]
    pub idle_v: u32,
    /// password of the encrypted rclone cloud config (echo.conf, Windows); made by Echo, never shown
    pub rclone_pass: String,
    /// controller combo that saves a clip (XInput bits, 0 = off) and its length (0 = first hotkey's length)
    pub pad_buttons: u16,
    pub pad_seconds: u32,
    /// animated watermark on exports, Discord-size copies, montages and GIFs (recorded clips stay clean):
    /// "link" (default since 12 Nov 2026) = Echo + "echoclip.link", "echo" = just Echo, "off" (an old "kimbo" counts as "link")
    pub watermark_style: String,
    /// colour theme (Settings > Appearance): "" = Violet, "ocean", "ember", …, "custom" = theme_accent + theme_bg
    pub theme: String,
    pub theme_accent: String,
    pub theme_bg: String,
    /// small highlight colour (progress bars, trim handles…), custom theme only; "" = yellow
    pub theme_hi: String,
    /// update channel (17 Nov 2026): "" = stable (everyone), "beta", "dev" (testers, needs channel_pass)
    pub update_channel: String,
    /// the shared dev-channel code the server checks (sent as x-echo-code). "pass" in the name = left out of Send log
    pub channel_pass: String,
    /// Settings > Quality > Recording (29 Nov 2026): what the Record button records with. ""/0 = the same as
    /// Clipping. A recording restarts the recorder once with these (recorder.rs REC_MODE) and back on Stop.
    pub rec_resolution: String,
    /// Record starts by itself when a game opens and saves when it closes (autorec.rs in the app)
    pub auto_record: bool,
    pub rec_fps: u32,
    /// bitrate in kbps (CBR / VBR average); 0 = Clipping's
    pub rec_kbps: u32,
    /// rate control: "" = like Clipping (smart bitrate / CBR), "cbr", "vbr", "cqp", "cq" (Windows: quality 1-100)
    pub rec_rc: String,
    /// VBR's most in busy moments (kbps); 0 = 1.5x the average
    pub rec_max_kbps: u32,
    /// CQP: the fixed QP, 0-51 (lower = sharper and bigger)
    pub rec_qp: u32,
    /// CQ (Windows): quality 1-100
    pub rec_cq: u32,
    /// Linux (gpu-screen-recorder only has steps for VBR / QP): medium, high, very_high, ultra
    pub rec_preset: String,
    /// what the encoder is asked for right now - only set by for_recording(), never saved
    #[serde(skip)]
    pub rc: RateCtl,
    /// Settings > Quality: the tab shown last ("clip" / "rec"; "" = Clipping)
    pub quality_tab: String,
}

impl Default for Settings {
    fn default() -> Self {
        let home = std::env::var("USERPROFILE")
            .or_else(|_| std::env::var("HOME"))
            .unwrap_or_else(|_| ".".into());
        Settings {
            hotkeys: vec![
                ClipHotkey { keys: "Alt+F10".into(), seconds: 30 },
                ClipHotkey { keys: "Alt+F11".into(), seconds: 180 },
            ],
            resolution: "native".into(),
            fps: 60,
            bitrate_mbps: 33,
            desktop_audio: true,
            desktop_volume: 1.0,
            mic: true,
            mic_volume: 1.0,
            mic_device: String::new(),
            desktop_device: String::new(),
            voice_device: String::new(),
            app_tracks: true,
            clips_dir: PathBuf::from(home).join("Videos").join("EchoClips").to_string_lossy().into(),
            max_storage_gb: 0,
            start_with_windows: false,
            run_as_admin: false,
            auto_elevate: true,
            start_minimized: false,
            close_to_tray: true,
            discord_presence: true,
            discord_game_only: false,
            discord_details: true,
            sound_on_save: true,
            sound_on_fail: true,
            sound_volume: 0.6,
            name_by_game: true,
            game_folders: true,
            caption_model: "base".into(),
            voice_clip: false,
            // Linux: Shift+F10 opens context menus in GTK/KDE apps and clashed with the developer's screenshot tool
            screenshot_key: if cfg!(target_os = "linux") { "Alt+F12" } else { "Shift+F10" }.into(),
            shot_key_v: 1,
            idle_v: 1,
            bookmark_key: "Shift+F9".into(),
            show_overlay: true,
            on_this_day: true,
            idle_pause_min: 10,
            copy_default: "full".into(),
            discord_free_mb: 20.0,
            discord_basic_mb: 50.0,
            discord_nitro_mb: 1000.0,
            discord_custom_mb: 100.0,
            games: Vec::new(),
            only_while_game: false,
            record_discord_calls: false,
            sound_on_mark: true,
            sound_on_shot: true,
            sound_on_stop: true,
            auto_sound: "auto".into(),
            auto_volume: 0.5,
            sound_files: Default::default(),
            session_key: String::new(),
            r2_account: String::new(),
            r2_key: String::new(),
            r2_secret: String::new(),
            r2_bucket: String::new(),
            r2_url: String::new(),
            mic_mute_key: String::new(),
            show_key: String::new(),
            privacy_key: String::new(),
            clear_after_clip: false,
            language: String::new(),
            push_to_talk: false,
            ptt_key: String::new(),
            ptt_key2: String::new(),
            ptt_key3: String::new(),
            mic_denoise: true,
            cleanup_days: 0,
            lib_view: "grid".into(),
            folder_alias: Default::default(),
            not_games: Vec::new(),
            my_games: Vec::new(),
            my_apps: Vec::new(),
            fullscreen_games: true,
            setup_done: false,
            shrink_old: false,
            shrink_days: 30,
            shrink_av1: true,
            smart_bitrate: true,
            capture_cursor: true,
            share_watermark: true,
            smart_quality: 72,
            smart_v: 1,
            rclone_pass: String::new(),
            pad_buttons: 0,
            pad_seconds: 0,
            watermark_style: "link".into(),
            // Linux follows the desktop's light/dark setting by default (AppImageHub); Windows stays Violet
            theme: if cfg!(target_os = "linux") { "system".into() } else { String::new() },
            theme_accent: String::new(),
            theme_bg: String::new(),
            theme_hi: String::new(),
            monitor: String::new(),
            encoder_gpu: String::new(),
            mix_mode: "all".into(),
            vol_game: 1.0,
            vol_discord: 1.0,
            vol_browser: 1.0,
            vol_music: 1.0,
            mix_game: true,
            mix_discord: true,
            mix_browser: false,
            mix_music: false,
            mic_mono: false,
            cloud_free_after: false,
            link_days: 0,
            up_limit: 0,
            cloud_1440: false,
            cloud_target: String::new(),
            auto_copy_link: false,
            link_v: 1,
            cloud: String::new(),
            cloud_accounts: Vec::new(),
            ec_token: String::new(),
            ec_email: String::new(),
            ec_api: String::new(),
            cloud_upload: "favs".into(),
            cloud_download: false,
            dl_v: 1,
            cloud_since: 0,
            capture: "screen".into(),
            codec: "h264".into(),
            update_channel: String::new(),
            channel_pass: String::new(),
            rec_resolution: String::new(),
            rec_fps: 0,
            auto_record: false,
            rec_kbps: 0,
            rec_rc: String::new(),
            rec_max_kbps: 0,
            rec_qp: 20,
            rec_cq: 75,
            rec_preset: "very_high".into(),
            rc: RateCtl::default(),
            quality_tab: String::new(),
        }
    }
}

// ---------- Echo's own folder ----------
// %APPDATA%\EchoClip (Linux: ~/.config/EchoClip - rec_core::early_env points APPDATA there; Flatpak: inside its own
// config folder). Until 24 Nov 2026 it was "Clipper", the app's first test name. The Echo that holds the single-instance lock renames it ONCE at start (move_old_folder):
// one rename = everything moves or nothing does, so settings, sign-ins, stickers and downloaded tools are never split.
// If the rename can't happen (a file in use, a folder with the new name that isn't Echo's), Echo simply keeps using
// "Clipper" and tries again next start. Afterwards a link named "Clipper" points at the new folder, so an older Echo
// (installed again by hand) and an older Lasso still find everything.

/// the folder's name now / before 24 Nov 2026
pub const DIR_NAME: &str = "EchoClip";
pub const OLD_DIR_NAME: &str = "Clipper";
/// written into the new folder once it's Echo's (moved or made new) - a folder with that name without it isn't trusted
const DIR_MARK: &str = ".echo-folder";

fn dir_base() -> PathBuf {
    std::env::var("APPDATA").map(PathBuf::from).unwrap_or_else(|_| std::env::temp_dir())
}

/// Echo's folder (settings.json, games.json, icons, stickers, ffmpeg, whisper, rclone, ...). Worked out on every call
/// (a stat or two), never kept: a path read before the move still works through the "Clipper" link.
pub fn data_dir() -> PathBuf {
    data_dir_in(&dir_base())
}

pub fn data_dir_in(base: &std::path::Path) -> PathBuf {
    let new = base.join(DIR_NAME);
    if new.join(DIR_MARK).exists() {
        return new;
    }
    let old = base.join(OLD_DIR_NAME);
    if old.exists() {
        return old;
    }
    new
}

/// Once at start, only by the Echo that holds the single-instance lock: "Clipper" -> "EchoClip". Returns a line for
/// the log.
pub fn move_old_folder() -> String {
    move_old_folder_in(&dir_base())
}

pub fn move_old_folder_in(base: &std::path::Path) -> String {
    let new = base.join(DIR_NAME);
    let old = base.join(OLD_DIR_NAME);
    let mark = |d: &std::path::Path| {
        let _ = fs::write(d.join(DIR_MARK), "Echo's settings folder (it was called Clipper before 24 Nov 2026). Please leave this file here.\n");
    };
    if new.join(DIR_MARK).exists() {
        return String::new(); // done before
    }
    let old_meta = fs::symlink_metadata(&old).ok();
    let old_is_link = old_meta.as_ref().is_some_and(|m| m.file_type().is_symlink());
    let old_is_dir = old_meta.as_ref().is_some_and(|m| m.is_dir()) && !old_is_link;
    if old_is_dir {
        if new.exists() {
            return format!("folder: {DIR_NAME} already exists but isn't Echo's - staying in {OLD_DIR_NAME}");
        }
        if let Err(e) = fs::rename(&old, &new) {
            return format!("folder: couldn't rename {OLD_DIR_NAME} to {DIR_NAME} ({e}) - staying in {OLD_DIR_NAME}, trying again next start");
        }
        mark(&new);
        let link = link_old_name(&old, &new);
        return format!("folder: {OLD_DIR_NAME} renamed to {DIR_NAME}{link}");
    }
    if old_meta.is_none() {
        // a new install (or the old name is gone): this is Echo's folder from now on
        let _ = fs::create_dir_all(&new);
        mark(&new);
        return String::new();
    }
    String::new()
}

/// the old name as a link to the new folder (Windows: a directory junction - no admin rights needed; Linux: a
/// symlink). Best effort: without it only an OLDER Echo / Lasso wouldn't find the settings.
fn link_old_name(old: &std::path::Path, new: &std::path::Path) -> String {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let ok = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(old)
            .arg(new)
            .creation_flags(0x0800_0000) // CREATE_NO_WINDOW
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        if ok { ", old name links to it".into() } else { " (no link with the old name)".into() }
    }
    #[cfg(not(windows))]
    {
        let _ = new;
        match std::os::unix::fs::symlink(DIR_NAME, old) {
            Ok(()) => ", old name links to it".into(),
            Err(e) => format!(" (no link with the old name: {e})"),
        }
    }
}

impl Settings {
    /// names of the secret fields (keyring item names on Linux)
    const SECRETS: [&'static str; 4] = ["ec_token", "r2_key", "r2_secret", "rclone_pass"];

    pub fn path() -> PathBuf {
        data_dir().join("settings.json")
    }

    pub fn load() -> Self {
        // 11 Nov 2026: a UTF-8 byte-order mark (Windows PowerShell 5 `Set-Content -Encoding utf8`, some editors)
        // made serde refuse the file = defaults: Videos\EchoClips, signed out, and the next save overwrote it all
        // 16 Dec 2026: a damaged file reads the copy from the last save (safesave.rs)
        let mut s: Self = crate::safesave::read(&Self::path())
            .and_then(|s| serde_json::from_str(s.trim_start_matches('\u{feff}')).ok())
            .unwrap_or_default();
        // sign-in token and keys are saved encrypted (see `secret`); older files have them in plain text
        let plain = [&s.ec_token, &s.r2_key, &s.r2_secret, &s.rclone_pass].iter()
            .any(|v| !v.is_empty() && !v.starts_with(secret::PFX) && !v.starts_with(secret::KS));
        let stored = [s.ec_token.clone(), s.r2_key.clone(), s.r2_secret.clone(), s.rclone_pass.clone()];
        // Linux at login: the keyring may start a moment after Echo - wait for it a little (only then)
        for attempt in 0..3 {
            for ((n, v), raw) in Self::SECRETS.iter().zip([&mut s.ec_token, &mut s.r2_key, &mut s.r2_secret, &mut s.rclone_pass]).zip(&stored) {
                *v = secret::unprotect(n, raw);
                let _ = n;
            }
            if !secret::keyring_down() || attempt == 2 { break; }
            std::thread::sleep(std::time::Duration::from_secs(2));
        }
        if plain && secret::available() {
            let _ = s.save();
        }
        // Smart bitrate arrived: the old bitrate becomes the AVERAGE (Balanced = 60% of the maximum),
        // so clips stay about the same size, busy moments get up to ~1.7x the bits, and nothing gets softer.
        if s.smart_v < 1 {
            let max = (s.bitrate_mbps as f64 / 0.6).round() as u32;
            if max <= 80 {
                s.smart_bitrate = true;
                s.smart_quality = 72;
                s.bitrate_mbps = max.max(4);
            } else {
                // very high fixed bitrates (over 48 Mbps) can't keep their average under the 80 Mbps ceiling:
                // they stay on the fixed bitrate they chose, so nobody's quality drops
                s.smart_bitrate = false;
            }
            s.smart_v = 1;
            let _ = s.save();
        }
        // Linux: the old default screenshot key Shift+F10 (= "open context menu" in Linux apps) becomes Alt+F12.
        // Only the untouched default changes; a key someone picked himself stays.
        // "Copy the link after uploading" was on by default and quietly filled Echo Cloud with share copies:
        // off once for everyone (switch it on again in Settings › Sharing)
        if s.link_v < 1 {
            s.auto_copy_link = false;
            s.link_v = 1;
            let _ = s.save();
        }
        // "Get clips from my other PCs" was on by default: every new clip from another PC was downloaded here by
        // itself, while I wanted it to stay in the cloud and stream (12 Nov 2026) - off once for everyone
        // (switch it on again in Settings › Cloud › Sync)
        if s.dl_v < 1 {
            s.cloud_download = false;
            s.dl_v = 1;
            let _ = s.save();
        }
        if s.shot_key_v < 1 {
            if cfg!(target_os = "linux") && s.screenshot_key == "Shift+F10" {
                s.screenshot_key = "Alt+F12".into();
            }
            s.shot_key_v = 1;
            let _ = s.save();
        }
        // Dec 2026: "Pause when idle" after 10 min for everyone who had left it at Never (the default then): a PC left on
        // with Echo kept writing the buffer all day. It never pauses during a game or a voice call.
        if s.idle_v < 1 {
            if s.idle_pause_min == 0 {
                s.idle_pause_min = 10;
            }
            s.idle_v = 1;
            let _ = s.save();
        }
        crate::net::set_up_limit(s.up_limit);
        s
    }

    pub fn save(&self) -> Result<(), String> {
        crate::net::set_up_limit(self.up_limit);
        let p = Self::path();
        if let Some(d) = p.parent() {
            fs::create_dir_all(d).map_err(|e| e.to_string())?;
        }
        let mut out = self.clone();
        for (n, v) in Self::SECRETS.iter().zip([&mut out.ec_token, &mut out.r2_key, &mut out.r2_secret, &mut out.rclone_pass]) {
            *v = secret::protect(n, v);
        }
        let mut all = serde_json::to_value(&out).map_err(|e| e.to_string())?;
        keep_other_keys(&mut all, &fs::read_to_string(&p).unwrap_or_default());
        // write next to it, then swap: a crash mid-write can't leave a half settings file
        let tmp = p.with_extension("json.tmp");
        crate::safesave::write(&p, &tmp, &serde_json::to_string_pretty(&all).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?; // flushed, .bak kept
        secret::private_file(&tmp);
        fs::rename(&tmp, &p).or_else(|_| fs::copy(&tmp, &p).map(|_| ()).and_then(|_| fs::remove_file(&tmp))).map_err(|e| e.to_string())
    }

    /// the push-to-talk keys that are set (up to three), first one first
    pub fn ptt_keys(&self) -> Vec<&str> {
        [self.ptt_key.as_str(), self.ptt_key2.as_str(), self.ptt_key3.as_str()].into_iter().filter(|k| !k.is_empty()).collect()
    }

    /// Longest clip any hotkey can ask for = how much the buffer must hold.
    pub fn buffer_seconds(&self) -> u32 {
        self.hotkeys.iter().map(|h| h.seconds).max().unwrap_or(30).clamp(10, 1800)
    }

    /// The replay buffer while Record runs with its own settings: clips still work, but the buffer takes no more space
    /// than the Clipping one (a 200 Mbps Record with a 5 min buffer would be 7.5 GB, in RAM on Linux) - at least 30 s.
    pub fn rec_buffer_seconds(&self) -> u32 {
        let (secs, clip, rec) = (self.buffer_seconds(), self.bitrate_mbps.max(1), self.for_recording().bitrate_mbps.max(1));
        (secs as u64 * clip as u64 / rec as u64).clamp(30.min(secs as u64), secs as u64) as u32
    }

    /// Folder a game's clips go into (after renames / merges); "" = main folder.
    pub fn game_folder(&self, game: &str) -> String {
        let mut f = game.to_string();
        for _ in 0..8 {
            match self.folder_alias.iter().find(|(k, _)| k.eq_ignore_ascii_case(&f)) {
                Some((_, v)) if !v.eq_ignore_ascii_case(&f) => f = v.clone(),
                _ => break,
            }
            if f.is_empty() {
                break;
            }
        }
        f
    }

    pub fn game_rule(&self, name: &str) -> GameRule {
        self.games.iter().find(|g| g.name.eq_ignore_ascii_case(name)).cloned()
            .unwrap_or(GameRule { name: name.into(), record: true, folder: true })
    }

    /// The settings a Record-button recording uses: Clipping's, with Settings > Quality > Recording's on top.
    pub fn for_recording(&self) -> Settings {
        let mut s = self.clone();
        if !self.rec_resolution.is_empty() {
            s.resolution = self.rec_resolution.clone();
        }
        if self.rec_fps > 0 {
            s.fps = self.rec_fps.clamp(10, 360);
        }
        let kbps = if self.rec_kbps > 0 { self.rec_kbps.clamp(1000, 500_000) } else { self.bitrate_mbps * 1000 };
        if self.rec_kbps > 0 {
            s.bitrate_mbps = kbps.div_ceil(1000);
        }
        if matches!(self.rec_rc.as_str(), "cbr" | "vbr" | "cqp" | "cq") {
            let max = if self.rec_max_kbps > 0 { self.rec_max_kbps.clamp(kbps, 800_000) } else { kbps / 2 * 3 };
            s.smart_bitrate = false;
            s.rc = RateCtl { mode: self.rec_rc.clone(), kbps, max_kbps: max, qp: self.rec_qp.min(51), cq: self.rec_cq.clamp(1, 100), preset: self.rec_preset.clone() };
            if self.rec_rc == "vbr" {
                // the buffer / pipe sizes follow bitrate_mbps: give them room for the peaks
                s.bitrate_mbps = max.div_ceil(1000);
            }
        }
        s
    }

    /// Does a recording need its own recorder start (its settings differ from Clipping's)?
    pub fn recording_differs(&self) -> bool {
        let r = self.for_recording();
        r.resolution != self.resolution || r.fps != self.fps || r.bitrate_mbps != self.bitrate_mbps || !r.rc.mode.is_empty()
    }

    /// Does changing from `self` to `new` require restarting the recorder?
    pub fn recorder_changed(&self, new: &Settings) -> bool {
        self.resolution != new.resolution
            || self.fps != new.fps
            || self.bitrate_mbps != new.bitrate_mbps
            || self.smart_bitrate != new.smart_bitrate
            || self.capture_cursor != new.capture_cursor
            || self.smart_quality != new.smart_quality
            || self.desktop_audio != new.desktop_audio
            || self.mic != new.mic
            || self.mic_device != new.mic_device
            || self.desktop_device != new.desktop_device
            || self.voice_device != new.voice_device
            || self.app_tracks != new.app_tracks
            || self.mic_denoise != new.mic_denoise
            || self.monitor != new.monitor
            || self.encoder_gpu != new.encoder_gpu
            || self.capture != new.capture
            || self.codec != new.codec
            || self.buffer_seconds() != new.buffer_seconds()
    }

}

/// Secrets in settings.json (Echo Cloud sign-in, R2 keys, the cloud config password).
/// Windows: encrypted for the signed-in Windows user (DPAPI) and saved as "enc:<hex>" - no password, no prompt.
/// Linux: kept in the desktop keyring (KDE Wallet / GNOME Keyring); the file only says "ks:".
/// Without a keyring they stay in the file, which only this user can read.
/// A copy of the file on another PC / user can't be read (Echo then just asks to sign in again).
pub mod secret {
    use std::collections::{HashMap, HashSet};
    use std::sync::Mutex;

    pub const PFX: &str = "enc:";
    pub const KS: &str = "ks:";
    /// Linux: value last written to / read from the keyring per field (no D-Bus call when nothing changed)
    static LAST: Mutex<Option<HashMap<String, String>>> = Mutex::new(None);
    /// Linux: fields whose keyring item couldn't be read this run (keyring not running / locked):
    /// their "ks:" mark stays in the file, so nothing is lost
    static DOWN: Mutex<Option<HashSet<String>>> = Mutex::new(None);

    fn last(name: &str) -> Option<String> { LAST.lock().ok()?.as_ref()?.get(name).cloned() }
    fn set_last(name: &str, v: &str) { if let Ok(mut g) = LAST.lock() { g.get_or_insert_with(HashMap::new).insert(name.into(), v.into()); } }
    fn is_down(name: &str) -> bool { DOWN.lock().ok().and_then(|g| g.as_ref().map(|s| s.contains(name))).unwrap_or(false) }
    fn set_down(name: &str, down: bool) {
        if let Ok(mut g) = DOWN.lock() {
            let s = g.get_or_insert_with(HashSet::new);
            if down { s.insert(name.into()); } else { s.remove(name); }
        }
    }
    /// Some secret couldn't be read because the keyring wasn't there (Linux).
    pub fn keyring_down() -> bool { DOWN.lock().ok().and_then(|g| g.as_ref().map(|s| !s.is_empty())).unwrap_or(false) }

    pub fn available() -> bool {
        #[cfg(windows)]
        { true }
        #[cfg(target_os = "linux")]
        { crate::keyring_linux::available() }
        #[cfg(not(any(windows, target_os = "linux")))]
        { false }
    }

    pub fn protect(name: &str, v: &str) -> String {
        if v.starts_with(PFX) || v.starts_with(KS) { return v.to_string(); }
        #[cfg(target_os = "linux")]
        {
            if v.is_empty() {
                // couldn't read it this run: keep the mark; signed out for real: remove it from the keyring
                if is_down(name) { return KS.into(); }
                if last(name).is_some_and(|l| !l.is_empty()) { crate::keyring_linux::delete(name); set_last(name, ""); }
                return String::new();
            }
            if !available() { return v.to_string(); }
            if last(name).as_deref() == Some(v) { return KS.into(); }
            return match crate::keyring_linux::store(name, v) {
                Ok(()) => { set_last(name, v); set_down(name, false); KS.into() }
                Err(_) => v.to_string(),
            };
        }
        #[allow(unreachable_code)]
        {
            let _ = (name, last as fn(&str) -> Option<String>, set_last as fn(&str, &str), is_down as fn(&str) -> bool);
            if v.is_empty() || !available() { return v.to_string(); }
            match imp::protect(v.as_bytes()) {
                Some(b) => format!("{PFX}{}", b.iter().map(|x| format!("{x:02x}")).collect::<String>()),
                None => v.to_string(),
            }
        }
    }

    /// "" when it can't be read (file from another PC / user, keyring not there).
    pub fn unprotect(name: &str, v: &str) -> String {
        if v == KS {
            #[cfg(target_os = "linux")]
            return match crate::keyring_linux::load(name) {
                Ok(s) => { set_last(name, &s); set_down(name, false); s }
                Err(crate::keyring_linux::Miss::NotFound) => { set_down(name, false); String::new() }
                Err(crate::keyring_linux::Miss::Unavailable) => { set_down(name, true); String::new() }
            };
            #[allow(unreachable_code)]
            { let _ = (name, set_down as fn(&str, bool)); return String::new(); }
        }
        let Some(h) = v.strip_prefix(PFX) else { return v.to_string() };
        if h.len() % 2 != 0 { return String::new(); }
        let bytes: Option<Vec<u8>> = (0..h.len()).step_by(2).map(|i| u8::from_str_radix(&h[i..i + 2], 16).ok()).collect();
        bytes.and_then(|b| imp::unprotect(&b)).and_then(|b| String::from_utf8(b).ok()).unwrap_or_default()
    }

    /// Only this user may read the file (Linux; on Windows %APPDATA% is per-user already).
    pub fn private_file(p: &std::path::Path) {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o600));
        }
        #[cfg(not(unix))]
        let _ = p;
    }

    #[cfg(windows)]
    mod imp {
        use windows::Win32::Foundation::{LocalFree, HLOCAL};
        use windows::Win32::Security::Cryptography::{CryptProtectData, CryptUnprotectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB};

        fn take(out: CRYPT_INTEGER_BLOB) -> Vec<u8> {
            // SAFETY: CryptProtectData / CryptUnprotectData filled `out` with a block of cbData bytes that we own until LocalFree.
            let v = unsafe { std::slice::from_raw_parts(out.pbData, out.cbData as usize) }.to_vec();
            // SAFETY: the block from CryptProtectData / CryptUnprotectData, freed once, after the copy.
            unsafe { let _ = LocalFree(HLOCAL(out.pbData as *mut core::ffi::c_void)); }
            v
        }
        pub fn protect(data: &[u8]) -> Option<Vec<u8>> {
            let inp = CRYPT_INTEGER_BLOB { cbData: data.len() as u32, pbData: data.as_ptr() as *mut u8 };
            let mut out = CRYPT_INTEGER_BLOB::default();
            // SAFETY: inp points at `data`, which outlives the call; Windows allocates `out`.
            unsafe { CryptProtectData(&inp, windows::core::w!("Echo"), None, None, None, CRYPTPROTECT_UI_FORBIDDEN, &mut out) }.ok()?;
            Some(take(out))
        }
        pub fn unprotect(data: &[u8]) -> Option<Vec<u8>> {
            let inp = CRYPT_INTEGER_BLOB { cbData: data.len() as u32, pbData: data.as_ptr() as *mut u8 };
            let mut out = CRYPT_INTEGER_BLOB::default();
            // SAFETY: inp points at `data`, which outlives the call; Windows allocates `out`.
            unsafe { CryptUnprotectData(&inp, None, None, None, None, CRYPTPROTECT_UI_FORBIDDEN, &mut out) }.ok()?;
            Some(take(out))
        }
    }

    #[cfg(not(windows))]
    mod imp {
        #[allow(dead_code)]
        pub fn protect(_: &[u8]) -> Option<Vec<u8>> { None }
        pub fn unprotect(_: &[u8]) -> Option<Vec<u8>> { None }
    }
}

/// The window keeps a few keys of its own in this file (lang_asked, theme_rgb, native_seen_version, ...). They aren't
/// fields here, so every save from the recorder threw them away: the language list came back after an update and the
/// rainbow colours were gone. Keys the file has and the new settings don't are carried over.
fn keep_other_keys(new: &mut serde_json::Value, file: &str) {
    let old = serde_json::from_str(file.trim_start_matches('\u{feff}'));
    if let (Some(new), Ok(serde_json::Value::Object(old))) = (new.as_object_mut(), old) {
        for (k, v) in old {
            new.entry(k).or_insert(v);
        }
    }
}

/// the settings key a push-to-talk button in Settings > Hotkeys writes ("ptt" / "ptt2" / "ptt3"), None for others
pub fn ptt_slot(id: &str) -> Option<&'static str> {
    match id {
        "ptt" => Some("ptt_key"),
        "ptt2" => Some("ptt_key2"),
        "ptt3" => Some("ptt_key3"),
        _ => None,
    }
}

#[cfg(test)]
mod folder_tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("echo-folder-test-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    /// 24 Nov 2026: an update moves the old "Clipper" folder in one go - nothing left behind, nothing lost, and the
    /// old name still leads to the same files (older Echo / Lasso)
    #[test]
    fn old_folder_moves_once_and_keeps_everything() {
        let b = scratch("move");
        let old = b.join(OLD_DIR_NAME);
        fs::create_dir_all(old.join("rclone")).unwrap();
        fs::write(old.join("settings.json"), "{\"clips_dir\":\"X\"}").unwrap();
        fs::write(old.join("rclone").join("echo.conf"), "login").unwrap();
        assert_eq!(data_dir_in(&b), old, "before the move the old folder is used");
        let line = move_old_folder_in(&b);
        assert!(line.contains("renamed"), "{line}");
        let new = b.join(DIR_NAME);
        assert_eq!(data_dir_in(&b), new);
        assert_eq!(fs::read_to_string(new.join("settings.json")).unwrap(), "{\"clips_dir\":\"X\"}");
        assert_eq!(fs::read_to_string(new.join("rclone").join("echo.conf")).unwrap(), "login");
        if line.contains("links to it") {
            // through the old name: the same file
            assert_eq!(fs::read_to_string(old.join("settings.json")).unwrap(), "{\"clips_dir\":\"X\"}");
        }
        // a second start changes nothing
        assert_eq!(move_old_folder_in(&b), "");
        assert_eq!(data_dir_in(&b), new);
        let _ = fs::remove_dir_all(&b);
    }

    /// a new install gets the new folder straight away; an older Echo installed later can't pull it back to "Clipper"
    #[test]
    fn new_install_uses_the_new_name() {
        let b = scratch("fresh");
        assert_eq!(data_dir_in(&b), b.join(DIR_NAME));
        move_old_folder_in(&b);
        assert!(b.join(DIR_NAME).join(DIR_MARK).exists());
        fs::create_dir_all(b.join(OLD_DIR_NAME)).unwrap(); // an old Echo made its own folder
        assert_eq!(data_dir_in(&b), b.join(DIR_NAME));
        assert_eq!(move_old_folder_in(&b), "");
        let _ = fs::remove_dir_all(&b);
    }

    /// a folder with the new name that isn't Echo's is never taken over or merged: Echo stays in "Clipper"
    #[test]
    fn someone_elses_folder_is_left_alone() {
        let b = scratch("clash");
        fs::create_dir_all(b.join(OLD_DIR_NAME)).unwrap();
        fs::write(b.join(OLD_DIR_NAME).join("settings.json"), "mine").unwrap();
        fs::create_dir_all(b.join(DIR_NAME)).unwrap();
        fs::write(b.join(DIR_NAME).join("other.txt"), "not Echo's").unwrap();
        let line = move_old_folder_in(&b);
        assert!(line.contains("staying in"), "{line}");
        assert_eq!(data_dir_in(&b), b.join(OLD_DIR_NAME));
        assert_eq!(fs::read_to_string(b.join(OLD_DIR_NAME).join("settings.json")).unwrap(), "mine");
        assert!(!b.join(DIR_NAME).join(DIR_MARK).exists());
        let _ = fs::remove_dir_all(&b);
    }

    /// a file held open without delete sharing (Windows) blocks the rename: Echo keeps using "Clipper", nothing is
    /// half moved, and the next start tries again
    #[cfg(windows)]
    #[test]
    fn a_busy_folder_stays_where_it_is() {
        use std::os::windows::fs::OpenOptionsExt;
        let b = scratch("busy");
        let old = b.join(OLD_DIR_NAME);
        fs::create_dir_all(&old).unwrap();
        fs::write(old.join("settings.json"), "keep").unwrap();
        let held = fs::OpenOptions::new().read(true).share_mode(1).open(old.join("settings.json")).unwrap(); // FILE_SHARE_READ only
        let line = move_old_folder_in(&b);
        assert!(line.contains("couldn't rename"), "{line}");
        assert_eq!(data_dir_in(&b), old);
        assert!(!b.join(DIR_NAME).exists());
        drop(held);
        assert!(move_old_folder_in(&b).contains("renamed"));
        assert_eq!(data_dir_in(&b), b.join(DIR_NAME));
        let _ = fs::remove_dir_all(&b);
    }
}

#[cfg(test)]
mod recording_tests {
    use super::*;

    #[test]
    fn up_to_three_push_to_talk_keys_count() {
        let mut s = Settings::default();
        assert!(s.ptt_keys().is_empty());
        s.ptt_key = "KeyV".into();
        s.ptt_key3 = "F14".into();
        assert_eq!(s.ptt_keys(), vec!["KeyV", "F14"], "an empty middle one is skipped");
        assert_eq!((ptt_slot("ptt2"), ptt_slot("mute")), (Some("ptt_key2"), None));
    }

    /// 29 Nov 2026: Settings > Quality > Recording - empty = Clipping's settings, no extra recorder start
    #[test]
    fn recording_falls_back_to_clipping() {
        let mut s = Settings::default();
        assert!(!s.recording_differs());
        assert_eq!(s.for_recording().fps, s.fps);
        s.rec_fps = 120;
        s.rec_kbps = 900_000;
        let r = s.for_recording();
        assert_eq!((r.fps, r.bitrate_mbps, r.resolution.as_str()), (120, 500, "native"));
        assert!(s.recording_differs());
        s.rec_fps = s.fps;
        s.rec_kbps = 0;
        assert!(!s.recording_differs(), "the same values as Clipping = no restart");
        s.rec_rc = "cqp".into();
        s.rec_qp = 70;
        let r = s.for_recording();
        assert!(s.recording_differs() && !r.smart_bitrate);
        assert_eq!((r.rc.mode.as_str(), r.rc.qp, r.rc.kbps), ("cqp", 51, s.bitrate_mbps * 1000));
        s.rec_rc = "vbr".into();
        s.rec_kbps = 20_000;
        let r = s.for_recording();
        assert_eq!((r.rc.kbps, r.rc.max_kbps, r.bitrate_mbps), (20_000, 30_000, 30));

    }

    #[test]
    fn record_buffer_takes_no_more_space_than_the_clip_one() {
        let mut s = Settings::default();
        s.hotkeys.truncate(1);
        s.hotkeys[0].seconds = 300;
        s.bitrate_mbps = 20;
        assert_eq!(s.rec_buffer_seconds(), 300, "same bitrate: the whole buffer");
        s.rec_kbps = 200_000;
        assert_eq!(s.rec_buffer_seconds(), 30, "ten times the bitrate: a tenth, at least 30 s");
        s.rec_kbps = 40_000;
        assert_eq!(s.rec_buffer_seconds(), 150);
        s.hotkeys[0].seconds = 20;
        assert_eq!(s.rec_buffer_seconds(), 20, "never longer than the clip buffer");
    }

    #[test]
    fn saving_keeps_the_windows_own_keys() {
        let mut v = serde_json::json!({"language": "de", "setup_done": true});
        keep_other_keys(&mut v, r#"{"language": "", "lang_asked": true, "theme_rgb": ["accent"]}"#);
        assert_eq!(v, serde_json::json!({"language": "de", "setup_done": true, "lang_asked": true, "theme_rgb": ["accent"]}));
        keep_other_keys(&mut v, "not json");
        assert_eq!(v["language"], "de");
    }
}
