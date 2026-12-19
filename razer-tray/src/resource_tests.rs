//! Run in a separate test process so other tests cannot skew these deltas.
//! Exercises real native menu rebuilds and the parked telemetry worker, without
//! a system tray, installed configuration, Razer hardware or NVIDIA driver.
use crate::{config::ConfigFile, menu, platform, program::ProgramState, state::ConfigState};
use std::time::Duration;
use windows::Win32::{
    Foundation::FILETIME,
    System::{
        ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS_EX},
        Threading::{
            GetCurrentProcess, GetGuiResources, GetProcessHandleCount, GetProcessTimes,
            GR_GDIOBJECTS, GR_USEROBJECTS,
        },
    },
};

#[derive(Debug)]
struct Sample {
    private: usize,
    handles: u32,
    gui: u32,
    cpu: Duration,
}

fn sample() -> Sample {
    let ticks = |t: FILETIME| u64::from(t.dwHighDateTime) << 32 | u64::from(t.dwLowDateTime);
    let mut mem = PROCESS_MEMORY_COUNTERS_EX {
        cb: std::mem::size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32,
        ..Default::default()
    };
    let mut handles = 0;
    let [mut created, mut exited, mut kernel, mut user] = [FILETIME::default(); 4];
    // SAFETY: the pseudo-handle is valid for the current process. The EX
    // buffer starts with PROCESS_MEMORY_COUNTERS and cb gives its full size.
    unsafe {
        let process = GetCurrentProcess();
        GetProcessMemoryInfo(process, std::ptr::addr_of_mut!(mem).cast(), mem.cb).unwrap();
        GetProcessHandleCount(process, &mut handles).unwrap();
        GetProcessTimes(process, &mut created, &mut exited, &mut kernel, &mut user).unwrap();
        Sample {
            private: mem.PrivateUsage,
            handles,
            gui: GetGuiResources(process, GR_USEROBJECTS) + GetGuiResources(process, GR_GDIOBJECTS),
            cpu: Duration::from_nanos((ticks(kernel) + ticks(user)) * 100),
        }
    }
}

#[test]
#[ignore = "run alone in release mode, see ci.yml"]
fn tray_resource_budget() {
    let mut state = ProgramState::new(
        ConfigState::default(),
        ConfigFile::at(std::env::temp_dir().join("razer-budget-unused.toml")),
        Some(true),
        (2000, 5000),
    )
    .unwrap();
    state.pid = 0x029f;
    state.refresh_rates = vec![60, 120, 240];
    let _telemetry = platform::spawn_gpu_telemetry_monitor();
    let cycle = |s: &mut ProgramState| {
        s.select_editor(menu::EDIT_BATTERY, None);
        assert!(s.handle_event("saved-battery:kbd_color:0").is_some());
        s.select_editor(menu::DONE, None);
        assert!(s.handle_event("kbd_color:0").is_some());
        assert!(!s.menu_dirty);
    };
    for _ in 0..10 {
        cycle(&mut state);
    }
    let warm = sample();
    for _ in 0..100 {
        cycle(&mut state);
    }
    let after = sample();
    println!("warm {warm:?}, after 200 menu rebuilds {after:?}");
    assert!(after.gui <= warm.gui + 8, "native menu objects leaked");
    assert!(after.handles <= warm.handles + 8, "handles leaked");
    assert!(
        after.private <= warm.private + 2 * 1024 * 1024,
        "menu memory grew"
    );
    assert!(
        after.private <= 16 * 1024 * 1024,
        "excessive private memory"
    );
    // A busy loop on an otherwise sleeping worker should fail even on a VM.
    for _ in 0..6 {
        std::thread::sleep(Duration::from_secs(1));
        assert!(!state.tick_guards());
        assert!(!state.fan_guard_read_due(std::time::Instant::now()));
    }
    let cpu = sample().cpu - after.cpu;
    println!("six idle ticks used {cpu:?} CPU");
    assert!(cpu < Duration::from_millis(100), "idle worker is busy");
}
