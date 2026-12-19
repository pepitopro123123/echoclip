//! Settings > Capture Hotkeys: keys shared between a clip key and Screenshot / Record (keyshare.rs), 11 Dec 2026.
use super::*;

fn store(name: &str) -> Store {
    let file = std::env::temp_dir().join(format!("echo-sharekey-test-{}-{name}.json", std::process::id()));
    let _ = std::fs::remove_file(&file);
    let Value::Object(v) = defaults() else { panic!() };
    Store { file, v, found: false, listening: String::new(), sec: "hotkeys".into(), query: String::new(), games: vec![], usage: vec![], total: 0, monitors: vec![], mics: vec![], mic_test: String::new(), voice_test: String::new(), mic_default: String::new(), outs: Default::default() }
}

/// 11 Dec 2026: a clip key and the Screenshot / Record key share a key (keyshare.rs); two clip keys still swap
#[test]
fn clip_and_screenshot_share_a_key() {
    let mut s = store("share");
    s.listening = "shot".into();
    let msg = s.key("Alt+F10").unwrap_or_default();
    assert_eq!(msg, "Alt + F10 now saves a clip and takes a screenshot");
    assert_eq!(s.s("screenshot_key"), "Alt+F10");
    assert_eq!(s.hotkeys()[0]["keys"], json!("Alt+F10"));
    s.listening = "long".into();
    assert!(s.key("Alt+F10").unwrap_or_default().contains("starts or stops recording"));
    assert_eq!(s.s("session_key"), "Alt+F10");
    if s.hotkeys().len() > 1 {
        s.listening = "hk:1".into();
        assert!(s.key("Alt+F10").unwrap_or_default().contains("swapped"));
    }
    let _ = std::fs::remove_file(&s.file);
}

/// 16 Dec 2026: a clip key never lands on the Privacy key (one press saved and wiped the buffer): they swap
#[test]
fn privacy_key_never_shares() {
    let mut s = store("privacy");
    // a key no default uses (Alt+F12 is Screenshot's: Privacy swaps with that too)
    s.listening = "privacy".into();
    assert_eq!(s.key("Ctrl+Alt+K"), None);
    s.listening = "hk:0".into();
    let msg = s.key("Ctrl+Alt+K").unwrap_or_default();
    assert!(msg.contains("Privacy") && msg.contains("swapped"), "{msg}");
    assert_eq!(s.hotkeys()[0]["keys"], json!("Ctrl+Alt+K"));
    assert_ne!(s.s("privacy_key"), "Ctrl+Alt+K");
    let _ = std::fs::remove_file(&s.file);
}

/// 16 Dec 2026: with push-to-talk on, a clip key and a talk key swap (a clip at every talk press); the talk keys may
/// be the same key; with push-to-talk off a leftover talk key doesn't matter
#[test]
fn ptt_key_never_shares_with_a_clip_key() {
    let mut s = store("ptt");
    s.listening = "ptt".into();
    assert_eq!(s.key("Mouse5"), None);
    assert_eq!(s.s("ptt_key"), "Mouse5");
    s.listening = "ptt2".into();
    assert_eq!(s.key("Mouse5"), None, "two talk keys may be the same");
    let _ = s.write(&[("push_to_talk", json!(false))]);
    s.listening = "hk:0".into();
    assert_eq!(s.key("Mouse5"), None, "push-to-talk off: no clash");
    let _ = s.write(&[("push_to_talk", json!(true)), ("hotkeys", json!([{"keys": "Alt+F10", "seconds": 30}]))]);
    s.listening = "hk:0".into();
    let msg = s.key("Mouse5").unwrap_or_default();
    assert!(msg.contains("Push-to-talk"), "{msg}");
    assert_eq!(s.hotkeys()[0]["keys"], json!("Mouse5"));
    assert!(s.s("ptt_key") == "Alt+F10" && s.s("ptt_key2") == "Alt+F10", "both talk keys left Mouse5");
    s.listening = "ptt".into();
    let msg = s.key("Mouse5").unwrap_or_default();
    assert!(msg.contains("another save key") || msg.contains("swapped"), "{msg}");
    let _ = std::fs::remove_file(&s.file);
}
