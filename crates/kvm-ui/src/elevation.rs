//! "Run as administrator": Windows keeps a normal program from reading or sending input to
//! admin windows such as Task Manager (UIPI). When the option is on, Yest KVM restarts itself
//! elevated through the standard administrator prompt.

use std::path::PathBuf;
use std::time::Duration;

/// Added to the arguments of the elevated copy, so it never asks again in a loop.
pub const ELEVATED_ARG: &str = "--elevated";
/// `--after-pid=<pid>`: wait for that process to quit before starting, used when switching to
/// administrator while running.
pub const AFTER_PID_PREFIX: &str = "--after-pid=";

fn app_prefs_path() -> Option<PathBuf> {
    std::env::var_os("LOCALAPPDATA")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(|dir| PathBuf::from(dir).join("yestkvm").join("app.json"))
}

/// Whether the user turned on "Run as administrator".
pub fn run_as_admin_wanted() -> bool {
    app_prefs_path()
        .and_then(|path| std::fs::read_to_string(path).ok())
        .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok())
        .and_then(|v| v.get("run_as_admin").and_then(serde_json::Value::as_bool))
        .unwrap_or(false)
}

pub fn set_run_as_admin_wanted(wanted: bool) -> Result<(), String> {
    let path = app_prefs_path().ok_or("no folder for settings")?;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("create {}: {e}", dir.display()))?;
    }
    let mut prefs = std::fs::read_to_string(&path)
        .ok()
        .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok())
        .filter(serde_json::Value::is_object)
        .unwrap_or_else(|| serde_json::json!({}));
    prefs["run_as_admin"] = serde_json::Value::Bool(wanted);
    let text = serde_json::to_string_pretty(&prefs).map_err(|e| e.to_string())?;
    std::fs::write(&path, text).map_err(|e| format!("write {}: {e}", path.display()))
}

/// Splits off `--elevated` and `--after-pid=` from the launch arguments.
pub fn take_launch_flags(args: &mut Vec<String>) -> (bool, Option<u32>) {
    let elevated = args.iter().any(|a| a == ELEVATED_ARG);
    let after_pid = args
        .iter()
        .find_map(|a| a.strip_prefix(AFTER_PID_PREFIX))
        .and_then(|pid| pid.parse().ok());
    args.retain(|a| a != ELEVATED_ARG && !a.starts_with(AFTER_PID_PREFIX));
    (elevated, after_pid)
}

/// How asking Windows for administrator rights went.
#[derive(Debug, PartialEq, Eq)]
pub enum Relaunch {
    Started,
    Declined,
    Failed(String),
}

#[cfg(target_os = "windows")]
mod imp {
    use super::Relaunch;
    use std::time::Duration;
    use windows::Win32::Foundation::{CloseHandle, ERROR_CANCELLED, HANDLE};
    use windows::Win32::Security::{
        GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation,
    };
    use windows::Win32::System::Threading::{
        GetCurrentProcess, OpenProcess, OpenProcessToken, PROCESS_SYNCHRONIZE, WaitForSingleObject,
    };
    use windows::Win32::UI::Shell::{SHELLEXECUTEINFOW, ShellExecuteExW};
    use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
    use windows::core::{PCWSTR, w};

    pub fn is_elevated() -> bool {
        let mut token = HANDLE::default();
        // SAFETY: Queries this process's own token and closes it.
        unsafe {
            if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &raw mut token).is_err() {
                return false;
            }
            let mut elevation = TOKEN_ELEVATION::default();
            let mut len = 0u32;
            let ok = GetTokenInformation(
                token,
                TokenElevation,
                Some((&raw mut elevation).cast()),
                std::mem::size_of::<TOKEN_ELEVATION>() as u32,
                &raw mut len,
            )
            .is_ok();
            let _ = CloseHandle(token);
            ok && elevation.TokenIsElevated != 0
        }
    }

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    /// Quotes one argument the way `CommandLineToArgvW` reads it back.
    fn quote(arg: &str) -> String {
        if !arg.is_empty() && !arg.contains([' ', '\t', '"']) {
            return arg.to_string();
        }
        let mut out = String::from('"');
        let mut slashes = 0;
        for c in arg.chars() {
            match c {
                '\\' => slashes += 1,
                '"' => {
                    out.push_str(&"\\".repeat(slashes * 2 + 1));
                    out.push('"');
                    slashes = 0;
                }
                _ => {
                    out.push_str(&"\\".repeat(slashes));
                    out.push(c);
                    slashes = 0;
                }
            }
        }
        out.push_str(&"\\".repeat(slashes * 2));
        out.push('"');
        out
    }

    pub fn relaunch_elevated(args: &[String]) -> Relaunch {
        let exe = match std::env::current_exe() {
            Ok(exe) => exe,
            Err(e) => return Relaunch::Failed(format!("cannot find own executable: {e}")),
        };
        let exe_w = wide(&exe.to_string_lossy());
        let params: Vec<String> = args.iter().map(|a| quote(a)).collect();
        let params_w = wide(&params.join(" "));
        let mut info = SHELLEXECUTEINFOW {
            cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
            lpVerb: w!("runas"),
            lpFile: PCWSTR(exe_w.as_ptr()),
            lpParameters: PCWSTR(params_w.as_ptr()),
            nShow: SW_SHOWNORMAL.0,
            ..Default::default()
        };
        // SAFETY: All strings outlive the call; no process handle is requested.
        match unsafe { ShellExecuteExW(&raw mut info) } {
            Ok(()) => Relaunch::Started,
            Err(e) if e.code() == ERROR_CANCELLED.to_hresult() => Relaunch::Declined,
            Err(e) => Relaunch::Failed(e.to_string()),
        }
    }

    pub fn wait_for_exit(pid: u32, timeout: Duration) {
        // SAFETY: Waits on a handle that is closed right after.
        unsafe {
            let Ok(process) = OpenProcess(PROCESS_SYNCHRONIZE, false, pid) else {
                return;
            };
            let _ = WaitForSingleObject(process, timeout.as_millis() as u32);
            let _ = CloseHandle(process);
        }
    }

    #[cfg(test)]
    mod tests {
        use super::quote;

        #[test]
        fn arguments_survive_the_command_line() {
            assert_eq!(quote("--tray"), "--tray");
            assert_eq!(quote("a b"), "\"a b\"");
            assert_eq!(quote(""), "\"\"");
            assert_eq!(quote(r#"say "hi""#), r#""say \"hi\"""#);
            assert_eq!(quote(r"C:\dir with space\"), r#""C:\dir with space\\""#);
        }
    }
}

#[cfg(not(target_os = "windows"))]
mod imp {
    use super::Relaunch;
    use std::time::Duration;

    pub fn is_elevated() -> bool {
        false
    }

    pub fn relaunch_elevated(_args: &[String]) -> Relaunch {
        Relaunch::Failed("only on Windows".into())
    }

    pub fn wait_for_exit(_pid: u32, _timeout: Duration) {}
}

/// Whether this process runs with administrator rights.
pub fn is_elevated() -> bool {
    imp::is_elevated()
}

/// Starts this program again with administrator rights and `args`, after Windows asks.
pub fn relaunch_elevated(args: &[String]) -> Relaunch {
    let mut args = args.to_vec();
    args.push(ELEVATED_ARG.into());
    imp::relaunch_elevated(&args)
}

/// Waits up to `timeout` for process `pid` to quit.
pub fn wait_for_exit(pid: u32, timeout: Duration) {
    imp::wait_for_exit(pid, timeout);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn launch_flags_are_taken_out_of_the_arguments() {
        let mut args: Vec<String> = ["--tray", "--elevated", "--after-pid=42"]
            .map(String::from)
            .into();
        assert_eq!(take_launch_flags(&mut args), (true, Some(42)));
        assert_eq!(args, vec!["--tray".to_string()]);

        let mut plain = vec!["--settings".to_string()];
        assert_eq!(take_launch_flags(&mut plain), (false, None));
        assert_eq!(plain, vec!["--settings".to_string()]);
    }
}
