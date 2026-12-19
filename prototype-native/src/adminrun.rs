//! Settings > App > "Run as administrator" (Windows). Windows hides the keys pressed in a game that runs as administrator
//! from a program that doesn't, so Echo's save keys did nothing there (a user's mail, Dec 2026). Turned on, Echo starts
//! itself again with admin rights (Windows asks once) and the old copy quits; the new one waits for it (--wait-pid).
//! "Start with Windows" then uses a scheduled task with the highest rights instead of the Run entry, because Windows
//! skips Run entries that need admin rights without asking. Turned off, the task goes and the Run entry is back.

/// the scheduled task's name
#[cfg_attr(not(windows), allow(dead_code))]
const TASK: &str = "Echo (administrator)";

#[cfg_attr(not(windows), allow(dead_code))]
/// `--wait-pid <pid>` from the command line
pub fn wait_pid(args: &[String]) -> Option<u32> {
    args.iter().position(|a| a == "--wait-pid").and_then(|i| args.get(i + 1)?.parse().ok())
}

/// 16 Dec 2026: the command line of the Echo a restart or update starts: this one's (without an old --wait-pid) +
/// --wait-pid <this pid>, so the new Echo waits for this one instead of finding it still closing, handing over to it
/// and quitting (then neither was left). Linux only: on Windows --wait-pid also marks the copy started for admin rights
/// (apply below), so a Windows restart passes none.
#[cfg_attr(windows, allow(dead_code))]
pub fn restart_args(old: &[String], pid: u32) -> Vec<String> {
    let mut out = Vec::new();
    let mut skip = false;
    for a in old {
        if skip {
            skip = false;
            continue;
        }
        if a == "--wait-pid" {
            skip = true;
            continue;
        }
        out.push(a.clone());
    }
    out.push("--wait-pid".into());
    out.push(pid.to_string());
    out
}

#[cfg_attr(not(windows), allow(dead_code))]
/// schtasks' arguments: make the task (at sign-in, highest rights, replaces an old one) or remove it
pub fn task_args(exe: &str, on: bool) -> Vec<String> {
    if on {
        ["/Create", "/TN", TASK, "/TR", &format!("\"{exe}\" --autostart"), "/SC", "ONLOGON", "/RL", "HIGHEST", "/F"].map(String::from).to_vec()
    } else {
        ["/Delete", "/TN", TASK, "/F"].map(String::from).to_vec()
    }
}

#[cfg_attr(not(windows), allow(dead_code))]
/// may Echo start itself again with admin rights? Only for an administrator UAC holds back (`held_back`): a standard
/// user would get another account's Echo (16 Dec 2026, bug hunt A8). Already elevated = nothing to do.
pub fn may_elevate(elevated: bool, held_back: bool) -> bool {
    !elevated && held_back
}

/// 18 Dec 2026: what `auto_elevate` did when a game that runs as administrator was seen in front.
#[cfg_attr(not(windows), allow(dead_code))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Auto {
    /// a new Echo with admin rights was started; this copy is quitting
    Started,
    /// Windows asked and the user said no (or it failed) - not asked again for that game process
    Declined,
    /// a standard Windows account: UAC would start another account's Echo, so nothing was tried
    NotAdmin,
    /// nothing to do (already elevated, already leaving, or already declined for this game)
    Idle,
}

/// 18 Dec 2026: the command line of the Echo an automatic restart starts: in the tray (so the game stays in front)
/// and waiting for this copy to quit.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn lift_args(pid: u32) -> String {
    format!("--to-tray --wait-pid {pid}")
}

/// 18 Dec 2026: should a game that runs as administrator make Echo restart itself with admin rights?
/// Only when Echo isn't elevated yet, this Windows account is an administrator UAC holds back, we aren't already
/// leaving, and the user hasn't declined that same game process.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn auto_allowed(elevated: bool, held_back: bool, leaving: bool, declined_pid: Option<u32>, pid: u32) -> bool {
    !elevated && held_back && !leaving && declined_pid != Some(pid)
}

/// 18 Dec 2026: a game that runs as administrator hides its keys from Echo. Restart Echo with admin rights (Windows
/// asks once); the new copy starts in the tray and waits for this one (--to-tray --wait-pid). This copy then quits.
/// Nothing is saved to settings: the next normal launch runs as usual. A declined prompt is remembered for that game
/// process until Echo restarts, so the watch loop doesn't ask every few seconds.
#[cfg(windows)]
pub fn auto_elevate(game: &str, pid: u32) -> Auto {
    use std::sync::atomic::{AtomicBool, Ordering};
    use echo_core::recorder::log_line;
    use echo_core::winutil::{admin_held_back, echo_elevated, run_elevated_shown};
    static LEAVING: AtomicBool = AtomicBool::new(false);
    static DECLINED: std::sync::Mutex<Option<u32>> = std::sync::Mutex::new(None);
    let elevated = echo_elevated();
    let leaving = LEAVING.load(Ordering::Relaxed);
    let declined = *DECLINED.lock().unwrap_or_else(|e| e.into_inner());
    if elevated || leaving || declined == Some(pid) {
        return Auto::Idle;
    }
    if !auto_allowed(elevated, admin_held_back(), leaving, declined, pid) {
        return Auto::NotAdmin;
    }
    let exe = std::env::current_exe().unwrap_or_default().to_string_lossy().to_string();
    if run_elevated_shown(&exe, &lift_args(std::process::id())).is_some() {
        LEAVING.store(true, Ordering::Relaxed);
        log_line(&format!("admin: {game} runs as administrator - started Echo again as administrator, this copy quits"));
        let _ = slint::invoke_from_event_loop(crate::rec_core::quit);
        Auto::Started
    } else {
        *DECLINED.lock().unwrap_or_else(|e| e.into_inner()) = Some(pid);
        log_line(&format!("admin: {game} runs as administrator - Windows didn't allow the restart (prompt declined?)"));
        Auto::Declined
    }
}

/// At start: a copy started by "Run as administrator" waits until the old one has quit (15 s at most), so it gets the
/// single-instance lock instead of showing the old window and quitting.
#[cfg(windows)]
pub fn wait_for_old() {
    let args: Vec<String> = std::env::args().collect();
    let Some(pid) = wait_pid(&args) else { return };
    let t = std::time::Instant::now();
    while echo_core::winutil::pid_alive(pid) && t.elapsed().as_secs() < 15 {
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
}

/// `schtasks` in a command that never opens a console window: it is a console program, and called from this GUI app
/// (every start and after the automatic restart) Windows showed a cmd window for a moment (19 Dec 2026).
#[cfg(windows)]
fn schtasks(args: &[&str]) -> std::process::Command {
    use std::os::windows::process::CommandExt;
    let mut c = std::process::Command::new("schtasks");
    c.args(args).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null());
    c.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    c
}

/// After the settings changed: start again with admin rights when asked and not there yet, and keep the task in step
/// with the two switches. Returns true when the Run entry should be off (the task starts Echo).
#[cfg(windows)]
pub fn apply(on: bool, with_windows: bool) -> bool {
    use std::sync::atomic::{AtomicBool, Ordering};
    use echo_core::recorder::log_line;
    use echo_core::winutil::{admin_held_back, echo_elevated, run_elevated, run_elevated_shown};
    static ASKED: AtomicBool = AtomicBool::new(false);
    let exe = std::env::current_exe().unwrap_or_default().to_string_lossy().to_string();
    let admin = echo_elevated();
    if on && !admin {
        // this copy was started for it and still has no admin rights (a standard account): no second try, or it loops
        let again = wait_pid(&std::env::args().collect::<Vec<_>>()).is_some();
        if !ASKED.swap(true, Ordering::Relaxed) {
            let pid = std::process::id();
            if !may_elevate(admin, admin_held_back()) {
                log_line("admin: this Windows account isn't an administrator - Echo stays as it is, the switch goes back off");
                let mut s = echo_core::settings::Settings::load();
                s.run_as_admin = false;
                let _ = s.save();
                ASKED.store(false, Ordering::Relaxed);
                crate::rec_core::toast("Echo still runs normally", "Run as administrator needs a Windows account that is an administrator.", false);
            } else if !again && run_elevated_shown(&exe, &format!("--wait-pid {pid}")).is_some() {
                log_line("admin: started again as administrator - this copy quits");
                let _ = slint::invoke_from_event_loop(crate::rec_core::quit);
            } else {
                log_line("admin: Windows didn't allow it - the switch goes back off");
                let mut s = echo_core::settings::Settings::load();
                s.run_as_admin = false;
                let _ = s.save();
                ASKED.store(false, Ordering::Relaxed);
                crate::rec_core::toast("Echo still runs normally", "Windows didn't give it administrator rights.", false);
            }
        }
        return false;
    }
    let want = on && with_windows;
    static DONE: std::sync::Mutex<Option<bool>> = std::sync::Mutex::new(None);
    let mut done = DONE.lock().unwrap_or_else(|e| e.into_inner());
    if *done != Some(want) {
        let args = task_args(&exe, want);
        // removing an admin task needs admin rights too: then Windows asks
        let ok = if admin || want {
            let a: Vec<&str> = args.iter().map(String::as_str).collect();
            schtasks(&a).status().is_ok_and(|s| s.success())
        } else {
            task_exists() && run_elevated("schtasks", &format!("/Delete /TN \"{TASK}\" /F"), true) == Some(0)
        };
        if want || ok {
            log_line(&format!("admin: start-with-Windows task {}", if want { if ok { "made" } else { "couldn't be made" } } else { "removed" }));
        }
        *done = Some(want);
    }
    want
}

#[cfg(windows)]
fn task_exists() -> bool {
    schtasks(&["/Query", "/TN", TASK]).status().is_ok_and(|s| s.success())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn run_as_admin_is_off_for_a_standard_user() {
        assert!(!may_elevate(false, false), "a standard user: another account's Echo");
        assert!(may_elevate(false, true), "an administrator UAC holds back");
        assert!(!may_elevate(true, false), "already elevated");
    }

    #[test]
    fn auto_elevate_only_restarts_when_needed_and_not_declined() {
        assert!(auto_allowed(false, true, false, None, 100), "normal case: admin held back, first time");
        assert!(!auto_allowed(true, true, false, None, 100), "already elevated");
        assert!(!auto_allowed(false, false, false, None, 100), "standard user: another account's Echo");
        assert!(!auto_allowed(false, true, true, None, 100), "already leaving");
        assert!(!auto_allowed(false, true, false, Some(100), 100), "the user declined this game");
        assert!(auto_allowed(false, true, false, Some(100), 200), "another game asks on its own");
        assert_eq!(lift_args(4242), "--to-tray --wait-pid 4242");
    }

    #[test]
    fn reads_the_old_copy_to_wait_for() {
        let a = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(wait_pid(&a(&["echo.exe", "--wait-pid", "4242"])), Some(4242));
        assert_eq!(wait_pid(&a(&["echo.exe", "--autostart"])), None);
        assert_eq!(restart_args(&[], 42), a(&["--wait-pid", "42"]));
        assert_eq!(restart_args(&a(&["--autostart"]), 42), a(&["--autostart", "--wait-pid", "42"]));
        assert_eq!(restart_args(&a(&["--wait-pid", "7", "--autostart"]), 42), a(&["--autostart", "--wait-pid", "42"]), "an old one isn't passed on");
        assert_eq!(wait_pid(&a(&["echo.exe", "--wait-pid"])), None);
    }

    #[test]
    fn the_task_starts_echo_at_sign_in_with_the_highest_rights() {
        let on = task_args(r"C:\Echo\EchoClip.exe", true).join(" ");
        assert!(on.contains(r#""C:\Echo\EchoClip.exe" --autostart"#) && on.contains("ONLOGON") && on.contains("HIGHEST"), "{on}");
        assert_eq!(task_args("x", false), ["/Delete", "/TN", "Echo (administrator)", "/F"]);
    }
}
