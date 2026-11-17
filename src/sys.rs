//! Small platform-specific helpers.

use std::path::Path;
use std::process::{Command, Stdio};

/// `Command` for a helper tool (ffmpeg, ffprobe, ...). On Windows this stops every call from
/// flashing a console window.
pub fn command(program: &str) -> Command {
    #[allow(unused_mut)]
    let mut cmd = Command::new(program);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

/// Apps started from Finder/Dock get a minimal PATH without Homebrew/MacPorts, so ffmpeg and
/// ffprobe wouldn't be found. Append the usual locations. Call once at startup, before any
/// threads are spawned.
pub fn fix_path_env() {
    #[cfg(target_os = "macos")]
    {
        let mut path = std::env::var("PATH").unwrap_or_default();
        for dir in ["/opt/homebrew/bin", "/usr/local/bin", "/opt/local/bin"] {
            if !path.split(':').any(|p| p == dir) && Path::new(dir).is_dir() {
                if !path.is_empty() {
                    path.push(':');
                }
                path.push_str(dir);
            }
        }
        // SAFETY: called at the very start of main, before any other thread exists.
        unsafe { std::env::set_var("PATH", path) };
    }
}

/// On Windows a GUI-subsystem exe has no console; reattach to the parent's so `--export`
/// and `--help` output shows up when run from a terminal.
pub fn attach_parent_console() {
    #[cfg(windows)]
    {
        unsafe extern "system" {
            fn AttachConsole(process_id: u32) -> i32;
        }
        const ATTACH_PARENT_PROCESS: u32 = u32::MAX;
        // SAFETY: plain Win32 call with a constant argument.
        unsafe {
            AttachConsole(ATTACH_PARENT_PROCESS);
        }
    }
}

/// Put the file itself on the clipboard so it can be pasted into chat apps / file managers.
pub fn copy_file_to_clipboard(path: &Path) -> Result<(), String> {
    let abs = std::fs::canonicalize(path).map_err(|e| e.to_string())?;

    #[cfg(target_os = "windows")]
    {
        // \\?\ prefix from canonicalize confuses PowerShell
        let p = abs.to_string_lossy().trim_start_matches(r"\\?\").replace('\'', "''");
        let status = command("powershell")
            .args(["-NoProfile", "-NonInteractive", "-Command", &format!("Set-Clipboard -LiteralPath '{p}'")])
            .status()
            .map_err(|e| format!("powershell: {e}"))?;
        return if status.success() { Ok(()) } else { Err("Set-Clipboard failed".into()) };
    }

    #[cfg(target_os = "macos")]
    {
        let p = abs.to_string_lossy().replace('\\', "\\\\").replace('"', "\\\"");
        let status = command("osascript")
            .args(["-e", &format!("set the clipboard to (POSIX file \"{p}\")")])
            .status()
            .map_err(|e| format!("osascript: {e}"))?;
        return if status.success() { Ok(()) } else { Err("osascript failed".into()) };
    }

    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        let mut uri = String::from("file://");
        for b in abs.to_string_lossy().bytes() {
            if b.is_ascii_alphanumeric() || b"/-_.~".contains(&b) {
                uri.push(b as char);
            } else {
                uri.push_str(&format!("%{b:02X}"));
            }
        }
        let data = format!("{uri}\r\n");
        // Wayland first, then X11
        let attempts: [(&str, &[&str]); 2] = [
            ("wl-copy", &["--type", "text/uri-list"]),
            ("xclip", &["-selection", "clipboard", "-t", "text/uri-list"]),
        ];
        let mut last_err = String::from("no clipboard tool found (install wl-clipboard or xclip)");
        for (tool, args) in attempts {
            if tool == "wl-copy" && std::env::var_os("WAYLAND_DISPLAY").is_none() {
                continue;
            }
            match command(tool).args(args).stdin(Stdio::piped()).spawn() {
                Ok(mut child) => {
                    use std::io::Write;
                    child
                        .stdin
                        .take()
                        .unwrap()
                        .write_all(data.as_bytes())
                        .map_err(|e| e.to_string())?;
                    // these fork into the background to serve the clipboard; reap the parent
                    std::thread::spawn(move || {
                        let _ = child.wait();
                    });
                    return Ok(());
                }
                Err(e) => last_err = format!("{tool}: {e}"),
            }
        }
        Err(last_err)
    }
}
