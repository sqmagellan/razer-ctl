//! Guard list for the dGPU-terminate ("Close GPU apps" / CLI `taskkill`) feature.
//!
//! `nvidia-smi --query-compute-apps` lists every process holding a GPU compute
//! context. On a laptop whose dGPU also renders the desktop, that set includes
//! the Windows compositor and shell (dwm, explorer, the Start/Search/Shell
//! hosts, ...). Killing those tears down the user's whole session, so the
//! terminate feature must skip them. This is the single source of truth shared
//! by both the CLI (`taskkill`) and the tray (`gpu_taskkill`).

/// Session-critical Windows processes that must never be terminated, even if
/// nvidia-smi reports them as GPU users. Matched case-insensitively against the
/// executable name, with or without the `.exe` suffix and tolerant of a full
/// path (see [`is_protected_process`]).
pub const PROTECTED_PROCESSES: &[&str] = &[
    // Compositor + core shell.
    "dwm.exe",
    "explorer.exe",
    // Modern shell surfaces (Start, Search, action center, settings, lock, IME).
    "StartMenuExperienceHost.exe",
    "SearchHost.exe",
    "SearchApp.exe",
    "ShellExperienceHost.exe",
    "ShellHost.exe",
    "ApplicationFrameHost.exe",
    "SystemSettings.exe",
    "LockApp.exe",
    "TextInputHost.exe",
    "sihost.exe",
    "ctfmon.exe",
    "fontdrvhost.exe",
    "taskhostw.exe",
    // Cross-device / Phone-Link helpers observed holding GPU contexts.
    "PhoneExperienceHost.exe",
    "CrossDeviceResume.exe",
    // OS-critical. nvidia-smi shouldn't list these, but never kill them.
    "csrss.exe",
    "wininit.exe",
    "winlogon.exe",
    "services.exe",
    "lsass.exe",
    "smss.exe",
    "svchost.exe",
    // Never terminate ourselves.
    "razer-tray.exe",
    "razer-cli.exe",
];

/// True if `name` is a session-critical process that the dGPU-terminate feature
/// must skip. `name` may be a bare executable name (`"explorer.exe"`), a stem
/// without the suffix (`"explorer"`), or a full path (`r"C:\Windows\explorer.exe"`);
/// all are matched case-insensitively against [`PROTECTED_PROCESSES`].
pub fn is_protected_process(name: &str) -> bool {
    // Reduce to the executable's base name so a full path still matches.
    let base = name.rsplit(['\\', '/']).next().unwrap_or(name);
    PROTECTED_PROCESSES.iter().any(|p| {
        p.eq_ignore_ascii_case(base)
            || p.strip_suffix(".exe")
                .is_some_and(|stem| stem.eq_ignore_ascii_case(base))
    })
}

/// A named compute process from nvidia-smi. A PID alone can be recycled
/// between the query and the OS lookup. Skip placeholders and ambiguous rows.
pub fn gpu_candidate(line: &str) -> Option<(u32, &str)> {
    let (path, pid) = line.rsplit_once(',')?;
    let pid = pid.trim().parse::<u32>().ok()?;
    let path = path.trim().trim_matches('"');
    if path.eq_ignore_ascii_case("N/A") {
        return None;
    }
    let name = path.rsplit(['\\', '/']).next()?.trim();
    if pid == 0
        || name.is_empty()
        || name.starts_with('[')
        || name.eq_ignore_ascii_case("Insufficient Permissions")
        || is_protected_process(name)
    {
        return None;
    }
    Some((pid, name))
}

/// Whether the OS's name for a process is the one nvidia-smi reported.
/// Linux keeps only the first 15 bytes of a process name.
pub fn same_process_name(os_name: &str, reported: &str) -> bool {
    os_name.eq_ignore_ascii_case(reported)
        || (cfg!(target_os = "linux")
            && os_name.len() == 15
            && reported.as_bytes().starts_with(os_name.as_bytes()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_truncated_linux_name_still_matches() {
        assert!(same_process_name("Game.EXE", "game.exe"));
        assert!(!same_process_name("game.exe", "game2.exe"));
        assert_eq!(
            same_process_name("a_long_process_", "a_long_process_name"),
            cfg!(target_os = "linux")
        );
        assert!(!same_process_name("short", "shorter"));
    }

    #[test]
    fn protects_shell_and_compositor_case_insensitively() {
        assert!(is_protected_process("explorer.exe"));
        assert!(is_protected_process("EXPLORER.EXE"));
        assert!(is_protected_process("dwm.exe"));
        assert!(is_protected_process("StartMenuExperienceHost.exe"));
        assert!(is_protected_process("searchhost.exe"));
    }

    #[test]
    fn matches_with_or_without_exe_suffix() {
        assert!(is_protected_process("explorer"));
        assert!(is_protected_process("dwm"));
    }

    #[test]
    fn matches_a_full_path() {
        assert!(is_protected_process(r"C:\Windows\explorer.exe"));
        assert!(is_protected_process("/usr/bin/dwm.exe"));
    }

    #[test]
    fn does_not_protect_ordinary_gpu_apps() {
        assert!(!is_protected_process("game.exe"));
        assert!(!is_protected_process("python.exe"));
        assert!(!is_protected_process("NVIDIA Overlay.exe"));
        // A substring of a protected name must not false-match.
        assert!(!is_protected_process("notexplorer.exe"));
    }

    #[test]
    fn gpu_candidates_require_a_name_and_a_valid_pid() {
        assert_eq!(
            gpu_candidate(r"C:\Games\My Game.exe, 124"),
            Some((124, "My Game.exe"))
        );
        for bad in [
            "",
            "game.exe, 0",
            ", 42",
            "game.exe, ?",
            "[Not Found], 44",
            "Insufficient Permissions, 10",
            "C:\\Windows\\DWM.EXE, 42",
            "N/A, 3",
        ] {
            assert_eq!(gpu_candidate(bad), None, "{bad}");
        }
    }

    #[test]
    fn never_kills_self() {
        assert!(is_protected_process("razer-tray.exe"));
        assert!(is_protected_process("razer-cli.exe"));
    }
}
