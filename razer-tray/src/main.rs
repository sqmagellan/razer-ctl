#![windows_subsystem = "windows"]

#[cfg(windows)]
mod color_picker;
mod config;
mod diagnostics;
mod gpu_sleep;
mod menu;
mod platform;
mod program;
#[cfg(all(test, windows))]
mod resource_tests;
mod rule_checks;
mod rules;
mod rules_form;
mod rules_window;
mod state;

use anyhow::Result;

use librazer::cpu_cap;
use librazer::observe;
use librazer::types::LightsAlwaysOn;
use librazer::{command, device};

use tao::event_loop::{ControlFlow, EventLoopBuilder};
use tray_icon::{
    menu::{MenuEvent, MenuId},
    MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent,
};

use single_instance::SingleInstance;

use sysinfo::{ProcessExt, ProcessRefreshKind, SystemExt};

#[cfg(target_os = "windows")]
use std::sync::atomic::Ordering;

use program::{Pick, ProgramState};
use state::{ActionSession, DeviceState};

pub const PKG_NAME: &str = env!("CARGO_PKG_NAME");

/// `%LOCALAPPDATA%\razer-tray\razer-tray.log`. It used to live in `%TEMP%`, where Storage
/// Sense and disk-cleanup tools delete it, which is the worst place for the one file that
/// explains what the tray did.
pub fn get_logging_file_path() -> std::path::PathBuf {
    let base = std::env::var_os("LOCALAPPDATA")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    base.join(PKG_NAME).join(format!("{}.log", PKG_NAME))
}

fn init_logging_to_file() -> Result<()> {
    use log4rs::append::rolling_file::policy::compound::{
        roll::fixed_window::FixedWindowRoller, trigger::size::SizeTrigger, CompoundPolicy,
    };
    let path = get_logging_file_path();
    // 1 MiB x 4 files. The old policy deleted the whole 10 MiB log on rollover, so the
    // history that explains a problem vanished exactly when it got long.
    let pattern = path.with_extension("{}.log");
    let policy = CompoundPolicy::new(
        Box::new(SizeTrigger::new(1 << 20)),
        Box::new(FixedWindowRoller::builder().build(&pattern.to_string_lossy(), 3)?),
    );

    let logfile = log4rs::append::rolling_file::RollingFileAppender::builder()
        .encoder(Box::new(log4rs::encode::pattern::PatternEncoder::new(
            "{h({d(%Y-%m-%d %H:%M:%S)(local)} - {l}: {m}{n})}",
        )))
        .build(path, Box::new(policy))?;

    let config = log4rs::config::Config::builder()
        .appender(log4rs::config::Appender::builder().build("logfile", Box::new(logfile)))
        .build(
            log4rs::config::Root::builder()
                .appender("logfile")
                // Info covers every meaningful event (startup, device detect, menu actions,
                // enforce, profile switches, display state); Trace adds HID-level noise and
                // is only useful while debugging. Bounded to 4 MiB across the rotation.
                .build(log::LevelFilter::Info),
        )?;

    log4rs::init_config(config)?;
    Ok(())
}

/// Open the device, retrying for a while: the tray autostarts at login, which is exactly
/// when the HID stack is least likely to be ready.
fn detect_with_retry() -> Result<device::Device> {
    let mut delay = std::time::Duration::from_secs(1);
    for attempt in 1..=5 {
        match device::Device::detect() {
            Ok(d) => return Ok(d),
            Err(e) => log::warn!("device detect attempt {attempt} failed: {e:?}"),
        }
        std::thread::sleep(delay);
        delay = (delay * 2).min(std::time::Duration::from_secs(8));
    }
    device::Device::detect()
}

/// An input gap at least this long may have let the keyboard backlight fade, which can
/// drop a custom color. The EC fades after about 4 s idle; 3 s leaves margin for the
/// 1 s loop tick.
const KEYBOARD_FADE_MS: u32 = 3000;

/// How long after a power-source change to wait before adopting a reading as the new
/// source's profile. On `0x029F` (2026-10-14) the EC's own per-source keyboard brightness
/// switched 0.4 s after one unplug, took more than 5 s on another, and took at least 25 s
/// after a replug, so no fixed wait catches it every time. This covers the fast case.
const POWER_SETTLE: std::time::Duration = std::time::Duration::from_secs(5);

/// Backoff for resync attempts after a failed exchange: 2 s doubling to 60 s. The old
/// recovery slept 1 s at a time INSIDE the event-loop callback until it succeeded, so a
/// lasting failure froze the menu, hover and Quit.
fn resync_backoff(failures: u32) -> std::time::Duration {
    std::time::Duration::from_secs((2u64 << failures.min(5)).min(60))
}

fn main() -> Result<()> {
    #[cfg(target_os = "linux")]
    {
        // Initialize GTK for tray icon on Linux
        gtk::init().map_err(|_| anyhow::anyhow!("Failed to initialize GTK"))?;
    }

    // Logging first: every line before this point used to be lost, including the
    // "another instance is running" exit and any startup failure.
    if let Err(e) = init_logging_to_file() {
        eprintln!("razer-tray: could not open the log: {e:?}");
    }

    // `razer-tray --gpu-report <file>`: write the dGPU sleep report and exit. For remote
    // diagnosis (this is a GUI-subsystem exe, so it has no console to print to). Handled
    // before the single-instance check so it works while the tray is running.
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(String::as_str) == Some("--gpu-report") {
        let report = gpu_sleep::report(true);
        let text = format!("{}\n{report:#?}\n", gpu_sleep::format_report(&report));
        match args.get(2) {
            Some(path) => std::fs::write(path, text)?,
            None => anyhow::bail!("usage: razer-tray --gpu-report <file>"),
        }
        return Ok(());
    }

    // Single instance before any thread or subprocess is started.
    let instance = match SingleInstance::new("razer-tray") {
        Ok(i) => Some(i),
        Err(e) => {
            log::warn!("single-instance check unavailable ({e}); continuing");
            None
        }
    };
    if instance.as_ref().is_some_and(|i| !i.is_single()) {
        log::info!("Another instance is already running. Exiting.");
        return Ok(());
    }

    log::info!(
        "{0} starting {1} {2} {0}",
        "==".repeat(20),
        PKG_NAME,
        env!("CARGO_PKG_VERSION")
    );

    #[cfg(target_os = "windows")]
    platform::efficiency_mode();

    // Sample dGPU temp/power in the background for the tooltip. Fails open: no NVIDIA
    // tools or no dGPU means the tooltip simply omits those fields.
    #[cfg(target_os = "windows")]
    let mut telemetry = platform::spawn_gpu_telemetry_monitor();

    let mut device = match detect_with_retry() {
        Ok(d) => {
            log::info!(
                "detected device: {} (0x{:04X})",
                d.info().name,
                d.info().pid
            );
            d
        }
        Err(e) => {
            log::error!("{:?}", e);
            native_dialog::MessageDialog::new()
                .set_type(native_dialog::MessageType::Error)
                .set_text(format!("{:?}", e).as_str())
                .show_alert()?;
            return Err(e);
        }
    };

    // Device preparation BEFORE the profile is applied, and never fatal. It used to run
    // after init(), so an init failure skipped it, and on models with init sequences the
    // first apply and reconcile ran against an uninitialized device.
    for element in device.info().init_cmds {
        if let Err(e) = command::send_command(&device, *element, &[0, 0, 0, 0]) {
            log::warn!("init command {element:#06x} failed: {e:?}");
        }
    }
    // Ensure the keyboard is in Normal (hardware) device mode, never Razer "driver mode".
    // The 0x0004 command's Enable value (0x03) is driver mode, which hands key handling to
    // a host driver and disables the EC's native Fn media keys (brightness/volume/kbd
    // backlight). A previous build used it for "always-on"; we never enter it -- always-on
    // is a Normal-mode keep-alive (see the keep-alive block in the event loop below).
    if let Err(e) = command::set_lights_always_on(&device, LightsAlwaysOn::Disable) {
        log::warn!("could not force Normal device mode: {:?}", e);
    }

    // Left-click is OURS: it cycles the perf mode (see the tray-event handler below).
    // The menu belongs to right-click.
    //
    // `menu_on_left_click` defaults to TRUE, and it must be turned off explicitly. Under
    // tray-icon 0.11.3 the Windows backend showed the menu only on WM_RBUTTONUP and ignored
    // this flag, so left-click did nothing but cycle. 0.19 honors it, which made a single
    // left-click do BOTH: the menu opens on WM_LBUTTONDOWN while our cycle runs on
    // WM_LBUTTONUP, so the mode changed *behind* the popup and you couldn't see it until you
    // moved the mouse away and the menu dismissed.
    let mut tray_icon = TrayIconBuilder::new()
        .with_menu_on_left_click(false)
        .build()?;

    let mut config_file = config::ConfigFile::open()?;
    log::info!("loading config file {}", config_file.path().display());
    let first_run = !config_file.exists();
    let mut config = config_file.load();
    // A file that exists but can't be read yet (an editor or antivirus holding it at
    // login) must not be replaced by defaults on the device either: wait a little for it.
    // One that was read and doesn't parse won't parse in a second either.
    for _ in 0..10 {
        if !config_file.is_blocked() || config_file.corrupt().is_some() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_secs(1));
        config = config_file.load();
    }

    let event_loop = EventLoopBuilder::new().build();

    // Start the display-state monitor (event-driven; gates always-on backlight, signals
    // wakes/session lock/power status, and owns the perf-cycle hotkey, which is why it
    // waits for the config). Give it a wakeup handle for the tao loop so hotkeys and
    // power events act immediately instead of waiting for the 1 s tick.
    #[cfg(target_os = "windows")]
    {
        let wake_proxy = std::sync::Mutex::new(event_loop.create_proxy());
        platform::set_main_loop_wake(move || {
            if let Ok(p) = wake_proxy.lock() {
                let _ = p.send_event(());
            }
        });
        platform::set_hotkey_spec(config.cycle_perf_hotkey.clone());
        platform::spawn_display_state_monitor();
    }

    // A config that doesn't parse is not applied, so the laptop keeps whatever it had. Say
    // so where it's seen: the menu says it too, but nobody opens the menu to find out that
    // nothing is wrong. Off the main thread, so the tray comes up behind the dialog.
    if let Some(error) = config_file.corrupt() {
        let backup = if config_file.is_blocked() {
            "A backup could not be saved. Your file is still in place."
        } else {
            "A backup was saved beside the original file."
        };
        let text = format!(
            "Could not load settings from {}\n\n{error}\n\n{backup}\n\n\
             Fix the file or choose Reset settings to defaults in the tray menu. \
             Until then, menu changes apply temporarily and won't be saved.",
            config_file.path().display()
        );
        std::thread::spawn(move || {
            let _ = native_dialog::MessageDialog::new()
                .set_type(native_dialog::MessageType::Warning)
                .set_title("razer-tray")
                .set_text(&text)
                .show_alert();
        });
    }

    let mut state = ProgramState::new(
        config,
        config_file,
        platform::power_source(),
        device.info().fan_rpm_range, // per-chassis fan bounds, from the descriptor
    )?;
    log::info!("config mode at startup: {:?}", state.mode());
    state.warning = platform::detect_synapse();
    state.refresh_rates = platform::refresh_rates();
    state.pid = device.info().pid;
    // Read only. The panel mode is never written at startup.
    state.detect_panel(&device);
    // Before the first sync, so a USB-C charger's clamp is in the first write rather than
    // a Performance write followed by a Balanced one.
    state.expect_charger_read();
    if state.charger_read_due(std::time::Instant::now()) {
        state.read_charger(&device, None);
    }
    state.rebuild_menu(Some(&tray_icon));
    if first_run {
        // confy used to create the file on first run; people look for it to add Actions.
        if let Err(e) = state.persist() {
            log::warn!("could not create the config file: {e:?}");
        }
    }

    // First contact. A failure here no longer ends the process: the tray comes up showing
    // the saved profile and the event loop keeps retrying with backoff. A single HID error
    // at login used to exit the tray with nothing in the log.
    let mut sync_failures: u32 = 0;
    let mut next_sync_at = std::time::Instant::now();
    match state.sync(&mut tray_icon, &device) {
        Ok(()) => {}
        Err(e) => {
            log::error!("startup sync failed, will retry: {e:?}");
            state.needs_sync = true;
            state.sync_apply = true;
            sync_failures = 1;
            next_sync_at = std::time::Instant::now() + resync_backoff(0);
            state.refresh_ui(&tray_icon);
        }
    }

    #[cfg(windows)]
    let mut color_picker: Option<color_picker::Picker> = None;
    let menu_channel = MenuEvent::receiver();
    let tray_channel = TrayIconEvent::receiver();

    // "Manage rules...": the window runs on its own thread, sends new rule lists here and
    // reads the tray's rules back from `rules_shared` (see rules_window.rs).
    let rules_shared = std::sync::Arc::new(std::sync::Mutex::new(rules_window::Shared::default()));
    let (rules_tx, rules_rx) = std::sync::mpsc::channel::<rules_window::Change>();
    let rules_link = {
        let proxy = std::sync::Mutex::new(event_loop.create_proxy());
        rules_window::Link {
            shared: rules_shared.clone(),
            changes: rules_tx,
            wake: std::sync::Arc::new(move || {
                if let Ok(p) = proxy.lock() {
                    let _ = p.send_event(());
                }
            }),
        }
    };

    let mut last_device_state_check_timestamp = std::time::Instant::now();
    // The last-input tick recorded at the previous Mirror poll. We only re-poll when
    // this changes (new input), so polling follows your activity and stops when you
    // stop touching the machine. None = not yet polled / non-Windows (always refresh).
    let mut last_polled_input_tick: Option<u32> = None;
    // Throttles the always-on keep-alive: while "keyboard always-on" is enabled and the
    // display is on, we touch the device every few seconds to re-brighten the backlight
    // (the EC fades it after ~4s idle). This records the last keep-alive tick.
    #[cfg(target_os = "windows")]
    let mut last_keepalive_timestamp = std::time::Instant::now();
    // The input tick seen on the previous loop pass, to spot input after an idle spell.
    let mut last_seen_input_tick: Option<u32> = platform::last_input_tick();
    // Throttles the on-hover Mirror refresh (tray-icon Enter/Move events fire rapidly).
    let mut last_hover_refresh = std::time::Instant::now();

    // "Actions" (app-triggered profiles). We scan the process list on a slow cadence
    // (only when rules exist) and act on *transitions* -- apply on launch, revert on
    // exit. The running session lives in `state.action`. A persistent System avoids
    // re-enumerating everything each scan.
    let mut last_app_scan_timestamp = std::time::Instant::now();
    let mut app_scan_sys = sysinfo::System::new();
    let mut last_config_check = std::time::Instant::now();
    let mut last_synapse_check = std::time::Instant::now();

    // Wake reconciles pending: (when, why). A wake schedules a read at +3 s and a second at
    // +15 s -- the second catches an EC that settles late (the G-Helper #5682 lesson: one
    // re-apply at the instant of resume can lose to the firmware's own post-wake writes).
    let mut wake_checks: Vec<(std::time::Instant, String, platform::WakeSource)> = Vec::new();
    // Read-backs after an app rule starts or ends (see rule_checks.rs).
    let mut rule_checks = rule_checks::RuleChecks::default();
    let mut next_tick = std::time::Instant::now();
    let mut rules_dirty = true;
    let mut last_published_running: Option<usize> = None;
    let mut last_published_idle: Option<librazer::state::PerfMode> = None;

    event_loop.run(move |event, _, control_flow| {
        // Quit: a cap left on here would outlive the tray until its next start.
        if matches!(event, tao::event::Event::LoopDestroyed) {
            state.release_cpu_cap();
            return;
        }
        if !matches!(event, tao::event::Event::MainEventsCleared) {
            return;
        }
        let now = std::time::Instant::now();
        let tick_due = now >= next_tick;
        if tick_due {
            next_tick = now + std::time::Duration::from_secs(1);
        }
        *control_flow = ControlFlow::WaitUntil(next_tick);

        if platform::take_suspended() {
            wake_checks.clear();
        }
        let power_event = platform::take_power_status_changed();
        if power_event {
            state.request_charger_read(now + POWER_SETTLE);
        }
        // Schedule wake checks immediately upon taking the wake flag (before any fallible
        // click/menu HID exchange can return early and drop the consumed wake).
        let wake_source = platform::take_wake();
        // Consume both flags even if a wake and a display change arrive together.
        let display_changed = platform::take_display_changed();
        if let Some(source) = wake_source {
            let dominated = source == platform::WakeSource::DisplayOn
                && wake_checks
                    .iter()
                    .any(|(_, _, s)| *s == platform::WakeSource::Resume);
            if dominated {
                log::info!("wake detected ({source}); keeping pending Resume checks");
            } else {
                log::info!("wake detected ({source}); reconciling at +3 s and +15 s");
                if source == platform::WakeSource::Resume {
                    wake_checks.clear();
                } else {
                    wake_checks.retain(|(_, _, s)| *s != source);
                }
                wake_checks.push((
                    now + std::time::Duration::from_secs(3),
                    format!("wake ({source})"),
                    source,
                ));
                wake_checks.push((
                    now + std::time::Duration::from_secs(15),
                    format!("wake +15s ({source})"),
                    source,
                ));
            }
            // An external display may have come or gone with the wake, and Synapse may
            // have been started or closed.
            state.refresh_rates = platform::refresh_rates();
            state.warning = platform::detect_synapse();
            last_synapse_check = now;
            state.rebuild_menu(Some(&tray_icon));
        } else if display_changed {
            // Docking, changing resolution or switching between Extend and Duplicate
            // can invalidate the menu without a wake. Never reapply a profile here.
            state.update_refresh_rates(platform::refresh_rates(), Some(&tray_icon));
        }
        let mut did_user_action = false;

        if let Err(e) = (|| -> Result<()> {
            // Drain, for the same reason as the tray channel below: one event per ~1s tick
            // makes a queued selection wait behind everything ahead of it. Menu events are
            // distinct user choices, so each is handled rather than coalesced.
            while let Ok(event) = menu_channel.try_recv() {
                did_user_action = true;
                log::info!("Menu Event {:?}", event.id);
                // A hand edit first, so a toggle below lands on top of it.
                if state.reload_config_if_changed(&tray_icon) {
                    rules_dirty = true;
                    last_app_scan_timestamp = now - std::time::Duration::from_secs(10);
                }
                if state.select_editor(event.id.as_ref(), Some(&tray_icon)) {
                    continue;
                }
                #[cfg(windows)]
                if event
                    .id
                    .as_ref()
                    .strip_prefix(menu::edit_prefix(state.edit_profile))
                    == Some(color_picker::MENU_ID)
                {
                    if color_picker.is_none() && librazer::keyboard::supports_static(state.pid) {
                        color_picker = Some(color_picker::Picker::open(
                            (state.ac_power, state.edit_profile),
                            state.menu_base(),
                        ));
                    }
                    continue;
                }
                if event.id.as_ref() == diagnostics::SAVE {
                    diagnostics::open(state.pid);
                    continue;
                }
                if event.id == MenuId("dgpu_terminate_proc".to_string()) {
                    std::thread::spawn(|| {
                        if let Err(e) = platform::gpu_taskkill() {
                            log::warn!("dGPU taskkill failed: {e:?}");
                            let _ = platform::gpu_message(&e.to_string());
                        }
                    });
                } else if rules::is_toggle_id(event.id.as_ref()) {
                    state.toggle_rule(event.id.as_ref(), &tray_icon);
                    rules_dirty = true;
                    // Start or end the rule now, not at the next 5 s scan.
                    last_app_scan_timestamp = now - std::time::Duration::from_secs(10);
                } else if event.id == MenuId(rules::EDIT_ID.to_string()) {
                    state.open_rules_editor();
                } else if event.id == MenuId(rules_window::OPEN_ID.to_string()) {
                    if let Ok(mut shared) = rules_shared.lock() {
                        shared.publish(
                            &state.app_profiles,
                            state.action.map(|a| a.rule),
                            state.saved_profile().perf_mode,
                            state.fan_rpm_range.1,
                        );
                        rules_dirty = false;
                        last_published_running = state.action.map(|a| a.rule);
                        last_published_idle = Some(state.saved_profile().perf_mode);
                    }
                    rules_window::open(rules_link.clone());
                } else if event.id == MenuId("reset_config".to_string()) {
                    state.reset_config(Some(&tray_icon));
                    rules_dirty = true;
                    // The profiles are unset now: take the next reading through the resync
                    // probe, which adopts it and writes nothing.
                    if !state.needs_sync {
                        state.needs_sync = true;
                        next_sync_at = now;
                    }
                } else if let Some(mode) = menu::panel_from_id(event.id.as_ref()) {
                    // The firmware's panel mode: written only here, on the user's pick, and
                    // confirmed by a read-back before a restart is offered (No by default).
                    match state.select_panel_mode(&device, mode, &tray_icon) {
                        Ok(true) => {
                            let text = format!(
                                "Panel mode set to {mode}.\n\nTakes effect after a restart. \
                                 Restart now?"
                            );
                            std::thread::spawn(move || platform::offer_restart(&text));
                        }
                        Ok(false) => {}
                        Err(e) => {
                            // select_panel_mode re-read the firmware: say what it holds now.
                            let now = state.panel.map(|p| p.selected);
                            let text = if now == Some(mode) {
                                format!(
                                    "The panel mode reads {mode} now, but the write was not \
                                     confirmed at the time:\n{e:#}\n\nCheck the BIOS Max \
                                     Refresh Rate Mode before restarting."
                                )
                            } else {
                                format!(
                                    "The panel mode may not have changed (it reads {}):\n{e:#}",
                                    now.map_or("unknown".to_string(), |m| m.to_string())
                                )
                            };
                            std::thread::spawn(move || {
                                let _ = native_dialog::MessageDialog::new()
                                    .set_type(native_dialog::MessageType::Warning)
                                    .set_title("razer-tray")
                                    .set_text(&text)
                                    .show_alert();
                            });
                        }
                    }
                } else if event.id == MenuId("dgpu_sleep_check".to_string()) {
                    // Its own thread: the dialog is modal and would stall the tray loop.
                    std::thread::spawn(|| {
                        let report = gpu_sleep::report(false);
                        log::info!("dGPU sleep check: {report:?}");
                        let _ = native_dialog::MessageDialog::new()
                            .set_type(native_dialog::MessageType::Info)
                            .set_title("What's keeping the GPU awake")
                            .set_text(&gpu_sleep::format_report(&report))
                            .show_alert();
                    });
                } else if event.id == MenuId("toggle_enforce".to_string()) {
                    state.enforce = !state.enforce;
                    if let Err(e) = state.persist() {
                        log::warn!("Failed to persist enforce flag: {:?}", e);
                    }
                    // Rebuild the menu so the checkmark reflects the new state.
                    state.rebuild_menu(Some(&tray_icon));
                    log::info!("enforce toggled to {}", state.enforce);
                } else if event.id == MenuId("toggle_power_mode".to_string()) {
                    let follow = !state.match_power_mode;
                    state.match_power_mode = follow;
                    if let Err(e) = state.persist() {
                        log::warn!("Failed to persist power-mode flag: {:?}", e);
                    }
                    state.sync_windows_power_mode(state.device_state.perf_mode);
                    state.rebuild_menu(Some(&tray_icon));
                    log::info!("Windows power mode follows perf mode: {follow}");
                } else if event.id == MenuId("toggle_battery_bar".to_string()) {
                    state.battery_bar = !state.battery_bar;
                    if let Err(e) = state.persist() {
                        log::warn!("Failed to persist battery-bar flag: {:?}", e);
                    }
                    state.rebuild_menu(Some(&tray_icon));
                    if !state.needs_sync {
                        state.paint_keyboard(&device, false);
                    }
                    log::info!("keyboard battery bar toggled to {}", state.battery_bar);
                } else if event.id == MenuId("toggle_autostart".to_string()) {
                    #[cfg(target_os = "windows")]
                    {
                        if let Err(e) = platform::set_autostart(!platform::autostart_enabled()) {
                            log::warn!("Failed to toggle autostart: {:?}", e);
                        }
                        // Rebuild the menu so the checkmark reflects the new state.
                        state.rebuild_menu(Some(&tray_icon));
                    }
                } else if let Some(new_device_state) = state.handle_event(event.id.as_ref()) {
                    log::info!("new_device_state 1 {:?}", new_device_state);
                    state.update(&mut tray_icon, new_device_state, Pick::Menu, &device)?;
                } else {
                    // Predefined items (About, Quit) and stale ids from a menu that was
                    // rebuilt while open. Not an error: it used to trigger a full re-init.
                    log::debug!("no handler for menu event {:?}", event.id);
                }
            }

            // Tray-icon events. Left-click cycles the perf mode; hover (Enter/Move)
            // refreshes the displayed state on demand -- this is what replaced the old
            // global keyboard hook: we read exactly when you look at the tray. A hover
            // means you're actively on the machine, so the backlight is already awake and
            // the read can't cause a visible pulse.
            //
            // DRAIN the channel, don't take one event per pass. `Move` fires rapidly while
            // the cursor sits over the icon and the channel is unbounded, so a single event
            // per ~1s tick meant a click was processed only after every Move that preceded
            // it: moving onto the icon queues a hundred-plus Moves, which delayed the mode
            // switch by minutes and read as a broken click. Throttling the hover work did
            // not help -- a skipped event still consumed its entire tick.
            //
            // Draining also coalesces: however many hover events arrived, they collapse into
            // at most one refresh, and a click supersedes them (its update() re-renders the
            // icon and tooltip anyway).
            // The perf-cycle hotkey acts exactly like a left-click.
            let mut clicked = platform::take_hotkey();
            let mut hovered = false;
            while let Ok(event) = tray_channel.try_recv() {
                match event {
                    TrayIconEvent::Click {
                        button: MouseButton::Left,
                        button_state: MouseButtonState::Up,
                        ..
                    } => clicked = true,
                    TrayIconEvent::Enter { .. } | TrayIconEvent::Move { .. } => hovered = true,
                    _ => {}
                }
            }
            if clicked {
                did_user_action = true;
            }

            // A rule list from the rules window, made from the rules the tray has now: save
            // it and scan at once. One made from an older list (a tray toggle or a hand edit
            // landed since) is dropped; the window shows the newer list within a second.
            // Publish any pending tray/disk rule change BEFORE comparing `based_on` against
            // `shared.generation`, so a queued dialog edit can never overwrite a newer edit.
            while let Ok(change) = rules_rx.try_recv() {
                did_user_action = true;
                if state.reload_config_if_changed(&tray_icon) {
                    rules_dirty = true;
                    last_app_scan_timestamp = now - std::time::Duration::from_secs(10);
                }
                let Ok(mut shared) = rules_shared.lock() else {
                    break;
                };
                if rules_dirty {
                    shared.publish(
                        &state.app_profiles,
                        state.action.map(|a| a.rule),
                        state.saved_profile().perf_mode,
                        state.fan_rpm_range.1,
                    );
                    rules_dirty = false;
                    last_published_running = state.action.map(|a| a.rule);
                    last_published_idle = Some(state.saved_profile().perf_mode);
                }
                if change.based_on == shared.generation {
                    state.replace_rules(change.rules, &tray_icon);
                    shared.publish(
                        &state.app_profiles,
                        state.action.map(|a| a.rule),
                        state.saved_profile().perf_mode,
                        state.fan_rpm_range.1,
                    );
                    rules_dirty = false;
                    last_published_running = state.action.map(|a| a.rule);
                    last_published_idle = Some(state.saved_profile().perf_mode);
                    last_app_scan_timestamp = now - std::time::Duration::from_secs(10);
                } else {
                    log::info!("rules window: a change made from an older rule list; dropped");
                }
            }

            // While a resync is pending, the resync below is the only thing that talks to
            // the device. With a stale handle every exchange costs ~2 s of retries, and
            // polling through that froze the menu and Quit for a minute a tick.
            if clicked {
                let new_device_state = state.get_next_perf_mode();
                log::info!("left-click: cycling perf mode to {:?}", new_device_state);
                state.update(&mut tray_icon, new_device_state, Pick::Cycle, &device)?;
            } else if !state.needs_sync
                && hovered
                && now > last_hover_refresh + std::time::Duration::from_millis(500)
            {
                last_hover_refresh = now;
                if let Ok(observed) = DeviceState::read(&device) {
                    state.track_unsupported(&device, Some(&tray_icon));
                    state.observe(observed, Some(&tray_icon));
                }
                state.refresh_fan(&device);
                state.refresh_ui(&tray_icon);
            }

            // A closed color picker wakes the loop so its pick applies without the tick.
            #[cfg(windows)]
            let picker_done = color_picker.as_ref().is_some_and(|d| d.finished());
            #[cfg(not(windows))]
            let picker_done = false;
            if !tick_due
                && !power_event
                && wake_source.is_none()
                && !did_user_action
                && !picker_done
            {
                return Ok(());
            }

            // Retry a failed exchange without blocking the loop. After a few failures the
            // handle itself may be stale (the device re-enumerated across a resume), so reopen.
            if state.needs_sync && now >= next_sync_at {
                // Not for a mode the EC acknowledged and ignored: that handle works.
                if sync_failures >= 3 && !state.perf_retry.pending {
                    match device::Device::detect() {
                        Ok(d) if d.info().pid != state.pid => {
                            // A new PID may need different fan bounds, init and lighting.
                            log::warn!(
                                "ignoring a different device during recovery ({:#06x})",
                                d.info().pid
                            );
                        }
                        Ok(d) => {
                            // A re-enumerated device may have reset: re-apply intent, not just
                            // probe, and replay its init sequence first.
                            log::info!("reopened the device");
                            device = d;
                            for element in device.info().init_cmds {
                                let _ = command::send_command(&device, *element, &[0, 0, 0, 0]);
                            }
                            state.sync_apply = true;
                        }
                        Err(e) => log::warn!("device reopen failed: {e:?}"),
                    }
                }
                match state.sync(&mut tray_icon, &device) {
                    Ok(()) => {
                        log::info!("resync succeeded after {sync_failures} failure(s)");
                        sync_failures = 0;
                    }
                    Err(e) => {
                        log::warn!("resync failed: {e:?}");
                        next_sync_at = now + resync_backoff(sync_failures);
                        sync_failures += 1;
                    }
                }
            }
            let io_ok = !state.needs_sync;

            // Power source. An Action session moves its picks to the new source's profile;
            // an app scan is forced so a rule restricted to the other source retires now
            // rather than up to 5 s later. When Windows can't say, the last known source
            // stands (AC before the first answer).
            let polled = platform::power_source();
            let became_known = polled.is_some() && !state.power_known;
            if became_known {
                state.power_known = true;
                state.menu_dirty = true;
            }
            let ac_now = polled.unwrap_or(state.ac_power);
            let source_changed = ac_now != state.ac_power;
            if source_changed {
                log::info!("power source: {}", if ac_now { "AC" } else { "battery" });
                let (old_base, new_base) = if ac_now {
                    (state.battery_state, state.ac_state)
                } else {
                    (state.ac_state, state.battery_state)
                };
                if let Some(session) = &mut state.action {
                    if let Some(rule) = state.app_profiles.get(session.rule) {
                        session.power_changed(rule, &old_base, &new_base, state.fan_rpm_range);
                    }
                }
                state.ac_power = ac_now;
                state.adopt_not_before = Some(now + POWER_SETTLE);
                // The old charger reading says nothing about the new source; read it again
                // once the EC has settled (no clamp until then).
                state.charger_power_changed(now + POWER_SETTLE);
                // The header names the profile picks go to.
                state.rebuild_menu(Some(&tray_icon));
                last_app_scan_timestamp = now - std::time::Duration::from_secs(10);
                // Windows keeps the power-mode slider per power source, so the new source's
                // slider needs setting (or putting back) even when the perf mode doesn't
                // change. Not from a profile that isn't applied: an adoption sets it.
                if state.mode().writes_config() {
                    state.sync_windows_power_mode(state.target().perf_mode);
                }
            }
            // First seen on a source whose profile was never set (or the source just became
            // known): read it now through the resync probe, which adopts the reading and
            // writes nothing, and retries with the usual backoff if the read fails.
            if (source_changed || became_known)
                && matches!(state.mode(), observe::Mode::Adopt { .. })
                && !state.needs_sync
            {
                state.needs_sync = true;
                // After a change, read once the EC has finished switching its own per-source
                // settings; see `adopt_not_before`.
                next_sync_at = if source_changed {
                    now + POWER_SETTLE
                } else {
                    now
                };
            }

            // Hand edits to the config take effect without a restart (Action rules can
            // only be written by hand).
            // Synapse started or closed since startup. A full process scan, so only every
            // few minutes.
            if now > last_synapse_check + std::time::Duration::from_secs(300) {
                last_synapse_check = now;
                let warning = platform::detect_synapse();
                if warning != state.warning {
                    state.warning = warning;
                    state.rebuild_menu(Some(&tray_icon));
                }
            }

            if now > last_config_check + std::time::Duration::from_secs(5) {
                last_config_check = now;
                if state.reload_config_if_changed(&tray_icon) {
                    state.update_refresh_rates(platform::refresh_rates(), Some(&tray_icon));
                    last_app_scan_timestamp = now - std::time::Duration::from_secs(10);
                    rules_dirty = true;
                }
            }

            // "Actions": app-triggered profile switches. Only runs when rules are
            // configured (empty by default). Scans the process list on a slow cadence and
            // acts only on *transitions*: a rule's session starts when its process appears
            // and ends when the last match exits. Picks made in between hold for the
            // session (see ActionSession).
            let app_scan_due = now > last_app_scan_timestamp + std::time::Duration::from_secs(5);
            if app_scan_due {
                last_app_scan_timestamp = now;
            }
            if !state.app_profiles.is_empty() && app_scan_due {
                let matched = state::scan_app_profiles(&state.app_profiles, state.ac_power, || {
                    app_scan_sys.refresh_processes_specifics(ProcessRefreshKind::new());
                    app_scan_sys
                        .processes()
                        .values()
                        .map(|p| p.name())
                        .collect()
                });
                if matched != state.action.map(|a| a.rule) {
                    rule_checks.schedule(now);
                    match matched {
                        Some(i) => {
                            let rule = &state.app_profiles[i];
                            // Overlay the rule onto the user's saved power-source profile
                            // (not any prior transient), so unset fields fall back to what
                            // they configured for AC/battery.
                            let session = ActionSession::start(
                                i,
                                rule,
                                &state.saved_profile(),
                                state.fan_rpm_range,
                            );
                            log::info!(
                                "action: '{}' running (priority {}) -> {:?}",
                                rule.label(),
                                rule.priority,
                                session.effective
                            );
                            if rule.cpu_max_mhz.is_some() && cpu_cap::usable_cap(rule).is_none() {
                                log::warn!(
                                    "action: '{}' cpu_max_mhz {:?} ignored (minimum {})",
                                    rule.label(),
                                    rule.cpu_max_mhz,
                                    cpu_cap::CPU_CAP_MIN_MHZ
                                );
                            }
                            state.action = Some(session);
                        }
                        None => {
                            log::info!(
                                "action: no rule app running -> reverting to {:?}",
                                state.saved_profile().perf_mode
                            );
                            state.action = None;
                        }
                    }
                    // The Game rules menu marks the running rule.
                    state.rebuild_menu(Some(&tray_icon));
                }
            } else if state.app_profiles.is_empty() {
                // The rules were removed while one ran: that ends it too.
                if state.action.is_some() {
                    rule_checks.schedule(now);
                    state.action = None;
                    state.rebuild_menu(Some(&tray_icon));
                }
            }
            if app_scan_due {
                state.sync_cpu_cap();
            }

            let cur_running = state.action.map(|a| a.rule);
            let cur_idle = state.saved_profile().perf_mode;
            if rules_dirty
                || cur_running != last_published_running
                || Some(cur_idle) != last_published_idle
            {
                if let Ok(mut shared) = rules_shared.lock() {
                    shared.publish(
                        &state.app_profiles,
                        cur_running,
                        cur_idle,
                        state.fan_rpm_range.1,
                    );
                    rules_dirty = false;
                    last_published_running = cur_running;
                    last_published_idle = Some(cur_idle);
                }
            }

            // Handle a closed picker after power, config and rule changes.
            #[cfg(windows)]
            if let Some(dialog) = color_picker.take_if(|d| d.finished()) {
                // A hand edit made while the dialog was open first, as for a menu pick.
                if state.reload_config_if_changed(&tray_icon) {
                    rules_dirty = true;
                    last_app_scan_timestamp = now - std::time::Duration::from_secs(10);
                }
                if let Some(pick) =
                    dialog.result((state.ac_power, state.edit_profile), state.menu_base())
                {
                    state.update(&mut tray_icon, pick, Pick::Menu, &device)?;
                }
            }

            // Sample input once per tick for the charger idle gate, fade check, and Mirror.
            let input_tick = platform::last_input_tick();
            let new_input = match (input_tick, last_polled_input_tick) {
                (Some(cur), Some(prev)) => cur != prev,
                _ => true,
            };

            // The guards (see librazer::guard): read the charger every 30 s while plugged in
            // and active (paused while idle with a confirmed reading so the keyboard backlight
            // can dim naturally), and the EC temperatures every 5 s while the fan guard watches
            // a manual fan; a change in either moves the target below.
            if io_ok {
                if state.charger_read_due(now) {
                    let charger_active = new_input
                        || state.device_state.lights_mode.always_on == LightsAlwaysOn::Enable
                        || !state.charger_can_pause_idle();
                    if charger_active {
                        state.read_charger(&device, Some(&tray_icon));
                    } else {
                        state.pause_idle_charger_poll();
                    }
                }
                if state.fan_guard_read_due(now) {
                    state.read_fan_guard_temps(&device);
                }
            }
            #[cfg(windows)]
            telemetry.update(input_tick, state.fan_guard_watches());
            if state.update_fan_guard(now) | state.tick_guards() {
                state.rebuild_menu(Some(&tray_icon));
            }

            // Converge the device on what it should be now: the Action session, else the
            // saved profile for the power source, as the guards allow it. Transient, because
            // none of them needs saving.
            // Only while the config is applied: otherwise the target is defaults (a file
            // that doesn't parse or can't be read) or a placeholder (a profile not yet read).
            let target = state.target();
            if io_ok && state.mode().writes_config() && target != state.device_state {
                log::info!("new_device_state 3 {:?}", target);
                state.update_transient(&mut tray_icon, target, &device)?;
            }
            // After convergence, so the notice never comes before the mode it describes.
            if state.device_state == state.target() {
                if let Some(text) = state.charger_notice() {
                    log::info!("notice: {text}");
                    state.notice_shown(platform::notify(&text));
                }
            }

            // Wake reconciles queued at the top of the loop (resume or display-on after a
            // long off): reads only, writing only on drift.
            if io_ok {
                if let Some(pos) = wake_checks.iter().position(|(at, _, _)| now >= *at) {
                    let (_, reason, source) = wake_checks.remove(pos);
                    // A resume message re-asserts under `reassert_on_resume` as before. A
                    // display-on wake also fires for a plain screen timeout, so it only
                    // measures (logs drift) unless Enforce is on: re-asserting there would
                    // revert every CLI or Synapse change at each screen timeout.
                    let write = match source {
                        platform::WakeSource::Resume => state.reassert_on_resume || state.enforce,
                        platform::WakeSource::DisplayOn => state.enforce,
                    };
                    state.reconcile(&mut tray_icon, &device, &reason, write);
                    // A custom color does not survive standby (the keyboard falls back to
                    // its stored effect), so repaint it whatever the reconcile decided.
                    state.paint_keyboard(&device, true);
                }
            }

            // After a rule started or ended: read the device back and, if it is not in the
            // intended state, write it again. The transition's own confirm read can pass with
            // the EC ending elsewhere (0x029F 2026-11-15). Regardless of Enforce: the tray made
            // this change. Only two reads, at +3 s and +15 s, and none more than 30 s late,
            // so a later choice made elsewhere is left alone.
            if io_ok {
                if let Some(reason) = rule_checks.take_due(now) {
                    state.reconcile(&mut tray_icon, &device, reason, true);
                }
            }

            // A custom color can be gone after the backlight's idle fade: with "Keep
            // keyboard lit" off, the keyboard wakes back up on its stored effect, not the
            // frame (seen 2026-09-23). The first input after a pause longer than the fade
            // repaints it. Harmless when the frame survived: the same colors are re-sent.
            if let (Some(cur), Some(prev)) = (input_tick, last_seen_input_tick) {
                if cur != prev
                    && cur.wrapping_sub(prev) >= KEYBOARD_FADE_MS
                    && io_ok
                    && librazer::keyboard::supports_custom_frame(state.pid)
                    && state.has_custom_color()
                {
                    state.paint_keyboard(&device, true);
                }
            }
            last_seen_input_tick = input_tick;

            // Keyboard always-on (opt-in) keep-alive. The keyboard's EC fades the
            // backlight after ~4s of no input. The ONLY way to keep it lit without Razer
            // "driver mode" (which disables the Fn media keys) is to touch the device
            // faster than that fade. Any HID access re-brightens, so we issue a
            // lightweight brightness *read* (writes nothing -> never fights the Fn
            // brightness keys) every few seconds while always-on is enabled, the
            // display is on, and the desktop session is unlocked.
            #[cfg(target_os = "windows")]
            if io_ok
                && state.device_state.lights_mode.always_on == LightsAlwaysOn::Enable
                && platform::DISPLAY_ON.load(Ordering::Relaxed)
                && !platform::SESSION_LOCKED.load(Ordering::Relaxed)
                && now > last_keepalive_timestamp + std::time::Duration::from_secs(3)
            {
                last_keepalive_timestamp = now;
                let _ = command::get_keyboard_brightness(&device);
            }

            // Mirror: refresh the displayed device state (tooltip/icon) so it's fresh
            // when you look at the tray. Display-only -- it never re-applies state, so
            // it can't fight external changes or touch the saved AC/battery profiles.
            // A failed read is swallowed: keep the last good values and try again rather
            // than tearing down and re-initing the device.
            //
            // We poll at most every 2s AND only when there's been new input since the
            // last poll (`last_input_tick` changed). So reads track your activity --
            // including the trackpad movement that brings you to the tray, which both
            // makes the tooltip fresh on hover and means the read can't visibly disturb
            // the backlight (your input already woke it). The moment you stop touching
            // the machine, polling stops and the keyboard dims/off normally; we never
            // re-poke an idle keyboard. (None from last_input_tick -> always refresh,
            // the non-Windows fallback.)
            if io_ok
                && new_input
                && now > last_device_state_check_timestamp + std::time::Duration::from_secs(2)
            {
                last_device_state_check_timestamp = now;
                last_polled_input_tick = input_tick;
                // The battery bar follows the charge. Only here, on input, because every
                // frame write lights the backlight back up.
                state.paint_keyboard(&device, false);
                match DeviceState::read(&device) {
                    Ok(observed) => {
                        // Whether the config was applied before this reading, which may adopt
                        // a profile: a reading that adopts must not be written back.
                        let applying = state.mode().writes_config();
                        state.track_unsupported(&device, Some(&tray_icon));
                        state.observe(observed, Some(&tray_icon));

                        // Adopt an externally-made keyboard-brightness change (e.g. the
                        // hardware Fn brightness keys) into the app's own state. We also
                        // write it into the active AC/battery profile and persist it, so
                        // (a) the menu checkmark reflects it, (b) it survives an AC/battery
                        // switch, and (c) the convergence step above sees device_state
                        // == the target and does NOT re-apply -- no tug-of-war.
                        // Adopt a pending hand edit first, so the save below neither
                        // writes over it nor gets discarded by it.
                        // While the config isn't applied, `observe` already made the intent
                        // follow the device, brightness included, and no profile takes it.
                        if state.reload_config_if_changed(&tray_icon) {
                            rules_dirty = true;
                            last_app_scan_timestamp = now - std::time::Duration::from_secs(10);
                        }
                        let observed_brightness = state.observed.lights_mode.keyboard_brightness;
                        if applying
                            && state.mode().writes_config()
                            && observed_brightness
                                != state.device_state.lights_mode.keyboard_brightness
                        {
                            state.device_state.lights_mode.keyboard_brightness =
                                observed_brightness;
                            if state.ac_power {
                                state.ac_state.lights_mode.keyboard_brightness =
                                    observed_brightness;
                            } else {
                                state.battery_state.lights_mode.keyboard_brightness =
                                    observed_brightness;
                            }
                            if let Some(session) = &mut state.action {
                                session.effective.lights_mode.keyboard_brightness =
                                    observed_brightness;
                            }
                            if let Err(e) = state.persist() {
                                log::warn!("failed to persist adopted brightness: {:?}", e);
                            }
                            state.rebuild_menu(Some(&tray_icon));
                        }

                        // Enforce (opt-in): if the real device drifted from our intended
                        // state on a field we own -- perf mode, fan, logo, battery care --
                        // re-assert it. This is how razer-tray wins a tug-of-war with
                        // Synapse. Brightness is deliberately excluded (it stays on the
                        // adopt path above so the Fn keys keep working). It rides the same
                        // input-gated read above, so it adds no idle cost and reasserts
                        // whenever you're active (incl. right after you return to the
                        // machine); the wake reconcile covers the wake case.
                        if state.enforce
                            && applying
                            && state.mode().writes_config()
                            && state.observed.drifted_from(
                                &state.device_state,
                                &device,
                                &mut state.zone_guard,
                            )
                        {
                            log::info!("enforce: device drifted; re-asserting intended state");
                            let enforce_res = state.device_state.enforce_to(&device);
                            state.track_unsupported(&device, Some(&tray_icon));
                            match enforce_res {
                                Err(e) => {
                                    log::warn!("enforce: re-assert failed: {:?}", e);
                                    if librazer::error::is_retryable(&e) {
                                        state.needs_sync = true;
                                        state.sync_apply = true;
                                        next_sync_at = now + resync_backoff(0);
                                        sync_failures = sync_failures.max(1);
                                    }
                                }
                                Ok(()) => {
                                    // Device now matches intent on the enforced fields;
                                    // reflect that in `observed` (preserving the real
                                    // brightness) so the tooltip/icon don't show the
                                    // stale drift until the next read.
                                    let brightness = state.observed.lights_mode.keyboard_brightness;
                                    state.observed = state.device_state;
                                    state.observed.lights_mode.keyboard_brightness = brightness;
                                }
                            }
                        }
                    }
                    // An interrupted two-zone write leaves the zones disagreeing, and every
                    // read fails until something rewrites both. Repair it from intent,
                    // regardless of Enforce: this is a broken state, not a user choice.
                    Err(e)
                        if e.downcast_ref::<librazer::error::PerfZonesDiverged>()
                            .is_some() =>
                    {
                        state.reconcile(&mut tray_icon, &device, "mirror (zones diverged)", true);
                    }
                    // The bus itself is failing: stop polling and let the resync (with its
                    // device reopen) take over.
                    Err(e) if librazer::error::is_retryable(&e) => {
                        log::warn!("mirror read failed, will probe: {e:?}");
                        state.needs_sync = true;
                        state.sync_apply = false;
                        next_sync_at = now + resync_backoff(0);
                        sync_failures = sync_failures.max(1);
                    }
                    Err(_) => {}
                }
                if !state.needs_sync {
                    state.refresh_fan(&device);
                }
                state.refresh_ui(&tray_icon);
            }

            if state.menu_dirty {
                state.rebuild_menu(Some(&tray_icon));
            }

            // Always-on backlight is the Normal-mode keep-alive above (a periodic read
            // that re-brightens the EC's idle-fade). We deliberately do NOT use the
            // firmware "device mode" flag for it -- driver mode disables the Fn media
            // keys. When always-on is off there's no polling: the keyboard fades/off
            // naturally and the Fn keys behave normally.

            Ok(())
        })() {
            // One failed exchange. The intent in `state` is kept as-is (including a running
            // Action) and the retry at the top of the loop re-applies it. The old handler
            // re-read the config and re-applied the SAVED profile, which reverted a change
            // whose only failure was the read that followed it, and it blocked inside this
            // callback until the device answered.
            // Only device trouble resyncs; a failed "Close GPU apps" or a menu hiccup is not
            // a reason to rewrite the device.
            if !librazer::error::is_retryable(&e) {
                log::error!("tick failed: {:?}", e);
                return;
            }
            log::error!("tick failed, will resync: {:?}", e);
            state.sync_apply = true;
            if !state.needs_sync {
                state.needs_sync = true;
                next_sync_at = now + resync_backoff(0);
                sync_failures = sync_failures.max(1);
            }
        }
    })
}
