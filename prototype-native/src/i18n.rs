//! App languages (29 Nov 2026). Every visible text is written in English in the code and looked up here at the
//! moment it is shown: `tr("Save clip")`. The table is {English: translation} for the picked language.
//!
//! Texts built with format!() don't need their own call: a pack entry with `{}` in it ("Paused - {}") is a TEMPLATE,
//! and a shown text that doesn't match exactly is matched against the templates; the filled-in parts are looked up
//! again ("you were away" -> its own entry) or kept (numbers, names). So the few places where texts reach the
//! window (settings rows, messages, dialogs, Tr.t() in the .slint files) translate everything that passes them.
//!
//! Packs: `i18n/<code>.json` in this folder, built into the app (build.rs), as {"version": n, "texts": {...}}.
//! A newer pack with the same name in `<data dir>/lang/` wins - downloaded by the update check (live packs, no app
//! update needed). English = no pack. Made by `i18n/extract.py` + translated; see i18n/README.md.
use slint::ComponentHandle;
use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};

include!(concat!(env!("OUT_DIR"), "/packs.rs")); // static PACKS: &[(code, json)]

/// (code, name shown in the menu) - English first; the rest when their pack exists
pub const LANGS: &[(&str, &str)] = &[
    ("en", "English"),
    ("pt", "Português (Brasil)"),
    ("de", "Deutsch"),
    ("es", "Español"),
    ("fr", "Français"),
    ("tr", "Türkçe"),
    ("ja", "日本語"),
    ("da", "Dansk"),
    ("fo", "Føroyskt"),
    ("pl", "Polski"),
    ("it", "Italiano"),
    ("nl", "Nederlands"),
    ("sv", "Svenska"),
    ("no", "Norsk"),
    ("ru", "Русский"),
    ("uk", "Українська"),
    ("lt", "Lietuvių"),
    ("lv", "Latviešu"),
    ("vi", "Tiếng Việt"),
    ("hu", "Magyar"),
    ("cs", "Čeština"),
];

#[derive(Default)]
struct Table {
    code: String,
    exact: HashMap<String, String>,
    /// (English pieces between the {}, translated template)
    templates: Vec<(Vec<String>, String)>,
    memo: HashMap<String, String>,
}

// one table for every thread (recorder messages are made off the window's thread too)
static TABLE: LazyLock<Mutex<Table>> = LazyLock::new(|| Mutex::new(Table::default()));

fn table() -> std::sync::MutexGuard<'static, Table> {
    TABLE.lock().unwrap_or_else(|e| e.into_inner())
}

/// the languages that can be picked: English + every built-in or downloaded pack
pub fn available() -> Vec<(&'static str, &'static str)> {
    // only "is there a pack" - parsing all 18 packs (~150 KB each) on every Settings build and search key was slow
    LANGS
        .iter()
        .copied()
        .filter(|(c, _)| *c == "en" || PACKS.iter().any(|(p, _)| p == c) || pack_dir().join(format!("{c}.json")).is_file())
        .collect()
}

fn pack_dir() -> std::path::PathBuf {
    echo_core::settings::data_dir().join("lang")
}

fn version_of(json: &serde_json::Value) -> u64 {
    json.get("version").and_then(|v| v.as_u64()).unwrap_or(0)
}

/// the newest pack for `code`: built-in, or a downloaded one with a higher version
fn pack_text(code: &str) -> Option<serde_json::Value> {
    let built = PACKS.iter().find(|(c, _)| *c == code).and_then(|(_, j)| serde_json::from_str::<serde_json::Value>(j).ok());
    let down = std::fs::read_to_string(pack_dir().join(format!("{code}.json"))).ok().and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok());
    match (built, down) {
        (Some(b), Some(d)) => Some(if version_of(&d) > version_of(&b) { d } else { b }),
        (b, d) => b.or(d),
    }
}

/// the version of the pack in use for `code` (0 = none) - the update check sends it, so it can offer a newer one
pub fn pack_version(code: &str) -> u64 {
    pack_text(code).map(|j| version_of(&j)).unwrap_or(0)
}

/// the language in use now ("en" = none)
pub fn current() -> String {
    let c = table().code.clone();
    if c.is_empty() { "en".into() } else { c }
}

/// a pack the update check downloaded (29 Nov 2026, live packs): kept only when it's a real pack for `code` with the
/// offered version - the next set_lang() picks it over the built-in one when it's newer
pub fn save_download(code: &str, version: u64, body: &str) -> Result<(), String> {
    if !LANGS.iter().any(|(c, _)| *c == code && *c != "en") {
        return Err(format!("unknown language {code}"));
    }
    let j: serde_json::Value = serde_json::from_str(body).map_err(|e| e.to_string())?;
    let n = j.get("texts").and_then(|t| t.as_object()).map_or(0, |m| m.len());
    if version_of(&j) != version || n < 100 {
        return Err(format!("not the pack offered (version {}, {n} texts)", version_of(&j)));
    }
    let dir = pack_dir();
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let tmp = dir.join(format!("{code}.json.tmp"));
    std::fs::write(&tmp, body).map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, dir.join(format!("{code}.json"))).map_err(|e| e.to_string())
}

/// the system's language as one of LANGS ("en" when there's no pack for it)
pub fn system_lang() -> String {
    let raw = system_locale().to_lowercase();
    let code = raw.split(['-', '_', '.']).next().unwrap_or("").to_string();
    let code = if code == "nb" || code == "nn" { "no".to_string() } else { code };
    if LANGS.iter().any(|(c, _)| *c == code) { code } else { "en".into() }
}

#[cfg(windows)]
fn system_locale() -> String {
    // the Windows display language (not the date / number format)
    use windows_sys::Win32::Globalization::{GetUserPreferredUILanguages, MUI_LANGUAGE_NAME};
    let (mut n, mut len) = (0u32, 0u32);
    // SAFETY: the first call asks for the length, the second fills a buffer of that length.
    unsafe {
        if GetUserPreferredUILanguages(MUI_LANGUAGE_NAME, &mut n, std::ptr::null_mut(), &mut len) == 0 || len == 0 {
            return String::new();
        }
        let mut buf = vec![0u16; len as usize];
        if GetUserPreferredUILanguages(MUI_LANGUAGE_NAME, &mut n, buf.as_mut_ptr(), &mut len) == 0 {
            return String::new();
        }
        let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        String::from_utf16_lossy(&buf[..end])
    }
}

#[cfg(not(windows))]
fn system_locale() -> String {
    for k in ["LC_ALL", "LC_MESSAGES", "LANG", "LANGUAGE"] {
        if let Ok(v) = std::env::var(k) {
            let v = v.split(':').next().unwrap_or("").to_string();
            if !v.is_empty() && v != "C" && v != "POSIX" {
                return v;
            }
        }
    }
    String::new()
}

/// the language picked in Settings, read straight from settings.json at start (no keyring, no full load)
pub fn saved_lang() -> String {
    std::fs::read_to_string(echo_core::settings::Settings::path())
        .ok()
        .and_then(|t| serde_json::from_str::<serde_json::Value>(t.trim_start_matches('\u{feff}')).ok())
        .and_then(|j| j.get("language").and_then(|v| v.as_str()).map(String::from))
        .unwrap_or_default()
}

/// switch to a language ("" = the system's). Returns the code now in use.
pub fn set_lang(want: &str) -> String {
    let code = if want.is_empty() { system_lang() } else { want.to_string() };
    let mut t = Table { code: code.clone(), ..Default::default() };
    if code != "en" {
        if let Some(j) = pack_text(&code) {
            if let Some(m) = j.get("texts").and_then(|m| m.as_object()) {
                for (en, tr) in m {
                    let Some(tr) = tr.as_str().filter(|s| !s.trim().is_empty()) else { continue };
                    if en.contains("{}") {
                        t.templates.push((en.split("{}").map(String::from).collect(), tr.to_string()));
                    } else {
                        t.exact.insert(en.clone(), tr.to_string());
                    }
                }
                // the longest (most specific) templates first
                t.templates.sort_by_key(|(p, _)| std::cmp::Reverse(p.iter().map(|x| x.len()).sum::<usize>()));
            }
        }
    }
    let used = if t.exact.is_empty() && t.templates.is_empty() { "en".to_string() } else { code };
    t.code = used.clone();
    *table() = t;
    // Echo Clip It follows the UI language: its speech model (tiny.en-q8_0 for English, base-q8_0 for the other
    // 20) and its localized command phrase (voicecmd.rs)
    echo_core::voicecmd::set_lang(&used);
    used
}


/// hook a window's Tr global up to the table (every window has its own globals: AppWindow, PopupWin)
pub fn hook_app(a: &crate::AppWindow) {
    a.global::<crate::Tr>().on_raw(|s| tr(s.as_str()).into());
}
pub fn hook_popup(w: &crate::PopupWin) {
    w.global::<crate::Tr>().on_raw(|s| tr(s.as_str()).into());
}

/// a new language picked in Settings: switch the table and redraw every Tr.t() text
pub fn apply(a: &crate::AppWindow, want: &str) {
    set_lang(want);
    let g = a.global::<crate::Tr>();
    g.set_rev(g.get_rev() + 1);
}

/// the text in the picked language (the English text itself when there's no translation)
pub fn tr(s: &str) -> String {
    if s.is_empty() || s.chars().all(|c| !c.is_alphabetic()) {
        return s.to_string();
    }
    let mut t = table();
    if t.exact.is_empty() && t.templates.is_empty() {
        return s.to_string();
    }
    if let Some(x) = t.memo.get(s) {
        return x.clone();
    }
    let out = lookup(&t, s, 0);
    if t.memo.len() > 20_000 {
        t.memo.clear();
    }
    t.memo.insert(s.to_string(), out.clone());
    out
}

/// a settings search hit: q (lower case) in the English words or in the picked language's.
/// 6 Dec 2026: the search only looked at the English, so a Russian word found nothing.
pub fn finds(s: &str, q: &str) -> bool {
    s.to_lowercase().contains(q) || tr(s).to_lowercase().contains(q)
}

fn lookup(t: &Table, s: &str, depth: u8) -> String {
    if let Some(x) = t.exact.get(s) {
        return x.clone();
    }
    // the same text with its outer spaces / a trailing colon or full stop
    let core = s.trim();
    if core.len() != s.len() {
        if let Some(x) = t.exact.get(core) {
            return s.replace(core, x);
        }
    }
    if depth < 3 {
        for (parts, tr) in &t.templates {
            if let Some(caps) = fill(parts, s) {
                let caps: Vec<String> = caps.into_iter().map(|c| lookup(t, c, depth + 1)).collect();
                // a plural ending ("clip{}" = "clip" / "clips"): kept where the translation also puts it right after
                // a Latin letter ("Clip{}"), dropped where it doesn't (Japanese "クリップ{}") - Japanese showed a stray "s"
                let caps: Vec<String> = caps
                    .into_iter()
                    .enumerate()
                    .map(|(i, c)| if suffix_slot(parts, i) && matches!(c.as_str(), "" | "s" | "es") && !latin_before(tr, i) { String::new() } else { c })
                    .collect();
                // a translation may put the parts in another order: {1} {2} ... (1 = the first {} in English)
                if numbered(tr) {
                    let mut out = tr.clone();
                    for (i, c) in caps.iter().enumerate() {
                        out = out.replace(&format!("{{{}}}", i + 1), c);
                    }
                    return out;
                }
                let mut out = String::new();
                let mut rest = tr.as_str();
                for c in &caps {
                    let Some(i) = rest.find("{}") else { break };
                    out.push_str(&rest[..i]);
                    out.push_str(c);
                    rest = &rest[i + 2..];
                }
                out.push_str(rest);
                return out;
            }
        }
    }
    s.to_string()
}

/// the i-th {} sits right after a letter in English ("clip{}"): a word ending (plural "s"), may be empty
fn suffix_slot(parts: &[String], i: usize) -> bool {
    parts.get(i).and_then(|p| p.chars().last()).is_some_and(|c| c.is_ascii_alphabetic())
}

/// a translation with numbered parts ({1} {2} ...; a plural ending may be left out, so not always {1})
fn numbered(tr: &str) -> bool {
    tr.as_bytes().windows(3).any(|w| w[0] == b'{' && w[1].is_ascii_digit() && w[2] == b'}')
}

fn latin(c: char) -> bool {
    c.is_alphabetic() && (c as u32) < 0x250
}

/// does the translation put the i-th part right after a Latin letter? ({1}.. numbered or plain {} in order)
fn latin_before(tr: &str, i: usize) -> bool {
    let at = if numbered(tr) {
        tr.find(&format!("{{{}}}", i + 1))
    } else {
        tr.match_indices("{}").nth(i).map(|(p, _)| p)
    };
    at.and_then(|p| tr[..p].chars().last()).is_some_and(latin)
}

/// match `s` against a template's English pieces; the filled-in parts, in order
fn fill<'a>(parts: &[String], s: &'a str) -> Option<Vec<&'a str>> {
    let (first, last) = (parts.first()?, parts.last()?);
    if parts.len() < 2 || !s.starts_with(first.as_str()) || !s.ends_with(last.as_str()) || s.len() < first.len() + last.len() {
        return None;
    }
    let body = &s[first.len()..s.len() - last.len()];
    let mut caps = Vec::new();
    let mut pos = 0;
    for (n, mid) in parts[1..parts.len() - 1].iter().enumerate() {
        // two parts side by side ("clip{}{}"): the last one gets the text, a plural ending first takes its "s"
        let i = if mid.is_empty() {
            let rest = &body[pos..];
            let s = suffix_slot(parts, n) && rest.starts_with('s') && !rest[1..].starts_with(char::is_alphabetic);
            pos + s as usize
        } else {
            body[pos..].find(mid.as_str())? + pos
        };
        caps.push(&body[pos..i]);
        pos = i + mid.len();
    }
    caps.push(&body[pos..]);
    // an empty filled-in part means it didn't really match ("{} clips" against " clips") - except a word ending:
    // "Delete 1 clip?" is "Delete {} clip{}?" with an empty plural "s" - and parts side by side, some of them are often empty
    let beside = |i: usize| (i > 0 && parts[i].is_empty()) || (i + 2 < parts.len() && parts[i + 1].is_empty());
    if caps.iter().enumerate().any(|(i, c)| c.is_empty() && !suffix_slot(parts, i) && !beside(i)) {
        return None;
    }
    // a pattern with almost no words ("{} of {}", "{} MB") only takes numbers - else it would change any text with
    // " of " in it (29 Nov 2026)
    let letters = parts.iter().flat_map(|p| p.chars()).filter(|c| c.is_alphabetic()).count();
    if letters < 4 && caps.iter().enumerate().any(|(i, c)| !c.is_empty() && !suffix_slot(parts, i) && !c.starts_with(|ch: char| ch.is_ascii_digit())) {
        return None;
    }
    Some(caps)
}

#[cfg(test)]
mod tests {
    use super::*;

    // the tests below swap the one global table, so they take turns: run side by side, one test's table was
    // swapped in under the other's checks (7 Dec 2026)
    static TURN: Mutex<()> = Mutex::new(());
    fn turn() -> std::sync::MutexGuard<'static, ()> {
        TURN.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn load(pairs: &[(&str, &str)]) {
        let mut t = Table { code: "xx".into(), ..Default::default() };
        for (en, tr) in pairs {
            if en.contains("{}") {
                t.templates.push((en.split("{}").map(String::from).collect(), tr.to_string()));
            } else {
                t.exact.insert(en.to_string(), tr.to_string());
            }
        }
        t.templates.sort_by_key(|(p, _)| std::cmp::Reverse(p.iter().map(|x| x.len()).sum::<usize>()));
        *table() = t;
    }

    #[test]
    fn search_finds_english_and_translated_words() {
        let _turn = turn();
        load(&[("When you shout", "Когда вы кричите")]);
        assert!(finds("When you shout", "shout"));
        assert!(finds("When you shout", "кричите"));
        assert!(!finds("When you shout", "запись"));
    }

    #[test]
    fn exact_templates_and_nested() {
        let _turn = turn();
        load(&[("Save clip", "Clip speichern"), ("Paused - {}", "Pausiert - {}"), ("you were away", "du warst weg"),
                ("{} clips in {}", "{} Clips in {}"), ("{} clips", "{} Clips")]);
        assert_eq!(tr("Save clip"), "Clip speichern");
        assert_eq!(tr("Paused - you were away"), "Pausiert - du warst weg");
        assert_eq!(tr("Paused - something new"), "Pausiert - something new");
        assert_eq!(tr("12 clips in Valorant"), "12 Clips in Valorant");
        assert_eq!(tr("3 clips"), "3 Clips");
        assert_eq!(tr(" clips"), " clips");
        assert_eq!(tr("Not in the table"), "Not in the table");
        assert_eq!(tr("  Save clip "), "  Clip speichern ");
        assert_eq!(tr("12:30"), "12:30");
        load(&[("Delete {} clip{}?", "{}件のクリップ{}を削除しますか？"), ("Imported {} clip{}", "Se importaron {} clip{}"), ("Copied{} - paste it", "コピーしました{}。")]);
        assert_eq!(tr("Delete 3 clips?"), "3件のクリップを削除しますか？");
        assert_eq!(tr("Delete 1 clip?"), "1件のクリップを削除しますか？");
        assert_eq!(tr("Imported 2 clips"), "Se importaron 2 clips");
        assert_eq!(tr("Imported 1 clip"), "Se importaron 1 clip");
        assert_eq!(tr("Copied link - paste it"), "コピーしました link。");
        load(&[("Closed {} gap{}", "{1} Lücken geschlossen"), ("Key{}", "Tasten")]);
        assert_eq!(tr("Closed 3 gaps"), "3 Lücken geschlossen");
        assert_eq!(tr("Closed 1 gap"), "1 Lücken geschlossen");
        assert_eq!(tr("Keys"), "Tasten");
        load(&[("{} clips in {}", "{2}: {1} Clips")]);
        assert_eq!(tr("12 clips in Valorant"), "Valorant: 12 Clips");
        // live packs: only the offered version of a known language is kept (nothing is written for these)
        assert!(save_download("xx", 2, r#"{"version":2,"texts":{}}"#).is_err());
        assert!(save_download("de", 3, r#"{"version":2,"texts":{"a":"b"}}"#).is_err());
        assert!(save_download("de", 3, "not json").is_err());
        // texts that start with a number slot (29 Nov 2026: the Library's "0 clips · 0.0 MB")
        load(&[("{} clip{} · {}", "{1} Clips · {3}"), ("{} - a single key (e.g. V)", "{} - eine Taste (z. B. V)"), ("Hold it", "Halte sie")]);
        assert_eq!(tr("0 clips · 0.0 MB"), "0 Clips · 0.0 MB");
        assert_eq!(tr("1 clip · 2.1 GB"), "1 Clips · 2.1 GB");
        assert_eq!(tr("Hold it - a single key (e.g. V)"), "Halte sie - eine Taste (z. B. V)");
        load(&[("{} of {}", "{} von {}"), ("{} fps", "{} BpS")]);
        assert_eq!(tr("3 of 10"), "3 von 10");
        assert_eq!(tr("Best of Valorant"), "Best of Valorant");
        assert_eq!(tr("60 fps"), "60 BpS");
        // parts side by side (30 Nov 2026: none of these texts ever found its translation)
        load(&[("Added {} clip{}{}{}", "{} Clip{}{}{} hinzugefügt"), ("Moved {} clip{} to {}{}", "{} Clip{} nach {}{} verschoben"),
                ("{}{} used · {} file{}.", "{1}{2} belegt · {3} Datei(en)."), ("Uploading {}{}", "Lade {}{} hoch"),
                ("They will be moved to the {}.{}{}", "In den {} verschoben.{}{}"), ("Importing {} file{}{}…", "Importiere {1}{3}…")]);
        assert_eq!(tr("Added 1 clip"), "1 Clip hinzugefügt");
        assert_eq!(tr("Added 3 clips to Valorant"), "3 Clips to Valorant hinzugefügt");
        assert_eq!(tr("Moved 3 clips to Valorant"), "3 Clips nach Valorant verschoben");
        assert_eq!(tr("1.2 GB used · 4 files."), "1.2 GB belegt · 4 Datei(en).");
        assert_eq!(tr("Uploading 40%"), "Lade 40% hoch");
        assert_eq!(tr("They will be moved to the Trash."), "In den Trash verschoben.");
        assert_eq!(tr("Importing 2 files…"), "Importiere 2…");
        assert_eq!(tr("Importing 1 file - 5 s left…"), "Importiere 1 - 5 s left…");
    }
}
