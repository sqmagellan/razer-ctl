//! OS-specific glue, gathered behind one door: power-state detection, dGPU process
//! termination, autostart registration, the keyboard hook + idle signal, the
//! display-state monitor, and process efficiency hints. Everything Windows- or
//! Linux-only lives here so the rest of the crate reads as portable logic.

use anyhow::Result;
use std::process::Command as procCommand;
use sysinfo::{ProcessExt, ProcessRefreshKind, Signal, System, SystemExt};

#[cfg(target_os = "windows")]
use std::sync::atomic::{AtomicBool, Ordering};

/// Tracks whether the console display is powered on. Updated by the power-setting
/// notification handler; read by the event loop to gate the firmware always-on
/// flag. Starts true (fail-open: keyboard stays lit if we never hear otherwise).
#[cfg(target_os = "windows")]
pub static DISPLAY_ON: AtomicBool = AtomicBool::new(true);

/// Tracks whether the current Windows desktop session is locked. Updated via
/// `WM_WTSSESSION_CHANGE`; pauses the always-on keyboard keep-alive while locked.
#[cfg(target_os = "windows")]
pub static SESSION_LOCKED: AtomicBool = AtomicBool::new(false);

/// Set on `PBT_APMSUSPEND` and cleared on resume or display-on; lets the event
/// loop discard stale wake checks queued before a suspend.
#[cfg(target_os = "windows")]
static SUSPENDED: AtomicBool = AtomicBool::new(false);

/// Set on `PBT_APMPOWERSTATUSCHANGE` so the event loop re-checks AC/battery and
/// the charger (`0x078c`) immediately without waiting for the next idle poll.
#[cfg(target_os = "windows")]
static POWER_STATUS_CHANGED: AtomicBool = AtomicBool::new(false);

/// Coalesce display changes on the window thread. The tray owns the menu and
/// enumerates modes on the main thread, outside the broadcast handler.
#[cfg(windows)]
static DISPLAY_CHANGED: AtomicBool = AtomicBool::new(false);

pub fn take_display_changed() -> bool {
    #[cfg(windows)]
    {
        DISPLAY_CHANGED.swap(false, Ordering::Relaxed)
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// Optional wakeup callback for the main `tao` event loop (registered before
/// `spawn_display_state_monitor`).
#[cfg(target_os = "windows")]
static MAIN_LOOP_WAKE: std::sync::OnceLock<Box<dyn Fn() + Send + Sync>> =
    std::sync::OnceLock::new();

#[cfg(target_os = "windows")]
pub fn set_main_loop_wake(wake: impl Fn() + Send + Sync + 'static) {
    let _ = MAIN_LOOP_WAKE.set(Box::new(wake));
}

#[cfg(target_os = "windows")]
pub fn wake_main_loop() {
    if let Some(w) = MAIN_LOOP_WAKE.get() {
        w();
    }
}

#[cfg(target_os = "windows")]
pub fn take_suspended() -> bool {
    SUSPENDED.swap(false, Ordering::Relaxed)
}

#[cfg(not(target_os = "windows"))]
pub fn take_suspended() -> bool {
    false
}

#[cfg(target_os = "windows")]
pub fn take_power_status_changed() -> bool {
    POWER_STATUS_CHANGED.swap(false, Ordering::Relaxed)
}

#[cfg(not(target_os = "windows"))]
pub fn take_power_status_changed() -> bool {
    false
}

#[cfg(target_os = "windows")]
use windows::Win32::Foundation::HANDLE;
#[cfg(target_os = "windows")]
use windows::Win32::System::Power::{GetSystemPowerStatus, SYSTEM_POWER_STATUS};
#[cfg(target_os = "windows")]
use windows::Win32::System::Threading::{
    GetCurrentProcess, ProcessPowerThrottling, SetPriorityClass, SetProcessInformation,
    IDLE_PRIORITY_CLASS, PROCESS_POWER_THROTTLING_CURRENT_VERSION,
    PROCESS_POWER_THROTTLING_EXECUTION_SPEED, PROCESS_POWER_THROTTLING_STATE,
};

/// Whether the machine is on AC: `Some(true)` AC, `Some(false)` battery, `None` when Windows
/// cannot say.
///
/// `ACLineStatus` is 0 (battery), 1 (AC) or 255 (unknown). Unknown, and a failed call, used
/// to count as AC, which could put an AC performance profile on a machine running on
/// battery. The caller keeps its last known answer instead, the only choice that can't flip
/// the profile on a non-answer, and a profile still waiting for its first reading is not
/// read on a guess at all (`librazer::observe::mode`).
#[cfg(target_os = "windows")]
pub fn power_source() -> Option<bool> {
    // SAFETY: `status` is a fully-default-initialized SYSTEM_POWER_STATUS; we pass a
    // valid &mut to it and GetSystemPowerStatus only writes through that pointer.
    unsafe {
        let mut status = SYSTEM_POWER_STATUS::default();
        match GetSystemPowerStatus(&mut status) {
            Ok(()) => match status.ACLineStatus {
                0 => Some(false),
                1 => Some(true),
                other => {
                    log::debug!("ACLineStatus {other} (unknown)");
                    None
                }
            },
            Err(e) => {
                log::warn!("Failed to get power status: {:?}", e);
                None
            }
        }
    }
}

/// Battery charge and whether it is charging, for the keyboard's battery bar. `None` when
/// Windows cannot say (no battery, or an unknown percent).
#[cfg(target_os = "windows")]
pub fn battery_level() -> Option<librazer::keyboard::BatteryLevel> {
    // SAFETY: as in `get_power_state`.
    let status = unsafe {
        let mut status = SYSTEM_POWER_STATUS::default();
        GetSystemPowerStatus(&mut status).ok()?;
        status
    };
    // BatteryFlag 128 = no system battery, 255 = unknown; bit 8 = charging.
    if status.BatteryLifePercent > 100 || status.BatteryFlag == 128 || status.BatteryFlag == 255 {
        return None;
    }
    Some(librazer::keyboard::BatteryLevel {
        percent: status.BatteryLifePercent,
        charging: status.BatteryFlag & 8 != 0,
    })
}

#[cfg(not(target_os = "windows"))]
pub fn battery_level() -> Option<librazer::keyboard::BatteryLevel> {
    None
}

#[cfg(target_os = "linux")]
pub fn power_source() -> Option<bool> {
    linux_power_state().ok()
}

#[cfg(target_os = "linux")]
fn linux_power_state() -> Result<bool> {
    // Try AC adapter first
    if let Ok(online) = std::fs::read_to_string("/sys/class/power_supply/AC/online")
        .or_else(|_| std::fs::read_to_string("/sys/class/power_supply/AC0/online"))
        .or_else(|_| std::fs::read_to_string("/sys/class/power_supply/ACAD/online"))
    {
        return Ok(online.trim() == "1");
    }

    // Fallback: check battery status
    if let Ok(status) = std::fs::read_to_string("/sys/class/power_supply/BAT0/status")
        .or_else(|_| std::fs::read_to_string("/sys/class/power_supply/BAT1/status"))
    {
        let status = status.trim();
        return Ok(status == "Charging" || status == "Full" || status == "Not charging");
    }

    anyhow::bail!("could not detect the power state")
}

#[cfg(target_os = "windows")]
const AUTOSTART_RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
#[cfg(target_os = "windows")]
const AUTOSTART_VALUE_NAME: &str = "razer-tray";

/// Whether razer-tray is registered to launch at login (HKCU Run key).
#[cfg(target_os = "windows")]
pub fn autostart_enabled() -> bool {
    use winreg::enums::HKEY_CURRENT_USER;
    use winreg::RegKey;
    RegKey::predef(HKEY_CURRENT_USER)
        .open_subkey(AUTOSTART_RUN_KEY)
        .and_then(|run| run.get_value::<String, _>(AUTOSTART_VALUE_NAME))
        .is_ok()
}

/// Register/unregister razer-tray for launch at login via the per-user Run key.
#[cfg(target_os = "windows")]
pub fn set_autostart(enable: bool) -> Result<()> {
    use winreg::enums::HKEY_CURRENT_USER;
    use winreg::RegKey;
    let (run, _) = RegKey::predef(HKEY_CURRENT_USER).create_subkey(AUTOSTART_RUN_KEY)?;
    if enable {
        let exe = std::env::current_exe()?;
        // Quote the path so a space in it doesn't break the command.
        run.set_value(AUTOSTART_VALUE_NAME, &format!("\"{}\"", exe.display()))?;
        log::info!("Autostart enabled: {}", exe.display());
    } else {
        let _ = run.delete_value(AUTOSTART_VALUE_NAME); // ignore "not present"
        log::info!("Autostart disabled");
    }
    Ok(())
}

/// The file names of running desktop apps (visible, unowned, titled top-level windows),
/// for the rules window's app picker. Falls back to a process scan off Windows.
#[cfg(target_os = "windows")]
pub fn running_process_names() -> Vec<String> {
    use std::collections::BTreeSet;
    use windows::core::PWSTR;
    use windows::Win32::Foundation::{CloseHandle, BOOL, HWND, LPARAM};
    use windows::Win32::System::Threading::{
        OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32,
        PROCESS_QUERY_LIMITED_INFORMATION,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetWindow, GetWindowTextLengthW, GetWindowThreadProcessId, IsWindowVisible,
        GW_OWNER,
    };

    unsafe extern "system" fn collect(hwnd: HWND, out: LPARAM) -> BOOL {
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            if out.0 == 0 {
                return BOOL(0);
            }
            if !IsWindowVisible(hwnd).as_bool()
                || GetWindow(hwnd, GW_OWNER).0 != 0
                || GetWindowTextLengthW(hwnd) <= 0
            {
                return BOOL(1);
            }
            let mut pid = 0u32;
            GetWindowThreadProcessId(hwnd, Some(&mut pid));
            if pid != 0 {
                let pids = &mut *(out.0 as *mut BTreeSet<u32>);
                pids.insert(pid);
            }
            BOOL(1)
        }))
        .unwrap_or(BOOL(1))
    }

    let mut pids = BTreeSet::<u32>::new();
    // SAFETY: `pids` outlives the synchronous EnumWindows call.
    let _ = unsafe { EnumWindows(Some(collect), LPARAM(&mut pids as *mut _ as isize)) };
    let mut names = Vec::with_capacity(pids.len());
    for pid in pids {
        // SAFETY: handle is closed on every path; buffer is sized in and out.
        unsafe {
            let Ok(h) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
                continue;
            };
            let mut buf = vec![0u16; 1024];
            let mut len = buf.len() as u32;
            let ok = QueryFullProcessImageNameW(
                h,
                PROCESS_NAME_WIN32,
                PWSTR(buf.as_mut_ptr()),
                &mut len,
            )
            .is_ok();
            let _ = CloseHandle(h);
            if ok && len > 0 {
                let path = String::from_utf16_lossy(&buf[..len as usize]);
                if let Some(exe) = path.rsplit('\\').next() {
                    if !exe.is_empty() {
                        names.push(exe.to_string());
                    }
                }
            }
        }
    }
    names
}

#[cfg(not(target_os = "windows"))]
#[allow(dead_code)]
pub fn running_process_names() -> Vec<String> {
    let mut sys = System::new();
    sys.refresh_processes_specifics(ProcessRefreshKind::new());
    sys.processes()
        .values()
        .map(|p| p.name().to_string())
        .collect()
}

/// The programs using the NVIDIA GPU, for the rules window's app list. Uses the
/// Windows `GPU Process Memory` PDH counters (via `gpu_sleep`), so it finds D3D/Vulkan
/// games as well as CUDA apps without waking the dGPU or spawning `nvidia-smi`.
#[cfg(target_os = "windows")]
pub fn gpu_process_names() -> Vec<String> {
    if !nvidia_gpu().is_some_and(|g| !g.asleep) {
        return Vec::new();
    }
    crate::gpu_sleep::holder_names()
}

#[cfg(not(target_os = "windows"))]
#[allow(dead_code)]
pub fn gpu_process_names() -> Vec<String> {
    Vec::new()
}

/// Open a text file for hand editing ("Edit config and view guide..."). Notepad, not the file's
/// association: `.toml` has none on a stock Windows, and Notepad is always there.
#[cfg(target_os = "windows")]
pub fn open_in_editor(path: &std::path::Path) -> Result<()> {
    std::process::Command::new("notepad.exe")
        .arg(path)
        .spawn()?;
    Ok(())
}

#[cfg(not(target_os = "windows"))]
pub fn open_in_editor(path: &std::path::Path) -> Result<()> {
    std::process::Command::new("xdg-open").arg(path).spawn()?;
    Ok(())
}

/// Show `text` as a notification from razer-tray's own tray icon: a balloon
/// (`Shell_NotifyIconW`, `NIF_INFO`), which Windows 10/11 shows as a toast from the app,
/// with `NIIF_NOSOUND` and `NIIF_RESPECT_QUIET_TIME` set. Returns whether Windows took it.
/// `tray-icon` 0.19 has no notification API and keeps its window and icon id private, so
/// this finds the icon's window (class `tray_icon_app`, this process) and tries the first
/// few ids; Windows refuses a modify for an icon that isn't there. A failure is logged.
#[cfg(target_os = "windows")]
pub fn notify(text: &str) -> bool {
    use windows::Win32::Foundation::{BOOL, HWND, LPARAM};
    use windows::Win32::System::Threading::GetCurrentProcessId;
    use windows::Win32::UI::Shell::{
        Shell_NotifyIconW, NIF_INFO, NIIF_INFO, NIIF_NOSOUND, NIIF_RESPECT_QUIET_TIME, NIM_MODIFY,
        NOTIFYICONDATAW,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetClassNameW, GetWindowThreadProcessId,
    };

    unsafe extern "system" fn ours(hwnd: HWND, found: LPARAM) -> BOOL {
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            if found.0 == 0 {
                return BOOL(0);
            }
            let mut pid = 0u32;
            // SAFETY: a window handle from EnumWindows and an out-pointer to a local.
            GetWindowThreadProcessId(hwnd, Some(&mut pid));
            let mut class = [0u16; 64];
            // SAFETY: as above; the buffer's length bounds the copy.
            let n = GetClassNameW(hwnd, &mut class) as usize;
            // SAFETY: `found` is the address of the caller's `HWND`, alive for the whole enum.
            if pid == GetCurrentProcessId()
                && String::from_utf16_lossy(&class[..n.min(class.len())]) == "tray_icon_app"
            {
                *(found.0 as *mut HWND) = hwnd;
                return BOOL(0);
            }
            BOOL(1)
        }))
        .unwrap_or(BOOL(1))
    }

    let mut hwnd = HWND(0);
    // SAFETY: the callback writes only through the pointer to `hwnd`, which outlives it.
    let _ = unsafe { EnumWindows(Some(ours), LPARAM(&mut hwnd as *mut HWND as isize)) };
    if hwnd.0 == 0 {
        log::warn!("notice: the tray icon's window wasn't found; not shown");
        return false;
    }
    let copy = |dst: &mut [u16], s: &str| {
        for (d, c) in dst
            .iter_mut()
            .zip(s.encode_utf16().chain(std::iter::once(0)))
        {
            *d = c;
        }
        if let Some(last) = dst.last_mut() {
            *last = 0;
        }
    };
    let mut nid = NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uFlags: NIF_INFO,
        dwInfoFlags: NIIF_INFO | NIIF_NOSOUND | NIIF_RESPECT_QUIET_TIME,
        ..Default::default()
    };
    copy(&mut nid.szInfo, text);
    copy(&mut nid.szInfoTitle, "razer-tray");
    for id in 1..=8 {
        nid.uID = id;
        // SAFETY: a fully initialized NOTIFYICONDATAW with its own size in cbSize.
        if unsafe { Shell_NotifyIconW(NIM_MODIFY, &nid) }.as_bool() {
            return true;
        }
    }
    log::warn!("notice: Windows refused it for every icon id tried; not shown");
    false
}

#[cfg(not(target_os = "windows"))]
pub fn notify(_text: &str) -> bool {
    false
}

/// Both actions are disruptive. Enter, closing the dialog, or a failed
/// dialog must all leave the machine alone. Call off the tray thread.
#[cfg(target_os = "windows")]
fn confirm_action(text: &str) -> bool {
    use windows::core::HSTRING;
    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::WindowsAndMessaging::{
        MessageBoxW, IDYES, MB_DEFBUTTON2, MB_ICONQUESTION, MB_SETFOREGROUND, MB_YESNO,
    };
    // SAFETY: two owned, NUL-terminated wide strings that outlive the call; no owner window.
    let answer = unsafe {
        MessageBoxW(
            HWND(0),
            &HSTRING::from(text),
            &HSTRING::from("Razer Tray"),
            MB_YESNO | MB_ICONQUESTION | MB_DEFBUTTON2 | MB_SETFOREGROUND,
        )
    };
    answer == IDYES
}

#[cfg(target_os = "windows")]
pub fn offer_restart(text: &str) {
    if !confirm_action(text) {
        log::info!("restart offer: declined; the change waits for the next restart");
        return;
    }
    log::info!("restart offer: accepted; restarting Windows");
    if let Err(e) = std::process::Command::new("shutdown")
        .args(["/r", "/t", "0"])
        .spawn()
    {
        log::warn!("restart: could not run shutdown: {e:?}");
    }
}

/// Off Windows the tray never restarts the machine; the change waits for the next start.
#[cfg(not(target_os = "windows"))]
pub fn offer_restart(text: &str) {
    log::info!("{text} (not restarting: Windows only)");
}

pub fn gpu_taskkill() -> Result<()> {
    use anyhow::Context;
    let mut query = procCommand::new("nvidia-smi");
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        query.creation_flags(0x08000000); // CREATE_NO_WINDOW
    }
    let output = query
        .args([
            "--query-compute-apps=process_name,pid",
            "--format=csv,noheader",
        ])
        .output()
        .context("Could not run nvidia-smi. Check the NVIDIA driver.")?;
    anyhow::ensure!(output.status.success(), "Could not list NVIDIA GPU apps.");

    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut sys = System::new();
    sys.refresh_processes_specifics(ProcessRefreshKind::new());
    let mut targets = Vec::new();
    for (pid, name) in stdout
        .lines()
        .filter_map(librazer::process_guard::gpu_candidate)
    {
        let pid = sysinfo::Pid::from(pid as usize);
        if let Some(p) = sys
            .process(pid)
            .filter(|p| librazer::process_guard::same_process_name(p.name(), name))
        {
            targets.push((pid, name, p.start_time()));
        }
    }
    targets.sort_unstable();
    targets.dedup();
    if targets.is_empty() {
        return gpu_message("No GPU compute apps were found that can be closed.");
    }

    let mut names: Vec<_> = targets.iter().map(|&(_, name, _)| name).collect();
    names.sort_unstable();
    names.dedup();
    let text = format!(
        "Force close these GPU apps? Unsaved work will be lost.\n\n{}",
        names.join("\n")
    );
    #[cfg(target_os = "windows")]
    let confirmed = confirm_action(&text);
    #[cfg(not(target_os = "windows"))]
    let confirmed = native_dialog::MessageDialog::new()
        .set_type(native_dialog::MessageType::Warning)
        .set_title("Razer Tray")
        .set_text(&text)
        .show_confirm()?;
    if !confirmed {
        return Ok(());
    }

    // Only the processes the user saw. Apps may have exited, or their PIDs
    // may now belong to different processes, while the dialog was open.
    let mut current = System::new();
    current.refresh_processes_specifics(ProcessRefreshKind::new());
    let mut failed = Vec::new();
    for (pid, name, started) in targets {
        let Some(p) = current.process(pid) else {
            continue;
        };
        if p.start_time() != started || !librazer::process_guard::same_process_name(p.name(), name)
        {
            continue;
        }
        let signal = if cfg!(windows) {
            Signal::Kill
        } else {
            Signal::Term
        };
        if !p.kill_with(signal).unwrap_or(false) {
            failed.push(name);
        }
    }
    if !failed.is_empty() {
        gpu_message(&format!("Could not close {}", failed.join(", ")))?;
    }
    Ok(())
}

pub fn gpu_message(text: &str) -> Result<()> {
    native_dialog::MessageDialog::new()
        .set_type(native_dialog::MessageType::Info)
        .set_title("Razer Tray")
        .set_text(text)
        .show_alert()?;
    Ok(())
}

/// Returns the system-wide "last input" tick (keyboard + mouse) from
/// GetLastInputInfo, or None if it can't be read / on non-Windows. The Mirror
/// refresh polls only when this value *changes* (new input since the last poll),
/// so reads happen while you're actively using the machine -- including moving the
/// trackpad to reach the tray -- but stop the instant you stop touching it. That
/// matters because the keyboard firmware re-brightens the backlight on ANY HID
/// activity (including our reads); gating on real input keeps us from re-poking an
/// idle, dimming keyboard, so it dims off normally. (The trackpad movement that
/// brings you to the tray already woke the backlight, so the hover read is free.)
#[cfg(target_os = "windows")]
pub fn last_input_tick() -> Option<u32> {
    use windows::Win32::UI::Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO};
    // SAFETY: `info` is initialized with the cbSize the API contract requires; we pass
    // a valid &mut and only read dwTime back after a successful (TRUE) return.
    unsafe {
        let mut info = LASTINPUTINFO {
            cbSize: std::mem::size_of::<LASTINPUTINFO>() as u32,
            dwTime: 0,
        };
        if GetLastInputInfo(&mut info).as_bool() {
            Some(info.dwTime)
        } else {
            None // can't determine -> caller treats as "always refresh"
        }
    }
}

#[cfg(not(target_os = "windows"))]
pub fn last_input_tick() -> Option<u32> {
    // No cheap, portable idle signal here; returning None makes the caller fall
    // back to a plain timed refresh (the original always-refresh behavior).
    None
}

/// Latest dGPU telemetry, published by [`spawn_gpu_telemetry_monitor`] and read by the
/// tooltip. Packed into atomics so the UI thread never blocks on a subprocess.
///
/// [`GPU_UNAVAILABLE`] means "no reading": no NVIDIA tools, no dGPU, or the query failed.
/// The tooltip omits the fields entirely in that case rather than showing a zero, because
/// "0 °C" reads as a measurement and would be a lie.
#[cfg(target_os = "windows")]
pub static GPU_TEMP_C: std::sync::atomic::AtomicU32 =
    std::sync::atomic::AtomicU32::new(GPU_UNAVAILABLE);
/// dGPU board power in centiwatts (so one decimal survives an integer atomic).
#[cfg(target_os = "windows")]
pub static GPU_POWER_CW: std::sync::atomic::AtomicU32 =
    std::sync::atomic::AtomicU32::new(GPU_UNAVAILABLE);

/// Sentinel for "we have no valid reading".
///
/// Windows-gated like every use of it: the telemetry atomics, `gpu_telemetry`, and the
/// monitor thread are all Windows-only, so an ungated constant here is dead code on
/// Linux -- which `-D warnings` in CI correctly rejects.
#[cfg(target_os = "windows")]
pub const GPU_UNAVAILABLE: u32 = u32::MAX;

/// How often to sample the dGPU. Slow on purpose: this is a tooltip garnish, and each
/// sample costs an `nvidia-smi` process (~60-80 ms measured on the Blade 16 2023).
#[cfg(target_os = "windows")]
const GPU_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_secs(5);

/// Give the driver a minute to start. After that, try one sample every
/// five minutes of wall time, still subject to demand and confirmed D0.
#[cfg(any(windows, test))]
const GPU_MAX_CONSECUTIVE_FAILURES: u32 = 12;

#[cfg(any(windows, test))]
#[derive(Default)]
struct SmiRetry {
    failures: u32,
    retry_at: Option<std::time::Instant>,
}

#[cfg(any(windows, test))]
impl SmiRetry {
    fn ready(&self, now: std::time::Instant) -> bool {
        self.retry_at.is_none_or(|at| now >= at)
    }

    fn failed(&mut self, now: std::time::Instant) {
        self.failures = self.failures.saturating_add(1);
        if self.failures >= GPU_MAX_CONSECUTIVE_FAILURES {
            self.retry_at = Some(now + std::time::Duration::from_secs(300));
        }
    }
}

/// Current dGPU temperature (°C) and board power (watts), if a reading is available.
///
/// `watts` is 0.0 when the temperature is known but power isn't (some GPUs don't report
/// `power.draw`); callers should treat that as "no power figure" rather than "0 W".
#[cfg(target_os = "windows")]
pub fn gpu_telemetry() -> Option<(u32, f32)> {
    use std::sync::atomic::Ordering;
    let temp = GPU_TEMP_C.load(Ordering::Relaxed);
    if temp == GPU_UNAVAILABLE {
        return None;
    }
    let watts = match GPU_POWER_CW.load(Ordering::Relaxed) {
        GPU_UNAVAILABLE => 0.0,
        cw => cw as f32 / 100.0,
    };
    Some((temp, watts))
}

/// No dGPU telemetry source wired up off Windows, so the tooltip omits those fields.
#[cfg(not(target_os = "windows"))]
pub fn gpu_telemetry() -> Option<(u32, f32)> {
    None
}

/// The dGPU's power state as the telemetry monitor last saw it (PnP, which doesn't wake
/// it): 0 unknown (no NVIDIA dGPU found, or not polled yet), 1 awake, 2 powered down.
#[cfg(target_os = "windows")]
static DGPU_POWER: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

/// The dGPU temperature and when it was taken, as one value, for the fan guard (which
/// counts each observation once). Under one lock, so a reader never pairs a new
/// temperature with an old time or the other way round; [`GPU_TEMP_C`] stays the
/// tooltip's lock-free copy.
#[cfg(target_os = "windows")]
static GPU_TEMP_SAMPLE: std::sync::Mutex<Option<(u32, std::time::Instant)>> =
    std::sync::Mutex::new(None);

#[cfg(target_os = "windows")]
fn store_gpu_temp(temp: u32) {
    if let Ok(mut sample) = GPU_TEMP_SAMPLE.lock() {
        *sample = Some((temp, std::time::Instant::now()));
    }
    GPU_TEMP_C.store(temp, std::sync::atomic::Ordering::Relaxed);
}

/// No temperature now (the dGPU powered down, or telemetry gave up).
#[cfg(target_os = "windows")]
fn clear_gpu_temp() {
    if let Ok(mut sample) = GPU_TEMP_SAMPLE.lock() {
        *sample = None;
    }
    GPU_TEMP_C.store(GPU_UNAVAILABLE, std::sync::atomic::Ordering::Relaxed);
}

/// `Some(true)` when the dGPU is known to be powered down, `Some(false)` when known awake,
/// `None` when the tray doesn't know (no NVIDIA dGPU, or its state unreadable).
#[cfg(target_os = "windows")]
pub fn dgpu_asleep() -> Option<bool> {
    match DGPU_POWER.load(std::sync::atomic::Ordering::Relaxed) {
        1 => Some(false),
        2 => Some(true),
        _ => None,
    }
}

#[cfg(not(target_os = "windows"))]
pub fn dgpu_asleep() -> Option<bool> {
    None
}

/// The dGPU temperature from Windows and when it was taken, while there is one.
#[cfg(target_os = "windows")]
pub fn gpu_temperature_sample() -> Option<(u32, std::time::Instant)> {
    *GPU_TEMP_SAMPLE.lock().ok()?
}

#[cfg(not(target_os = "windows"))]
pub fn gpu_temperature_sample() -> Option<(u32, std::time::Instant)> {
    None
}

/// DEVICE_POWER_STATE. D1/D2 and unspecified values are neither proof
/// that it is safe to query the GPU nor evidence that the GPU is cool.
#[cfg(any(windows, test))]
fn gpu_power_asleep(state: u32) -> Option<bool> {
    match state {
        1 => Some(false), // D0
        4 => Some(true),  // D3
        _ => None,
    }
}

/// The NVIDIA dGPU as the PnP manager sees it. Neither field is read from the GPU itself.
#[cfg(target_os = "windows")]
#[derive(Clone, Copy, Debug, PartialEq)]
struct NvidiaGpu {
    /// Powered down (D3), from the power state Windows keeps for the device.
    asleep: bool,
    /// The adapter LUID (`DEVPKEY_Gpu_Luid`), which opens it for [`d3dkmt_temperature`].
    luid: Option<u64>,
}

/// The NVIDIA dGPU's power state and adapter LUID, from its device node. Reading them asks
/// the PnP manager, not the GPU, so it can't wake the GPU; `nvidia-smi` can. None if there
/// is no NVIDIA display adapter or its power state can't be read.
#[cfg(target_os = "windows")]
fn nvidia_gpu() -> Option<NvidiaGpu> {
    use windows::core::{w, GUID, PCWSTR};
    use windows::Win32::Devices::DeviceAndDriverInstallation::{
        CM_Get_DevNode_PropertyW, CM_Get_Device_ID_ListW, CM_Get_Device_ID_List_SizeW,
        CM_Locate_DevNodeW, CM_GETIDLIST_FILTER_CLASS, CM_GETIDLIST_FILTER_PRESENT,
        CM_LOCATE_DEVNODE_NORMAL, CR_SUCCESS,
    };
    use windows::Win32::Devices::Properties::{
        DEVPKEY_Device_PowerData, DEVPROPKEY, DEVPROPTYPE, DEVPROP_TYPE_UINT64,
    };

    /// DEVPKEY_Gpu_Luid (devpkey.h), DEVPROP_TYPE_UINT64.
    const DEVPKEY_GPU_LUID: DEVPROPKEY = DEVPROPKEY {
        fmtid: GUID::from_u128(0x60b193cb_5276_4d0f_96fc_f173abad3ec6),
        pid: 2,
    };

    // The Display adapter setup class.
    let class = w!("{4d36e968-e325-11ce-bfc1-08002be10318}");
    let flags = CM_GETIDLIST_FILTER_CLASS | CM_GETIDLIST_FILTER_PRESENT;
    // SAFETY: plain Configuration Manager calls with buffers sized as the API reports;
    // the returned list is NUL-separated wide strings ending in an empty one.
    unsafe {
        let mut len = 0u32;
        if CM_Get_Device_ID_List_SizeW(&mut len, class, flags) != CR_SUCCESS || len == 0 {
            return None;
        }
        let mut list = vec![0u16; len as usize];
        if CM_Get_Device_ID_ListW(class, &mut list, flags) != CR_SUCCESS {
            return None;
        }
        for id in list.split(|&c| c == 0).filter(|id| !id.is_empty()) {
            if !String::from_utf16_lossy(id)
                .to_ascii_uppercase()
                .starts_with("PCI\\VEN_10DE")
            {
                continue;
            }
            let mut id_z = id.to_vec();
            id_z.push(0);
            let mut devinst = 0u32;
            if CM_Locate_DevNodeW(
                &mut devinst,
                PCWSTR(id_z.as_ptr()),
                CM_LOCATE_DEVNODE_NORMAL,
            ) != CR_SUCCESS
            {
                continue;
            }
            // CM_POWER_DATA: u32 size, then the most recent DEVICE_POWER_STATE
            // (1 = D0 ... 4 = D3).
            let mut data = [0u8; 64];
            let mut size = data.len() as u32;
            let mut kind = DEVPROPTYPE::default();
            if CM_Get_DevNode_PropertyW(
                devinst,
                &DEVPKEY_Device_PowerData,
                &mut kind,
                Some(data.as_mut_ptr()),
                &mut size,
                0,
            ) != CR_SUCCESS
                || size < 8
            {
                continue;
            }
            let state = u32::from_le_bytes([data[4], data[5], data[6], data[7]]);
            let asleep = gpu_power_asleep(state)?;
            let mut luid = [0u8; 8];
            let mut luid_size = luid.len() as u32;
            let luid = (CM_Get_DevNode_PropertyW(
                devinst,
                &DEVPKEY_GPU_LUID,
                &mut kind,
                Some(luid.as_mut_ptr()),
                &mut luid_size,
                0,
            ) == CR_SUCCESS
                && kind == DEVPROP_TYPE_UINT64
                && luid_size == 8)
                .then(|| u64::from_le_bytes(luid));
            return Some(NvidiaGpu { asleep, luid });
        }
        None
    }
}

/// Whether the dGPU is powered down (D3), for `gpu_sleep`. See [`nvidia_gpu`].
#[cfg(target_os = "windows")]
pub(crate) fn nvidia_gpu_asleep() -> Option<bool> {
    nvidia_gpu().map(|g| g.asleep)
}

/// Whole degrees from the tenths D3DKMT reports. 0 is what a driver that doesn't fill the
/// field leaves there, and anything at or above 150 °C isn't a reading.
#[cfg(any(target_os = "windows", test))]
fn kmt_celsius(tenths: u32) -> Option<u32> {
    (1..1500).contains(&tenths).then(|| (tenths + 5) / 10)
}

/// The dGPU temperature from the graphics kernel's adapter performance data
/// (`D3DKMTQueryAdapterInfo`, `KMTQAITYPE_ADAPTERPERFDATA`), the figure Task Manager shows.
/// No process and no vendor tool: about 0.2 ms against 40-50 ms for an `nvidia-smi` sample,
/// and its raw tenths matched `nvidia-smi` to 0.1 °C (`0x029F`, 2026-10-22). This driver leaves the
/// structure's power and fan fields at 0, so the board power still comes from `nvidia-smi`.
/// Asked only while the PnP manager says the GPU is awake, like `nvidia-smi`. None when a
/// call fails or the field is empty.
#[cfg(target_os = "windows")]
fn d3dkmt_temperature(luid: u64) -> Option<u32> {
    use windows::Wdk::Graphics::Direct3D::{
        D3DKMTCloseAdapter, D3DKMTOpenAdapterFromLuid, D3DKMTQueryAdapterInfo,
        D3DKMT_ADAPTER_PERFDATA, D3DKMT_CLOSEADAPTER, D3DKMT_OPENADAPTERFROMLUID,
        D3DKMT_QUERYADAPTERINFO, KMTQAITYPE_ADAPTERPERFDATA,
    };
    use windows::Win32::Foundation::LUID;

    let mut open = D3DKMT_OPENADAPTERFROMLUID {
        AdapterLuid: LUID {
            LowPart: luid as u32,
            HighPart: (luid >> 32) as i32,
        },
        hAdapter: 0,
    };
    let mut perf = D3DKMT_ADAPTER_PERFDATA::default();
    // SAFETY: the windows crate's own bindings and structures; the query buffer is the
    // structure the query type names, with its exact size, and outlives the call. The
    // adapter handle is closed on every path once it was opened.
    unsafe {
        // NTSTATUS: negative is an error.
        if D3DKMTOpenAdapterFromLuid(&mut open).0 < 0 {
            return None;
        }
        let mut query = D3DKMT_QUERYADAPTERINFO {
            hAdapter: open.hAdapter,
            Type: KMTQAITYPE_ADAPTERPERFDATA,
            pPrivateDriverData: &mut perf as *mut D3DKMT_ADAPTER_PERFDATA as *mut core::ffi::c_void,
            PrivateDriverDataSize: std::mem::size_of::<D3DKMT_ADAPTER_PERFDATA>() as u32,
        };
        let status = D3DKMTQueryAdapterInfo(&mut query);
        let _ = D3DKMTCloseAdapter(&D3DKMT_CLOSEADAPTER {
            hAdapter: open.hAdapter,
        });
        if status.0 < 0 {
            return None;
        }
    }
    kmt_celsius(perf.Temperature)
}

/// How often the board power is sampled while the temperature comes from D3DKMT: each
/// sample is an `nvidia-smi` process. Sooner when the temperature moves by
/// [`WATTS_TEMP_STEP`], because a load change moves both.
#[cfg(any(target_os = "windows", test))]
const WATTS_EVERY: std::time::Duration = std::time::Duration::from_secs(30);
#[cfg(any(target_os = "windows", test))]
const WATTS_TEMP_STEP: u32 = 3;

/// Polls in a row the dGPU must be seen awake before `nvidia-smi` may run. In Optimus mode
/// other programs wake the GPU for a fraction of a second at a time; by the time a process
/// started on such a wake gets going, the GPU is often back in D3, and it would wake again.
#[cfg(any(target_os = "windows", test))]
const SMI_AWAKE_POLLS: u32 = 2;

/// Whether the dGPU has been awake long enough for `nvidia-smi`: see [`SMI_AWAKE_POLLS`].
#[cfg(any(target_os = "windows", test))]
fn smi_allowed(awake_polls: u32) -> bool {
    awake_polls >= SMI_AWAKE_POLLS
}

/// Whether to run `nvidia-smi` this round. `kmt_temp` is this round's D3DKMT reading;
/// `last` is the age of the last power sample and the temperature at the time. Without a
/// D3DKMT reading, `nvidia-smi` is the temperature source too, so it runs every round.
#[cfg(any(target_os = "windows", test))]
fn watts_due(kmt_temp: Option<u32>, last: Option<(std::time::Duration, u32)>) -> bool {
    match (kmt_temp, last) {
        (None, _) | (_, None) => true,
        (Some(now), Some((age, then))) => {
            age >= WATTS_EVERY || now.abs_diff(then) >= WATTS_TEMP_STEP
        }
    }
}

/// The first line of `nvidia-smi --query-gpu=temperature.gpu,power.draw
/// --format=csv,noheader,nounits`: "54, 28.33" is 54 C and 28.33 W. Drivers that print the
/// temperature with decimals ("57.54, 36.76") failed a whole-number parse on every poll, so
/// the tooltip never showed the GPU (`0x029F`, 2026-10-21). Rounded to whole degrees; a
/// power field that isn't a number ("[N/A]") leaves only the temperature.
#[cfg(any(target_os = "windows", test))]
fn parse_gpu_telemetry(stdout: &str) -> Option<(u32, Option<f32>)> {
    let mut fields = stdout.lines().next()?.split(',').map(str::trim);
    let temp = fields
        .next()?
        .parse::<f32>()
        .ok()
        .filter(|t| t.is_finite() && *t >= 0.0)?;
    let watts = fields.next().and_then(|w| w.parse::<f32>().ok());
    Some((temp.round() as u32, watts))
}

/// One `nvidia-smi` sample: temperature and board power, or why it failed.
#[cfg(target_os = "windows")]
fn nvidia_smi_sample() -> Result<(u32, Option<f32>), String> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x08000000;
    let output = procCommand::new("nvidia-smi")
        .args([
            "--query-gpu=temperature.gpu,power.draw",
            "--format=csv,noheader,nounits",
        ])
        .creation_flags(CREATE_NO_WINDOW)
        .output();
    match &output {
        Ok(o) if o.status.success() => {
            if let Some(sample) = parse_gpu_telemetry(&String::from_utf8_lossy(&o.stdout)) {
                return Ok(sample);
            }
        }
        _ => {}
    }
    // The tool's own words -- "no dGPU" and "driver not ready yet" are very different for
    // someone filing a bug.
    Err(match &output {
        Ok(o) => format!(
            "exit {:?}, stdout {:?}, stderr {:?}",
            o.status.code(),
            String::from_utf8_lossy(&o.stdout).trim(),
            String::from_utf8_lossy(&o.stderr).trim()
        ),
        Err(e) => format!("could not run nvidia-smi: {e}"),
    })
}

/// Only the tooltip needs watts. A manual fan can still need temperature
/// samples during a long unattended render, including with the display off.
#[cfg(any(windows, test))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Demand {
    Paused,
    Guard,
    Tooltip,
}

#[cfg(any(windows, test))]
fn telemetry_demand(display: bool, locked: bool, idle_ms: Option<u32>, guard: bool) -> Demand {
    if display && !locked && idle_ms.is_none_or(|ms| ms < 60_000) {
        Demand::Tooltip
    } else if guard {
        Demand::Guard
    } else {
        Demand::Paused
    }
}

#[cfg(windows)]
pub struct Telemetry {
    demand: std::sync::Arc<std::sync::Mutex<Demand>>,
    worker: std::thread::Thread,
    last: Demand,
}

#[cfg(windows)]
impl Telemetry {
    pub fn update(&mut self, input: Option<u32>, guard: bool) {
        // GetLastInputInfo and GetTickCount use the same wrapping millisecond clock.
        let idle = input.map(|tick| {
            // SAFETY: GetTickCount takes no arguments and has no preconditions.
            let now = unsafe { windows::Win32::System::SystemInformation::GetTickCount() };
            now.wrapping_sub(tick)
        });
        let next = telemetry_demand(
            DISPLAY_ON.load(Ordering::Relaxed),
            SESSION_LOCKED.load(Ordering::Relaxed),
            idle,
            guard,
        );
        if next != self.last {
            *self.demand.lock().unwrap_or_else(|e| e.into_inner()) = next;
            self.last = next;
            self.worker.unpark();
        }
    }
}

/// Poll dGPU temperature and power on a background thread.
///
/// The temperature comes from D3DKMT ([`d3dkmt_temperature`]), a typed call through the
/// `windows` crate's own bindings, every [`GPU_POLL_INTERVAL`]. The board power comes from
/// an `nvidia-smi` process, deliberately a subprocess rather than FFI into `nvml.dll`:
/// getting an NVML signature subtly wrong is a crash in the user's tray, and this is
/// decoration. Each sample costs 40-80 ms, so it runs only when [`watts_due`] says so. If
/// D3DKMT gives no temperature, `nvidia-smi` supplies both every round, as before.
///
/// Fails open and silent: a machine with no NVIDIA tools, or no dGPU, simply never gets a
/// reading and the tooltip omits those fields.
///
/// A powered-down dGPU is left alone: neither source is asked while the PnP manager says
/// the GPU is in D3, since `nvidia-smi` would wake it, which on battery would cost more
/// than the reading is worth. The fields drop out of the tooltip until the GPU is awake for
/// some other reason. `nvidia-smi` also waits until the GPU has been awake for
/// [`SMI_AWAKE_POLLS`] polls in a row and checks once more just before it starts.
///
/// Repeated driver failures throttle the optional subprocess. Keep checking
/// Windows power state and temperature while requested, so a driver restart
/// can recover without restarting the tray and the fan guard keeps its inputs.
#[cfg(target_os = "windows")]
pub fn spawn_gpu_telemetry_monitor() -> Telemetry {
    use std::sync::atomic::Ordering;

    let mut smi = SmiRetry::default();
    // Age and temperature of the last power sample, for `watts_due`.
    let mut last_watts: Option<(std::time::Instant, u32)> = None;
    // Qualified state for log transitions: only report awake after SMI_AWAKE_POLLS
    // confirmed D0 polls so brief Optimus wakes don't spam the log every 5-25 s.
    let mut logged_asleep: Option<bool> = None;
    // Polls in a row with the GPU confirmed awake (Some(g) && !g.asleep).
    // An unreadable state (None) must not increment this.
    let mut awake_polls = 0u32;
    let demand = std::sync::Arc::new(std::sync::Mutex::new(Demand::Paused));
    let requested = demand.clone();
    let worker = std::thread::spawn(move || loop {
        let current = *requested.lock().unwrap_or_else(|e| e.into_inner());
        if current == Demand::Paused {
            clear_gpu_temp();
            DGPU_POWER.store(0, Ordering::Relaxed);
            GPU_POWER_CW.store(GPU_UNAVAILABLE, Ordering::Relaxed);
            last_watts = None;
            awake_polls = 0;
            // unpark retains its token even if the transition raced this check.
            std::thread::park();
            continue;
        }
        let gpu = nvidia_gpu();
        static FIRST_STATE: std::sync::Once = std::sync::Once::new();
        FIRST_STATE.call_once(|| log::info!("dGPU: {gpu:?}"));
        let asleep = gpu.is_some_and(|g| g.asleep);
        let confirmed_awake = gpu.is_some_and(|g| !g.asleep);
        DGPU_POWER.store(
            match gpu {
                Some(g) if g.asleep => 2,
                Some(_) => 1,
                None => 0,
            },
            Ordering::Relaxed,
        );
        awake_polls = if confirmed_awake {
            awake_polls.saturating_add(1)
        } else {
            0
        };
        if asleep {
            if logged_asleep != Some(true) {
                logged_asleep = Some(true);
                log::info!("dGPU powered down; pausing telemetry");
            }
            clear_gpu_temp();
            GPU_POWER_CW.store(GPU_UNAVAILABLE, Ordering::Relaxed);
            last_watts = None;
            std::thread::sleep(GPU_POLL_INTERVAL);
            continue;
        }
        if smi_allowed(awake_polls) && logged_asleep != Some(false) {
            logged_asleep = Some(false);
            log::info!("dGPU awake; resuming telemetry");
        }

        let kmt_temp = gpu.and_then(|g| g.luid).and_then(d3dkmt_temperature);
        if let Some(temp) = kmt_temp {
            static FIRST_KMT: std::sync::Once = std::sync::Once::new();
            FIRST_KMT
                .call_once(|| log::info!("dGPU temperature from D3DKMT: first sample {temp} C"));
            store_gpu_temp(temp);
        }

        let last = last_watts.map(|(at, temp)| (at.elapsed(), temp));
        // The guard still needs the fallback temperature when D3DKMT is unavailable.
        let need_smi_for_temp = kmt_temp.is_none();
        if smi.ready(std::time::Instant::now())
            && (current == Demand::Tooltip || need_smi_for_temp)
            && smi_allowed(awake_polls)
            && watts_due(kmt_temp, last)
            && nvidia_gpu().is_some_and(|g| !g.asleep)
        {
            match nvidia_smi_sample() {
                Ok((smi_temp, watts)) => {
                    smi = SmiRetry::default();
                    // Log the first good sample. Without this, "the tooltip shows no GPU
                    // fields" is undiagnosable from a log: success was previously silent,
                    // so an absent reading and a working one looked identical.
                    static FIRST_SAMPLE: std::sync::Once = std::sync::Once::new();
                    FIRST_SAMPLE.call_once(|| {
                        log::info!(
                            "dGPU telemetry: first nvidia-smi sample {smi_temp} C, {watts:?} W"
                        );
                    });
                    // Only publish temperature from nvidia-smi when D3DKMT did not already
                    // publish one this round (avoids stamping a second observation).
                    let temp = match kmt_temp {
                        Some(t) => t,
                        None => {
                            store_gpu_temp(smi_temp);
                            smi_temp
                        }
                    };
                    GPU_POWER_CW.store(
                        watts
                            .map(|w| (w * 100.0).round() as u32)
                            .unwrap_or(GPU_UNAVAILABLE),
                        Ordering::Relaxed,
                    );
                    last_watts = Some((std::time::Instant::now(), temp));
                }
                Err(detail) => {
                    smi.failed(std::time::Instant::now());
                    if smi.failures == 1 {
                        log::info!("dGPU nvidia-smi sample failed ({detail}); will retry");
                    } else if smi.failures == GPU_MAX_CONSECUTIVE_FAILURES {
                        log::info!(
                            "dGPU nvidia-smi unavailable; retrying at most every five minutes"
                        );
                        GPU_POWER_CW.store(GPU_UNAVAILABLE, Ordering::Relaxed);
                    }
                }
            }
        }

        // While only the temperature is requested, an old power sample can
        // outlive its usefulness even when temperatures keep arriving.
        if last_watts.is_some_and(|(at, _)| at.elapsed() > WATTS_EVERY * 2) {
            GPU_POWER_CW.store(GPU_UNAVAILABLE, Ordering::Relaxed);
            last_watts = None;
        }

        // A missing or reset adapter can leave old readings indefinitely.
        // Keep brief gaps, but never show a stale temperature as a live one.
        if kmt_temp.is_none()
            && gpu_temperature_sample()
                .is_some_and(|(_, at)| at.elapsed() > librazer::guard::FAN_GUARD_STALE)
        {
            clear_gpu_temp();
            GPU_POWER_CW.store(GPU_UNAVAILABLE, Ordering::Relaxed);
            last_watts = None;
        }

        std::thread::sleep(GPU_POLL_INTERVAL);
    });
    Telemetry {
        demand,
        worker: worker.thread().clone(),
        last: Demand::Paused,
    }
}

/// What woke the machine, as far as the tray can tell. See [`take_wake`].
// Only the Windows power thread constructs these.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum WakeSource {
    /// A `PBT_APMRESUME*` message. On this Blade it arrives for some resumes and not
    /// others (four hibernate-path resumes in September logged none).
    Resume,
    /// The console display came back on after being off for at least
    /// [`WAKE_DISPLAY_OFF_MIN`]. This is the signal Modern Standby reliably produces: the
    /// Blade sleeps in S0 Low Power Idle, and its standby exits never sent a resume message.
    /// It also fires for a plain screen timeout, which is why a wake only triggers a read,
    /// and writes only on measured drift.
    DisplayOn,
}

impl std::fmt::Display for WakeSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            WakeSource::Resume => "resume broadcast",
            WakeSource::DisplayOn => "display on after standby/off",
        })
    }
}

/// How long the display must have been off before "display on" counts as a wake. Short
/// enough to catch a lid-close standby, long enough to ignore a dim/undim.
#[cfg(target_os = "windows")]
pub const WAKE_DISPLAY_OFF_MIN_MS: u64 = 60_000;

/// 0 = none, 1 = [`WakeSource::Resume`], 2 = [`WakeSource::DisplayOn`]. A resume wins
/// over a display-on if both land before the loop looks.
#[cfg(target_os = "windows")]
static WAKE: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

/// `GetTickCount64` at the last display-off, or 0 while the display is on.
#[cfg(target_os = "windows")]
static DISPLAY_OFF_AT_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// The pending wake signal, if any, clearing it.
#[cfg(target_os = "windows")]
pub fn take_wake() -> Option<WakeSource> {
    match WAKE.swap(0, Ordering::Relaxed) {
        1 => Some(WakeSource::Resume),
        2 => Some(WakeSource::DisplayOn),
        _ => None,
    }
}

/// No OS wake notification wired up off Windows.
#[cfg(not(target_os = "windows"))]
pub fn take_wake() -> Option<WakeSource> {
    None
}

/// Set when Windows tells us the system has resumed from sleep.
///
/// This replaces a tick-gap heuristic: the loop ran once a second, and a gap over 30 s
/// was read as "we must have been suspended". That was wrong in both directions. The
/// tray runs at `IDLE_PRIORITY_CLASS` with EcoQoS throttling (see `efficiency_mode`),
/// so a busy machine can starve it far longer than the threshold while wide awake --
/// observed 2026-07-25 on the Blade: a **54.9 s** gap logged as "resume detected" with
/// no sleep involved, firing a spurious re-assert. In the other direction a short sleep
/// could go unnoticed. `PBT_APMRESUMESUSPEND` is the OS telling us directly, so it is
/// both precise and free.
/// Now it feeds [`WAKE`] together with the display-state signal.
#[cfg(target_os = "windows")]
fn signal_resume() {
    WAKE.store(1, Ordering::Relaxed);
}

/// Window procedure for the hidden message-only window that receives power
/// notifications. Updates DISPLAY_ON from GUID_CONSOLE_DISPLAY_STATE events and
/// RESUMED from system suspend/resume broadcasts.
#[cfg(target_os = "windows")]
unsafe extern "system" fn power_wnd_proc(
    hwnd: windows::Win32::Foundation::HWND,
    msg: u32,
    wparam: windows::Win32::Foundation::WPARAM,
    lparam: windows::Win32::Foundation::LPARAM,
) -> windows::Win32::Foundation::LRESULT {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        power_wnd_proc_inner(hwnd, msg, wparam, lparam)
    }))
    .unwrap_or(windows::Win32::Foundation::LRESULT(0))
}

#[cfg(target_os = "windows")]
unsafe fn power_wnd_proc_inner(
    hwnd: windows::Win32::Foundation::HWND,
    msg: u32,
    wparam: windows::Win32::Foundation::WPARAM,
    lparam: windows::Win32::Foundation::LPARAM,
) -> windows::Win32::Foundation::LRESULT {
    use windows::Win32::System::Power::POWERBROADCAST_SETTING;
    use windows::Win32::System::SystemInformation::GetTickCount64;
    use windows::Win32::System::SystemServices::GUID_CONSOLE_DISPLAY_STATE;
    use windows::Win32::UI::WindowsAndMessaging::{
        DefWindowProcW, PBT_APMPOWERSTATUSCHANGE, PBT_APMRESUMEAUTOMATIC, PBT_APMRESUMESUSPEND,
        PBT_APMSUSPEND, PBT_POWERSETTINGCHANGE, WM_POWERBROADCAST, WM_WTSSESSION_CHANGE,
        WTS_SESSION_LOCK, WTS_SESSION_UNLOCK,
    };

    if msg == windows::Win32::UI::WindowsAndMessaging::WM_HOTKEY {
        HOTKEY_PRESSED.store(true, Ordering::Relaxed);
        wake_main_loop();
        return windows::Win32::Foundation::LRESULT(0);
    }
    if msg == windows::Win32::UI::WindowsAndMessaging::WM_DISPLAYCHANGE {
        DISPLAY_CHANGED.store(true, Ordering::Relaxed);
        wake_main_loop();
        return windows::Win32::Foundation::LRESULT(0);
    }
    if msg == WM_WTSSESSION_CHANGE {
        match wparam.0 as u32 {
            WTS_SESSION_LOCK => {
                SESSION_LOCKED.store(true, Ordering::Relaxed);
                log::info!("session locked; pausing keyboard keep-alive");
            }
            WTS_SESSION_UNLOCK => {
                SESSION_LOCKED.store(false, Ordering::Relaxed);
                log::info!("session unlocked; resuming keyboard keep-alive");
                wake_main_loop();
            }
            _ => {}
        }
        return windows::Win32::Foundation::LRESULT(0);
    }
    if msg == WM_POWERBROADCAST {
        match wparam.0 as u32 {
            PBT_POWERSETTINGCHANGE => {
                if lparam.0 == 0 {
                    return windows::Win32::Foundation::LRESULT(1);
                }
                // SAFETY: for a non-null PBT_POWERSETTINGCHANGE message Windows guarantees
                // lparam points to a POWERBROADCAST_SETTING valid for this call; we check
                // DataLength before indexing Data[0].
                let setting = &*(lparam.0 as *const POWERBROADCAST_SETTING);
                if setting.PowerSetting == GUID_CONSOLE_DISPLAY_STATE && setting.DataLength >= 1 {
                    // Data[0]: 0 = off, 1 = on, 2 = dimmed. Treat dimmed as on.
                    let on = setting.Data[0] != 0;
                    let was_on = DISPLAY_ON.swap(on, Ordering::Relaxed);
                    let now = GetTickCount64();
                    if on {
                        SUSPENDED.store(false, Ordering::Relaxed);
                        let off_at = DISPLAY_OFF_AT_MS.swap(0, Ordering::Relaxed);
                        let off_ms = if off_at == 0 {
                            0
                        } else {
                            now.saturating_sub(off_at)
                        };
                        log::info!("console display state: on (off {} s)", off_ms / 1000);
                        if !was_on && off_ms >= WAKE_DISPLAY_OFF_MIN_MS {
                            // Don't downgrade a pending Resume.
                            let _ =
                                WAKE.compare_exchange(0, 2, Ordering::Relaxed, Ordering::Relaxed);
                            wake_main_loop();
                        }
                    } else {
                        if was_on {
                            DISPLAY_OFF_AT_MS.store(now.max(1), Ordering::Relaxed);
                        }
                        log::info!("console display state: off");
                    }
                }
                return windows::Win32::Foundation::LRESULT(1);
            }
            // Both arrive on wake: RESUMEAUTOMATIC always, RESUMESUSPEND additionally
            // when the resume was user-initiated. Treating either as the signal (and
            // latching a bool rather than counting) means the pair collapses into one
            // re-assert.
            PBT_APMRESUMEAUTOMATIC | PBT_APMRESUMESUSPEND => {
                SUSPENDED.store(false, Ordering::Relaxed);
                signal_resume();
                wake_main_loop();
                log::info!(
                    "system resume broadcast received ({})",
                    if wparam.0 as u32 == PBT_APMRESUMEAUTOMATIC {
                        "automatic"
                    } else {
                        "suspend"
                    }
                );
                return windows::Win32::Foundation::LRESULT(1);
            }
            PBT_APMSUSPEND => {
                SUSPENDED.store(true, Ordering::Relaxed);
                wake_main_loop();
                log::info!("system suspend broadcast received");
                return windows::Win32::Foundation::LRESULT(1);
            }
            PBT_APMPOWERSTATUSCHANGE => {
                POWER_STATUS_CHANGED.store(true, Ordering::Relaxed);
                wake_main_loop();
                return windows::Win32::Foundation::LRESULT(1);
            }
            other => log::info!("power broadcast {other:#x}"),
        }
    }
    DefWindowProcW(hwnd, msg, wparam, lparam)
}

/// Spawn a background thread that owns a hidden message-only window, registers
/// for console-display-state power notifications, and pumps messages. This is the
/// event-driven (zero-poll) source of truth for DISPLAY_ON. Errors are logged and
/// the thread exits, leaving DISPLAY_ON at its fail-open default of true.
#[cfg(target_os = "windows")]
pub fn spawn_display_state_monitor() {
    // SAFETY: a self-contained Win32 message-only-window setup on its own thread. The
    // window class name is 'static; the class/window outlive the message loop below;
    // power_wnd_proc is a valid extern "system" proc. The thread blocks in GetMessageW.
    std::thread::spawn(|| unsafe {
        use windows::core::w;
        use windows::Win32::Foundation::{HINSTANCE, HWND};
        use windows::Win32::System::LibraryLoader::GetModuleHandleW;
        use windows::Win32::System::Power::{
            RegisterPowerSettingNotification, RegisterSuspendResumeNotification,
        };
        use windows::Win32::System::RemoteDesktop::{
            WTSRegisterSessionNotification, NOTIFY_FOR_THIS_SESSION,
        };
        use windows::Win32::System::SystemServices::GUID_CONSOLE_DISPLAY_STATE;
        use windows::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DestroyWindow, DispatchMessageW, GetMessageW, RegisterClassW,
            TranslateMessage, DEVICE_NOTIFY_WINDOW_HANDLE, MSG, WINDOW_EX_STYLE, WINDOW_STYLE,
            WNDCLASSW,
        };

        let hinstance: HINSTANCE = match GetModuleHandleW(None) {
            Ok(h) => h.into(),
            Err(e) => {
                log::warn!("display monitor: GetModuleHandleW failed: {e:?}");
                return;
            }
        };
        let class_name = w!("razer_tray_power_window");
        let wc = WNDCLASSW {
            lpfnWndProc: Some(power_wnd_proc),
            hInstance: hinstance,
            lpszClassName: class_name,
            ..Default::default()
        };
        if RegisterClassW(&wc) == 0 {
            log::warn!("display monitor: RegisterClassW failed");
            return;
        }

        // Hidden unshown top-level window (HWND(0), never ShowWindow'd, so invisible and
        // never in Alt+Tab or taskbar). A message-only window (HWND_MESSAGE) does not
        // receive broadcast WM_POWERBROADCAST messages such as PBT_APMPOWERSTATUSCHANGE.
        let hwnd: HWND = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            class_name,
            w!("razer-tray power"),
            WINDOW_STYLE(0),
            0,
            0,
            0,
            0,
            HWND(0),
            None,
            hinstance,
            None,
        );
        if hwnd.0 == 0 {
            log::warn!("display monitor: CreateWindowExW returned null");
            return;
        }

        // Register targeted display-state and suspend/resume notifications explicitly as
        // well, so Modern Standby (S0ix) wakes and display transitions are delivered
        // reliably in addition to top-level WM_POWERBROADCAST (PBT_APMPOWERSTATUSCHANGE).
        let mut have_display = false;
        let mut have_resume = false;

        if let Err(e) = RegisterPowerSettingNotification(
            windows::Win32::Foundation::HANDLE(hwnd.0),
            &GUID_CONSOLE_DISPLAY_STATE,
            DEVICE_NOTIFY_WINDOW_HANDLE,
        ) {
            log::warn!("display monitor: RegisterPowerSettingNotification failed: {e:?}");
        } else {
            have_display = true;
        }

        if let Err(e) = RegisterSuspendResumeNotification(
            windows::Win32::Foundation::HANDLE(hwnd.0),
            DEVICE_NOTIFY_WINDOW_HANDLE,
        ) {
            log::warn!("display monitor: RegisterSuspendResumeNotification failed: {e:?}");
        } else {
            have_resume = true;
        }

        // The perf-cycle hotkey lives on this window too: RegisterHotKey delivers WM_HOTKEY
        // to the registering window, and this is the tray's only window with a message loop
        // of its own. Registered here, before the early return below, and independent of it.
        let mut have_hotkey = false;
        let spec = HOTKEY_SPEC
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        if let Some(spec) = spec {
            use windows::Win32::UI::Input::KeyboardAndMouse::{
                RegisterHotKey, HOT_KEY_MODIFIERS, MOD_NOREPEAT,
            };
            match parse_hotkey(&spec) {
                Some((mods, vk)) => {
                    match RegisterHotKey(hwnd, 1, HOT_KEY_MODIFIERS(mods) | MOD_NOREPEAT, vk) {
                        Ok(()) => {
                            have_hotkey = true;
                            log::info!("perf-cycle hotkey registered: {spec}");
                        }
                        // Most often: another program already owns that combination.
                        Err(e) => log::warn!("could not register hotkey {spec}: {e:?}"),
                    }
                }
                None => log::warn!(
                    "cycle_perf_hotkey {spec:?} not understood (e.g. \"Ctrl+Alt+P\"; a \
                     modifier is required)"
                ),
            }
        }

        let have_session =
            if let Err(e) = WTSRegisterSessionNotification(hwnd, NOTIFY_FOR_THIS_SESSION) {
                log::warn!("display monitor: WTSRegisterSessionNotification failed: {e:?}");
                false
            } else {
                true
            };

        // Independent capabilities: losing display-state should not cost us resume, and vice
        // versa. Only an empty window is worth abandoning.
        if !have_display && !have_resume && !have_hotkey && !have_session {
            log::warn!("display monitor: no power notifications registered, thread exiting");
            let _ = DestroyWindow(hwnd);
            return;
        }
        log::info!(
            "display-state monitor running (display-state: {}, suspend/resume: {}, session: {})",
            if have_display { "yes" } else { "NO" },
            if have_resume { "yes" } else { "NO" },
            if have_session { "yes" } else { "NO" }
        );

        let mut msg = MSG::default();
        // GetMessageW returns -1 on error, which `as_bool()` reads as true: a busy-spin.
        while GetMessageW(&mut msg, hwnd, 0, 0).0 > 0 {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    });
}

#[cfg(target_os = "windows")]
pub fn efficiency_mode() {
    // SAFETY: GetCurrentProcess returns a pseudo-handle valid for this call; the
    // throttling struct lives on the stack across the call and we pass its exact size.
    unsafe {
        let handle: HANDLE = GetCurrentProcess();

        let _ = SetPriorityClass(handle, IDLE_PRIORITY_CLASS);

        let power_throttling = PROCESS_POWER_THROTTLING_STATE {
            Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
            ControlMask: PROCESS_POWER_THROTTLING_EXECUTION_SPEED,
            StateMask: PROCESS_POWER_THROTTLING_EXECUTION_SPEED,
        };
        let _ = SetProcessInformation(
            handle,
            ProcessPowerThrottling,
            &power_throttling as *const _ as *mut _,
            std::mem::size_of::<PROCESS_POWER_THROTTLING_STATE>() as u32,
        );
    }
}

/// Razer processes whose presence means Synapse (or its service layer) is running and may
/// write the same EC settings. Matched case-insensitively against process names.
const SYNAPSE_PROCESSES: &[&str] = &[
    "Razer Synapse Service.exe",
    "Razer Synapse Service Process.exe",
    "Razer Synapse 3.exe",
    "RazerAppEngine.exe",
    "RazerCentralService.exe",
    "Razer Central.exe",
    "RzSynapse.exe",
];

/// A one-line warning if Synapse appears to be running, else `None`.
///
/// Warn only. The tray never stops another program: the peers that ship the same kind
/// of tool (G-Helper, Legion Toolkit) settled on the same line, because killing a vendor
/// service a user deliberately installed is worse than a tug-of-war they were told about.
pub fn detect_synapse() -> Option<String> {
    let mut sys = System::new();
    sys.refresh_processes_specifics(ProcessRefreshKind::new());
    let found: Vec<&str> = sys
        .processes()
        .values()
        .map(|p| p.name())
        .filter(|n| SYNAPSE_PROCESSES.iter().any(|s| s.eq_ignore_ascii_case(n)))
        .collect();
    (!found.is_empty()).then(|| {
        log::warn!(
            "Razer Synapse is running ({}); it may overwrite these settings. Enable \
             'Undo changes made by Synapse' or close Synapse.",
            found.join(", ")
        );
        "Razer Synapse is running (it may fight these settings)".to_string()
    })
}

// The three positions of the Settings "Power mode" slider, as overlay-scheme GUIDs.
#[cfg(target_os = "windows")]
const POWER_MODES: [(windows::core::GUID, &str); 3] = [
    (
        windows::core::GUID::from_u128(0x961cc777_2547_4f9d_8174_7d86181b8a7a),
        "Best power efficiency",
    ),
    (windows::core::GUID::zeroed(), "Balanced"),
    (
        windows::core::GUID::from_u128(0xded574b5_45a0_4f42_8737_46345c09c238),
        "Best performance",
    ),
];

/// Which Windows power mode a perf mode maps to (an index into `POWER_MODES`).
#[cfg(target_os = "windows")]
fn power_mode_for(perf: crate::state::PerfMode) -> usize {
    use crate::state::PerfMode;
    match perf {
        PerfMode::Battery | PerfMode::Silent => 0,
        PerfMode::Balanced => 1,
        PerfMode::Performance | PerfMode::Hyperboost | PerfMode::Custom(..) => 2,
    }
}

/// powrprof.dll's getter and setter for the power mode, resolved once; either is None if
/// this Windows lacks it. The DLL is loaded once and never freed, which keeps the
/// pointers valid (it used to be loaded again on every call, and every menu rebuild
/// calls the getter).
#[cfg(target_os = "windows")]
fn power_overlay_procs() -> (
    windows::Win32::Foundation::FARPROC,
    windows::Win32::Foundation::FARPROC,
) {
    use windows::core::{s, w};
    use windows::Win32::Foundation::FARPROC;
    use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
    static PROCS: std::sync::OnceLock<(FARPROC, FARPROC)> = std::sync::OnceLock::new();
    // SAFETY: powrprof.dll is a system DLL; looking up a missing symbol returns None.
    *PROCS.get_or_init(|| unsafe {
        match LoadLibraryW(w!("powrprof.dll")) {
            Ok(module) => (
                GetProcAddress(module, s!("PowerGetEffectiveOverlayScheme")),
                GetProcAddress(module, s!("PowerSetActiveOverlayScheme")),
            ),
            Err(_) => (None, None),
        }
    })
}

/// The power-mode GUID Windows reports as in effect, or None if it can't be read.
#[cfg(target_os = "windows")]
fn effective_power_mode_guid() -> Option<windows::core::GUID> {
    use windows::core::GUID;
    type GetEffective = unsafe extern "system" fn(*mut GUID) -> u32;
    let proc = power_overlay_procs().0?;
    // SAFETY: the symbol has the signature above, as used by the Settings app.
    unsafe {
        let get: GetEffective = std::mem::transmute(proc);
        let mut current = GUID::zeroed();
        (get(&mut current) == 0).then_some(current)
    }
}

/// The Windows power mode now in effect, as the Settings app names it.
#[cfg(target_os = "windows")]
pub fn windows_power_mode() -> Option<&'static str> {
    let current = effective_power_mode_guid()?;
    POWER_MODES
        .iter()
        .find(|(guid, _)| *guid == current)
        .map(|(_, name)| *name)
}

#[cfg(not(target_os = "windows"))]
pub fn windows_power_mode() -> Option<&'static str> {
    None
}

/// Set the Windows power mode (Settings > Power, "Power mode") to match a perf mode.
///
/// Uses `PowerSetActiveOverlayScheme` from powrprof.dll: the call the Settings slider
/// makes, and the one G-Helper and Legion Toolkit use. It is undocumented, so it is
/// resolved at runtime; a Windows without it reports an error instead of failing to load.
#[cfg(target_os = "windows")]
pub fn set_windows_power_mode(perf: crate::state::PerfMode) -> Result<()> {
    let (guid, label) = POWER_MODES[power_mode_for(perf)];
    set_power_overlay(guid, label)
}

/// Set the Windows power mode by its Settings name, as `windows_power_mode` reports it.
#[cfg(target_os = "windows")]
pub fn set_windows_power_mode_named(name: &str) -> Result<()> {
    let (guid, label) = *POWER_MODES
        .iter()
        .find(|(_, label)| *label == name)
        .ok_or_else(|| anyhow::anyhow!("unknown Windows power mode {name:?}"))?;
    set_power_overlay(guid, label)
}

#[cfg(target_os = "windows")]
fn set_power_overlay(guid: windows::core::GUID, label: &str) -> Result<()> {
    use windows::core::GUID;

    // Compared against what Windows says is in effect, not against what we last set:
    // Windows keeps the slider per power source, and the user can move it themselves.
    if effective_power_mode_guid() == Some(guid) {
        return Ok(());
    }
    // `PowerSetActiveOverlayScheme(GUID)` takes the GUID BY VALUE. Declaring it that way
    // lets the compiler apply the platform ABI (on x64 a 16-byte struct is passed via a
    // hidden pointer, which is why passing `&guid` also happened to work).
    type SetOverlay = unsafe extern "system" fn(GUID) -> u32;
    let proc = power_overlay_procs()
        .1
        .ok_or_else(|| anyhow::anyhow!("PowerSetActiveOverlayScheme not available"))?;
    // SAFETY: the symbol has the signature above, as used by the Settings app.
    let status = unsafe {
        let set: SetOverlay = std::mem::transmute(proc);
        set(guid)
    };
    anyhow::ensure!(status == 0, "PowerSetActiveOverlayScheme returned {status}");
    log::info!("Windows power mode -> {label}");
    Ok(())
}

#[cfg(not(target_os = "windows"))]
pub fn set_windows_power_mode(_perf: crate::state::PerfMode) -> Result<()> {
    Ok(())
}

/// The active power scheme's "maximum processor frequency" settings, for Action rules that
/// cap the CPU. See `librazer::cpu_cap`, which decides when to touch them.
pub struct PowerSettings;

/// The processor power settings subgroup (`SUB_PROCESSOR`).
#[cfg(target_os = "windows")]
const SUB_PROCESSOR: windows::core::GUID =
    windows::core::GUID::from_u128(0x54533251_82be_4824_96c1_47b60b740d00);
/// `PROCFREQMAX`, and `PROCFREQMAX1` for efficiency class 1.
#[cfg(target_os = "windows")]
const PROCFREQMAX: windows::core::GUID =
    windows::core::GUID::from_u128(0x75b0ae3f_bce0_45a7_8c89_c9611c25e100);
#[cfg(target_os = "windows")]
const PROCFREQMAX1: windows::core::GUID =
    windows::core::GUID::from_u128(0x75b0ae3f_bce0_45a7_8c89_c9611c25e101);

/// powrprof.dll's power scheme calls, resolved once like [`power_overlay_procs`]. The
/// first argument of each is a registry root, which is always null.
#[cfg(target_os = "windows")]
mod powrprof {
    use windows::core::GUID;
    pub type Root = *const std::ffi::c_void;
    pub type GetActive = unsafe extern "system" fn(Root, *mut *mut GUID) -> u32;
    pub type SetActive = unsafe extern "system" fn(Root, *const GUID) -> u32;
    pub type ReadAc =
        unsafe extern "system" fn(Root, *const GUID, *const GUID, *const GUID, *mut u32) -> u32;
    pub type WriteAc =
        unsafe extern "system" fn(Root, *const GUID, *const GUID, *const GUID, u32) -> u32;
}

#[cfg(target_os = "windows")]
struct SchemeProcs {
    get_active: powrprof::GetActive,
    set_active: powrprof::SetActive,
    read_ac: powrprof::ReadAc,
    write_ac: powrprof::WriteAc,
}

#[cfg(target_os = "windows")]
fn scheme_procs() -> Result<&'static SchemeProcs> {
    use std::mem::transmute;
    use windows::core::{s, w};
    use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
    static PROCS: std::sync::OnceLock<Option<SchemeProcs>> = std::sync::OnceLock::new();
    // SAFETY: each symbol has the documented signature its type declares.
    PROCS
        .get_or_init(|| unsafe {
            let module = LoadLibraryW(w!("powrprof.dll")).ok()?;
            let get_active: powrprof::GetActive =
                transmute(GetProcAddress(module, s!("PowerGetActiveScheme"))?);
            let set_active: powrprof::SetActive =
                transmute(GetProcAddress(module, s!("PowerSetActiveScheme"))?);
            let read_ac: powrprof::ReadAc =
                transmute(GetProcAddress(module, s!("PowerReadACValueIndex"))?);
            let write_ac: powrprof::WriteAc =
                transmute(GetProcAddress(module, s!("PowerWriteACValueIndex"))?);
            Some(SchemeProcs {
                get_active,
                set_active,
                read_ac,
                write_ac,
            })
        })
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("powrprof.dll power scheme calls not available"))
}

#[cfg(target_os = "windows")]
fn scheme_guid(scheme: &str) -> Result<windows::core::GUID> {
    librazer::cpu_cap::scheme_bits(scheme)
        .map(windows::core::GUID::from_u128)
        .ok_or_else(|| anyhow::anyhow!("bad power scheme {scheme:?}"))
}

#[cfg(target_os = "windows")]
fn read_ac_value(
    procs: &SchemeProcs,
    scheme: &windows::core::GUID,
    setting: &windows::core::GUID,
) -> Result<u32> {
    let mut value = 0;
    // SAFETY: every pointer is valid for the call.
    let status = unsafe {
        (procs.read_ac)(
            std::ptr::null(),
            scheme,
            &SUB_PROCESSOR,
            setting,
            &mut value,
        )
    };
    anyhow::ensure!(status == 0, "PowerReadACValueIndex returned {status}");
    Ok(value)
}

#[cfg(target_os = "windows")]
impl librazer::cpu_cap::PowerPlan for PowerSettings {
    fn active_scheme(&self) -> Result<String> {
        use windows::Win32::Foundation::{LocalFree, HLOCAL};
        let procs = scheme_procs()?;
        let mut guid: *mut windows::core::GUID = std::ptr::null_mut();
        // SAFETY: on success `guid` points to a GUID that LocalFree must release.
        unsafe {
            let status = (procs.get_active)(std::ptr::null(), &mut guid);
            anyhow::ensure!(
                status == 0 && !guid.is_null(),
                "PowerGetActiveScheme returned {status}"
            );
            let scheme = *guid;
            let _ = LocalFree(HLOCAL(guid as _));
            Ok(format!("{scheme:?}").to_lowercase())
        }
    }

    fn read(&self, scheme: &str) -> Result<librazer::cpu_cap::FreqMax> {
        let procs = scheme_procs()?;
        let guid = scheme_guid(scheme)?;
        Ok(librazer::cpu_cap::FreqMax {
            class0: read_ac_value(procs, &guid, &PROCFREQMAX)?,
            class1: read_ac_value(procs, &guid, &PROCFREQMAX1)?,
        })
    }

    fn write(&self, scheme: &str, values: librazer::cpu_cap::FreqMax) -> Result<()> {
        let procs = scheme_procs()?;
        let guid = scheme_guid(scheme)?;
        let root = std::ptr::null();
        // SAFETY: every pointer is valid for the call.
        let (first, second) = unsafe {
            (
                (procs.write_ac)(root, &guid, &SUB_PROCESSOR, &PROCFREQMAX, values.class0),
                (procs.write_ac)(root, &guid, &SUB_PROCESSOR, &PROCFREQMAX1, values.class1),
            )
        };
        // Both are attempted, and a half-done write still activates: a restore must get as
        // far as it can. A scheme that isn't active picks its values up when it next is.
        if scheme_guid(&self.active_scheme()?)? == guid {
            let power_mode = effective_power_mode_guid();
            // SAFETY: the pointer is valid for the call.
            let status = unsafe { (procs.set_active)(root, &guid) };
            anyhow::ensure!(status == 0, "PowerSetActiveScheme returned {status}");
            // Activating must not move the Settings slider, which the tray may be matching.
            // Log instead of failing the cap write if restoring the overlay fails.
            if let Some(mode) = power_mode {
                if let Err(e) = set_power_overlay(mode, "the mode it had") {
                    log::warn!("CPU cap: could not restore Windows power mode overlay: {e:?}");
                }
            }
        }
        anyhow::ensure!(
            first == 0 && second == 0,
            "PowerWriteACValueIndex returned {first} and {second}"
        );
        Ok(())
    }
}

#[cfg(not(target_os = "windows"))]
impl librazer::cpu_cap::PowerPlan for PowerSettings {
    fn active_scheme(&self) -> Result<String> {
        anyhow::bail!("the CPU cap needs Windows")
    }

    fn read(&self, _scheme: &str) -> Result<librazer::cpu_cap::FreqMax> {
        anyhow::bail!("the CPU cap needs Windows")
    }

    fn write(&self, _scheme: &str, _values: librazer::cpu_cap::FreqMax) -> Result<()> {
        anyhow::bail!("the CPU cap needs Windows")
    }
}

#[cfg(not(target_os = "windows"))]
pub fn set_windows_power_mode_named(_name: &str) -> Result<()> {
    Ok(())
}

#[cfg(windows)]
use librazer::display;

/// A validated, non-empty, NUL-terminated GDI device name from DisplayConfig.
#[cfg(target_os = "windows")]
#[derive(Eq)]
struct GdiDeviceName {
    raw: [u16; 32],
    text: String,
}

#[cfg(target_os = "windows")]
impl PartialEq for GdiDeviceName {
    fn eq(&self, other: &Self) -> bool {
        self.text.eq_ignore_ascii_case(&other.text)
    }
}

#[cfg(windows)]
impl GdiDeviceName {
    fn from_raw(raw: [u16; 32]) -> Option<Self> {
        let text = display::valid_gdi_device_name(&raw)?;
        Some(Self { raw, text })
    }

    fn as_pcwstr(&self) -> windows::core::PCWSTR {
        windows::core::PCWSTR(self.raw.as_ptr())
    }
}

#[cfg(target_os = "windows")]
impl std::fmt::Debug for GdiDeviceName {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.text)
    }
}

#[cfg(target_os = "windows")]
fn display_mode_summary(mode: &windows::Win32::Graphics::Gdi::DEVMODEW) -> display::DisplayMode {
    display::DisplayMode {
        width: mode.dmPelsWidth,
        height: mode.dmPelsHeight,
        bits_per_pel: mode.dmBitsPerPel,
        refresh_hz: mode.dmDisplayFrequency,
    }
}

#[cfg(target_os = "windows")]
struct WindowsDisplay;

#[cfg(target_os = "windows")]
impl display::DisplayBackend for WindowsDisplay {
    type Device = GdiDeviceName;
    type Mode = windows::Win32::Graphics::Gdi::DEVMODEW;

    fn active_paths(&self) -> Option<Vec<display::ActivePath>> {
        use windows::Win32::Devices::Display::{
            GetDisplayConfigBufferSizes, QueryDisplayConfig, DISPLAYCONFIG_MODE_INFO,
            DISPLAYCONFIG_OUTPUT_TECHNOLOGY_DISPLAYPORT_EMBEDDED,
            DISPLAYCONFIG_OUTPUT_TECHNOLOGY_INTERNAL, DISPLAYCONFIG_OUTPUT_TECHNOLOGY_LVDS,
            DISPLAYCONFIG_OUTPUT_TECHNOLOGY_UDI_EMBEDDED, DISPLAYCONFIG_PATH_INFO,
            QDC_ONLY_ACTIVE_PATHS,
        };
        use windows::Win32::Foundation::{ERROR_INSUFFICIENT_BUFFER, ERROR_SUCCESS};

        // A dock or unplug can change the counts between these two calls.
        for _ in 0..3 {
            let (mut n_paths, mut n_modes) = (0u32, 0u32);
            // SAFETY: two out-pointers to locals.
            if unsafe {
                GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut n_paths, &mut n_modes)
            } != ERROR_SUCCESS
            {
                return None;
            }
            let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); n_paths as usize];
            let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); n_modes as usize];
            // SAFETY: the arrays hold the counts passed with them; no topology id wanted.
            match unsafe {
                QueryDisplayConfig(
                    QDC_ONLY_ACTIVE_PATHS,
                    &mut n_paths,
                    paths.as_mut_ptr(),
                    &mut n_modes,
                    modes.as_mut_ptr(),
                    None,
                )
            } {
                ERROR_SUCCESS => {}
                ERROR_INSUFFICIENT_BUFFER => continue,
                _ => return None,
            }
            paths.truncate(n_paths as usize);
            return Some(
                paths
                    .into_iter()
                    .map(|p| {
                        let tech = p.targetInfo.outputTechnology;
                        let is_internal = tech == DISPLAYCONFIG_OUTPUT_TECHNOLOGY_INTERNAL
                            || tech == DISPLAYCONFIG_OUTPUT_TECHNOLOGY_LVDS
                            || tech == DISPLAYCONFIG_OUTPUT_TECHNOLOGY_DISPLAYPORT_EMBEDDED
                            || tech == DISPLAYCONFIG_OUTPUT_TECHNOLOGY_UDI_EMBEDDED;
                        display::ActivePath {
                            source: display::SourceId {
                                adapter_low: p.sourceInfo.adapterId.LowPart,
                                adapter_high: p.sourceInfo.adapterId.HighPart,
                                id: p.sourceInfo.id,
                            },
                            is_internal,
                        }
                    })
                    .collect(),
            );
        }
        None
    }

    fn source_device_name(&self, source: display::SourceId) -> Option<Self::Device> {
        use windows::Win32::Devices::Display::{
            DisplayConfigGetDeviceInfo, DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
            DISPLAYCONFIG_DEVICE_INFO_HEADER, DISPLAYCONFIG_SOURCE_DEVICE_NAME,
        };
        use windows::Win32::Foundation::LUID;

        let mut info = DISPLAYCONFIG_SOURCE_DEVICE_NAME {
            header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                r#type: DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
                size: std::mem::size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32,
                adapterId: LUID {
                    LowPart: source.adapter_low,
                    HighPart: source.adapter_high,
                },
                id: source.id,
            },
            ..Default::default()
        };
        // SAFETY: the header names its own struct's size and type.
        if unsafe { DisplayConfigGetDeviceInfo(&mut info.header) } != 0 {
            return None;
        }
        GdiDeviceName::from_raw(info.viewGdiDeviceName)
    }

    fn current_mode(&self, device: &Self::Device) -> Option<(display::DisplayMode, Self::Mode)> {
        use windows::Win32::Graphics::Gdi::{
            EnumDisplaySettingsW, DEVMODEW, ENUM_CURRENT_SETTINGS,
        };

        let mut mode = DEVMODEW {
            dmSize: std::mem::size_of::<DEVMODEW>() as u16,
            ..Default::default()
        };
        // SAFETY: `device` is a validated, non-empty, NUL-terminated GDI device name;
        // `mode` is a sized DEVMODEW that outlives the call.
        unsafe {
            EnumDisplaySettingsW(device.as_pcwstr(), ENUM_CURRENT_SETTINGS, &mut mode).as_bool()
        }
        .then(|| (display_mode_summary(&mode), mode))
    }

    fn enum_modes(&self, device: &Self::Device) -> Vec<display::DisplayMode> {
        use windows::Win32::Graphics::Gdi::{
            EnumDisplaySettingsW, DEVMODEW, ENUM_DISPLAY_SETTINGS_MODE,
        };

        let mut out = Vec::new();
        for i in 0.. {
            let mut mode = DEVMODEW {
                dmSize: std::mem::size_of::<DEVMODEW>() as u16,
                ..Default::default()
            };
            // SAFETY: `device` is a validated, non-empty, NUL-terminated GDI device name;
            // mode index `i` enumerates until the call returns FALSE.
            if !unsafe {
                EnumDisplaySettingsW(device.as_pcwstr(), ENUM_DISPLAY_SETTINGS_MODE(i), &mut mode)
            }
            .as_bool()
            {
                break;
            }
            out.push(display_mode_summary(&mode));
        }
        out
    }

    fn apply_refresh_rate(
        &mut self,
        device: &Self::Device,
        mut current: Self::Mode,
        hz: u32,
    ) -> Result<()> {
        use windows::Win32::Foundation::HWND;
        use windows::Win32::Graphics::Gdi::{
            ChangeDisplaySettingsExW, CDS_UPDATEREGISTRY, DISP_CHANGE_SUCCESSFUL,
            DM_DISPLAYFREQUENCY,
        };

        current.dmDisplayFrequency = hz;
        current.dmFields = DM_DISPLAYFREQUENCY;
        // SAFETY: `device` is a validated, non-empty, NUL-terminated GDI device name
        // for the unique, unshared internal panel; `current` is a DEVMODEW from
        // EnumDisplaySettingsW on that same device with only the frequency changed.
        let result = unsafe {
            ChangeDisplaySettingsExW(
                device.as_pcwstr(),
                Some(&current),
                HWND(0),
                CDS_UPDATEREGISTRY,
                None,
            )
        };
        if result != DISP_CHANGE_SUCCESSFUL {
            anyhow::bail!("ChangeDisplaySettingsExW({device:?}): {result:?}");
        }
        log::info!("display refresh rate ({device:?}) -> {hz} Hz");
        Ok(())
    }
}

/// Refresh rates the internal panel offers at its current resolution and bit depth, ascending.
/// Returns empty when no unique, unshared active internal panel is found (for example, external
/// only, clone mode, or a failed DisplayConfig query).
#[cfg(target_os = "windows")]
pub fn refresh_rates() -> Vec<u32> {
    display::refresh_rates_with(&WindowsDisplay)
}

#[cfg(not(target_os = "windows"))]
pub fn refresh_rates() -> Vec<u32> {
    Vec::new()
}

/// The modes Windows offers on the laptop's own panel (width, height, refresh rate), or
/// `None` when no active display is an internal one (lid closed with an external monitor,
/// or the query failed). The internal panel is the active path whose output technology
/// is internal, LVDS or embedded DisplayPort/UDI, whichever display is primary, including in clone
/// mode. The Mini-LED panel offers different modes in each native mode, so this says which
/// one Windows runs.
#[cfg(target_os = "windows")]
pub fn internal_panel_modes() -> Option<Vec<(u32, u32, u32)>> {
    display::internal_panel_modes_with(&WindowsDisplay)
}

#[cfg(not(target_os = "windows"))]
pub fn internal_panel_modes() -> Option<Vec<(u32, u32, u32)>> {
    None
}

/// Switch the unique, unshared internal panel to `hz` at its current resolution and bit depth.
/// A no-op when it is already there, so re-applying a profile doesn't flicker the screen.
/// Fails closed if the internal panel is missing, ambiguous, cloned/shared, or cannot be queried.
#[cfg(target_os = "windows")]
pub fn set_refresh_rate(hz: u32) -> Result<()> {
    display::set_refresh_rate_with(&mut WindowsDisplay, hz)
}

#[cfg(not(target_os = "windows"))]
pub fn set_refresh_rate(_hz: u32) -> Result<()> {
    Ok(())
}

/// Parse a hotkey like `"Ctrl+Alt+P"` into (modifier flags, virtual-key code).
/// Modifiers: Ctrl/Control, Alt, Shift, Win; key: A-Z, 0-9, F1-F24. Case-insensitive.
/// Built everywhere so its tests run on any host; only Windows registers the hotkey.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub fn parse_hotkey(spec: &str) -> Option<(u32, u32)> {
    const MOD_ALT: u32 = 0x1;
    const MOD_CONTROL: u32 = 0x2;
    const MOD_SHIFT: u32 = 0x4;
    const MOD_WIN: u32 = 0x8;
    let mut mods = 0;
    let mut key = None;
    for part in spec.split('+').map(str::trim) {
        match part.to_ascii_lowercase().as_str() {
            "ctrl" | "control" => mods |= MOD_CONTROL,
            "alt" => mods |= MOD_ALT,
            "shift" => mods |= MOD_SHIFT,
            "win" => mods |= MOD_WIN,
            k if key.is_none() => {
                let upper = k.to_ascii_uppercase();
                key = match upper.as_bytes() {
                    [c] if c.is_ascii_alphanumeric() => Some(*c as u32),
                    [b'F', rest @ ..] => std::str::from_utf8(rest)
                        .ok()
                        .and_then(|n| n.parse::<u32>().ok())
                        .filter(|n| (1..=24).contains(n))
                        .map(|n| 0x70 + n - 1),
                    _ => None,
                };
                key?;
            }
            _ => return None,
        }
    }
    // A bare key would steal it from every application.
    (mods != 0).then_some(())?;
    key.map(|k| (mods, k))
}

/// Set when the perf-cycle hotkey is pressed; consumed by the event loop.
static HOTKEY_PRESSED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Whether the perf-cycle hotkey was pressed since the last call.
pub fn take_hotkey() -> bool {
    HOTKEY_PRESSED.swap(false, std::sync::atomic::Ordering::Relaxed)
}

/// The hotkey spec handed to the power-notification thread, which owns the window that
/// receives WM_HOTKEY. Set before `spawn_display_state_monitor`.
#[cfg(target_os = "windows")]
static HOTKEY_SPEC: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

#[cfg(target_os = "windows")]
pub fn set_hotkey_spec(spec: Option<String>) {
    *HOTKEY_SPEC.lock().unwrap_or_else(|p| p.into_inner()) = spec;
}

#[cfg(test)]
mod tests {
    use super::{
        kmt_celsius, parse_gpu_telemetry, parse_hotkey, smi_allowed, watts_due, WATTS_EVERY,
    };

    #[cfg(windows)]
    #[test]
    fn display_broadcasts_coalesce_until_the_tray_handles_them() {
        use windows::Win32::UI::WindowsAndMessaging::WM_DISPLAYCHANGE;
        for _ in 0..2 {
            // SAFETY: this broadcast branch only sets the flag and wakes the loop.
            unsafe {
                super::power_wnd_proc(
                    Default::default(),
                    WM_DISPLAYCHANGE,
                    Default::default(),
                    Default::default(),
                );
            }
        }
        assert!(super::take_display_changed());
        assert!(!super::take_display_changed());
    }

    #[cfg(windows)]
    #[test]
    fn gdi_identity_ignores_case_and_bytes_after_the_terminator() {
        let name = |s: &str, padding| {
            let mut raw = [padding; 32];
            for (v, c) in raw.iter_mut().zip(s.encode_utf16().chain([0])) {
                *v = c;
            }
            super::GdiDeviceName::from_raw(raw).unwrap()
        };
        assert_eq!(name(r"\\.\DISPLAY1", 0), name(r"\\.\display1", 1));
        assert_ne!(name(r"\\.\DISPLAY1", 0), name(r"\\.\DISPLAY2", 0));
    }

    #[test]
    fn idle_telemetry_pauses_without_losing_thermal_protection() {
        use super::{telemetry_demand as demand, Demand::*};
        for guard in [false, true] {
            let background = if guard { Guard } else { Paused };
            assert_eq!(demand(true, false, Some(59_999), guard), Tooltip);
            assert_eq!(demand(true, false, Some(60_000), guard), background);
            assert_eq!(demand(false, false, Some(0), guard), background);
            assert_eq!(demand(true, true, Some(0), guard), background);
            assert_eq!(demand(true, false, None, guard), Tooltip);
            assert_eq!(demand(true, false, Some(0), guard), Tooltip);
        }
    }

    #[test]
    fn gpu_telemetry_parses_whole_and_decimal_temperatures() {
        assert_eq!(parse_gpu_telemetry("54, 28.33\n"), Some((54, Some(28.33))));
        // The 0x029F driver, 2026-10-21.
        assert_eq!(parse_gpu_telemetry("57.54, 36.76"), Some((58, Some(36.76))));
        assert_eq!(parse_gpu_telemetry("34.2, [N/A]"), Some((34, None)));
        assert_eq!(parse_gpu_telemetry("[N/A], 12.5"), None);
        assert_eq!(parse_gpu_telemetry(""), None);
        assert_eq!(parse_gpu_telemetry("-1, 3"), None);
    }

    #[test]
    fn d3dkmt_tenths_round_to_whole_degrees() {
        assert_eq!(kmt_celsius(473), Some(47));
        assert_eq!(kmt_celsius(475), Some(48));
        assert_eq!(kmt_celsius(0), None, "a driver that doesn't fill the field");
        assert_eq!(kmt_celsius(1500), None);
    }

    #[test]
    fn nvidia_smi_runs_for_power_only_when_due() {
        use std::time::Duration;
        // No D3DKMT reading: nvidia-smi is the temperature source, every round.
        assert!(watts_due(None, Some((Duration::from_secs(1), 50))));
        // First round, and after WATTS_EVERY.
        assert!(watts_due(Some(50), None));
        assert!(watts_due(Some(50), Some((WATTS_EVERY, 50))));
        // In between, only when the temperature moved by WATTS_TEMP_STEP.
        assert!(!watts_due(Some(52), Some((Duration::from_secs(5), 50))));
        assert!(watts_due(Some(53), Some((Duration::from_secs(5), 50))));
        assert!(watts_due(Some(47), Some((Duration::from_secs(5), 50))));
    }

    #[test]
    fn only_confirmed_d0_can_start_gpu_queries() {
        use super::gpu_power_asleep;
        assert_eq!(gpu_power_asleep(1), Some(false));
        assert_eq!(gpu_power_asleep(4), Some(true));
        for state in [0, 2, 3, 5, u32::MAX] {
            assert_eq!(gpu_power_asleep(state), None);
        }
    }

    #[test]
    fn a_driver_outage_throttles_retries_without_ending_telemetry() {
        use super::{SmiRetry, GPU_MAX_CONSECUTIVE_FAILURES};
        use std::time::{Duration, Instant};
        let now = Instant::now();
        let mut smi = SmiRetry::default();
        for _ in 0..GPU_MAX_CONSECUTIVE_FAILURES {
            assert!(smi.ready(now));
            smi.failed(now);
        }
        assert!(!smi.ready(now + Duration::from_secs(299)));
        let retry = now + Duration::from_secs(300);
        assert!(smi.ready(retry));
        smi.failed(retry);
        assert!(!smi.ready(retry + Duration::from_secs(299)));
        assert!(smi.ready(retry + Duration::from_secs(300)));
    }

    #[test]
    fn nvidia_smi_waits_for_a_gpu_that_stays_awake() {
        // Asleep, or awake for one poll only: a brief wake doesn't start a process.
        assert!(!smi_allowed(0));
        assert!(!smi_allowed(1));
        assert!(smi_allowed(2));
        assert!(smi_allowed(u32::MAX));
    }

    #[test]
    fn hotkeys_parse_and_bare_keys_are_refused() {
        assert_eq!(parse_hotkey("Ctrl+Alt+P"), Some((0x3, b'P' as u32)));
        assert_eq!(parse_hotkey("win + shift + f12"), Some((0xC, 0x7B)));
        assert_eq!(parse_hotkey("Ctrl+1"), Some((0x2, b'1' as u32)));
        assert_eq!(parse_hotkey("P"), None, "no modifier");
        assert_eq!(parse_hotkey("Ctrl+F25"), None);
        assert_eq!(parse_hotkey("Ctrl+Alt+P+Q"), None, "two keys");
        assert_eq!(parse_hotkey("Hyper+P"), None);
    }
}
