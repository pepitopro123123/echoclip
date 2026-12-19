//! Settings > Auto-clips: the switches of each game and its events are saved (they aren't in defaults()).
use super::*;

fn store() -> Store {
    let file = std::env::temp_dir().join(format!("echo-auto-test-{}.json", std::process::id()));
    let _ = std::fs::remove_file(&file);
    let Value::Object(v) = defaults() else { panic!() };
    Store { file, v, found: false, listening: String::new(), sec: "hotkeys".into(), query: String::new(), games: vec![], usage: vec![], total: 0, monitors: vec![], mics: vec![], mic_test: String::new(), voice_test: String::new(), mic_default: String::new(), outs: Default::default() }
}

#[test]
fn auto_clip_switches_save() {
    // load() adds the games and their events; set() has to take them
    let mut s = store();
    for src in &crate::autoclip::SOURCES {
        s.v.insert(src.key.into(), json!(false));
        s.v.insert(format!("{}_do", src.key), json!(""));
        for e in src.events { s.v.insert(e.0.into(), json!(e.2)); }
    }
    for src in &crate::autoclip::SOURCES {
        assert_eq!(s.set(src.key, "true"), None, "{}", src.key);
        assert!(s.b(src.key));
        assert_eq!(s.set(&format!("{}_do", src.key), "mark"), None);
        for e in src.events { assert_eq!(s.set(e.0, "false"), None, "{}", e.0); }
    }
    assert!(s.set("no_such_key", "true").is_some());
    let _ = std::fs::remove_file(&s.file);
}

