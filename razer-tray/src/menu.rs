//! Builds the tray context menu and the event-id → target-state map that drives it.
//! Pure construction: given a `DeviceState` + `MenuOptions` it returns a fresh
//! `Menu` and the `HashMap` the event loop looks events up in. No device I/O here.

use anyhow::Result;
use std::collections::HashMap;
use strum::IntoEnumIterator;

use librazer::keyboard::{KeyboardColor, KeyboardPreset};
use librazer::panel::PanelMode;
use librazer::types::{BatteryCare, CpuBoost, GpuBoost, KeyboardEffect, LightsAlwaysOn, LogoMode};
use librazer::unsupported::{Optional, Unsupported};
use tray_icon::menu::{CheckMenuItem, IsMenuItem, Menu, MenuItem, PredefinedMenuItem, Submenu};

use crate::state::{
    percent_to_brightness, AppProfile, DeviceState, DeviceStateDelta, FanSpeed, LightsMode,
    PerfMode, FAN_RPM_STEP,
};

/// Everything besides the device state that the menu shows.
#[derive(Clone, Copy)]
pub struct MenuOptions<'a> {
    /// Drives the Windows-only Enforce toggle.
    pub enforce: bool,
    /// Usable manual-fan RPM bounds for this chassis.
    pub fan_rpm_range: (u16, u16),
    /// This laptop's USB PID, for the fan floors measured per perf mode
    /// (`librazer::unsupported::MANUAL_FLOOR_BY_PERF`). 0 until the device is known.
    pub pid: u16,
    /// Shown as a disabled item at the top (e.g. Synapse is running).
    pub warning: Option<&'a str>,
    /// Why the tray is not applying its config (a file that doesn't parse or can't be read),
    /// shown like `warning`. Separate from it, so the Synapse check can't clear it.
    pub config_problem: Option<&'a str>,
    /// Offer "Reset settings to defaults": only while the config doesn't parse.
    pub offer_reset: bool,
    /// Drives the "Match Windows power to Razer performance mode" toggle.
    pub match_power_mode: bool,
    /// The Windows power mode now in effect, shown under that toggle while it is on.
    pub windows_power_mode: Option<&'a str>,
    /// Refresh rates the display offers at its current resolution; empty hides the submenu.
    pub refresh_rates: &'a [u32],
    /// This model's keyboard geometry is mapped, so custom colors can be offered.
    pub custom_colors: bool,
    /// Settings this laptop lacks: their submenus are shown disabled.
    pub unsupported: Unsupported,
    /// Named colors for the Keyboard lighting submenu.
    pub keyboard_presets: &'a [KeyboardPreset],
    /// Drives the "Battery bar" toggle.
    pub battery_bar: bool,
    /// Which profile the header says the picks go to.
    pub ac_power: bool,
    /// The app rules, for the "Game rules" submenu.
    pub rules: &'a [AppProfile],
    /// The rule in force now (an index into `rules`), marked "(running)".
    pub running_rule: Option<usize>,
    /// What the guards hold (a USB-C charger, the fan guard), one disabled line each under
    /// the header.
    pub guard_notes: &'a [String],
    /// The Mini-LED panel's firmware selection, on a laptop with the dual-mode panel.
    pub panel: Option<crate::program::PanelState>,
    /// On a USB-C charger: the modes it holds to Balanced are labeled so.
    pub usb_c_hold: bool,
}

/// A perf mode's menu label, marked when a USB-C charger holds it to Balanced.
pub fn perf_label(label: &str, mode: PerfMode, usb_c_hold: bool) -> String {
    if usb_c_hold && librazer::guard::weak_charger_perf(mode).is_some() {
        format!("{label} (Balanced on USB-C)")
    } else {
        label.to_string()
    }
}

/// The menu id of a Mini-LED panel mode item.
pub fn panel_id(mode: PanelMode) -> String {
    format!("panel:{}", mode.name())
}

/// The panel mode a menu id picks, if it is one.
pub fn panel_from_id(id: &str) -> Option<PanelMode> {
    id.strip_prefix("panel:")?.parse().ok()
}

/// A panel mode item's label: resolution and rate, and "(after restart)" on a selection
/// made since the tray started, which the panel does not run in yet.
pub fn panel_label(mode: PanelMode, panel: crate::program::PanelState) -> String {
    if mode == panel.selected && mode != panel.at_start {
        format!("{} (after restart)", mode.label())
    } else {
        mode.label().to_string()
    }
}

/// Build the full tray menu and its event-handler map. The menu reflects `dstate`
/// (current intent) via checkmarks.
//
// Some options are read only inside `cfg(target_os = "windows")` blocks, so off Windows
// they are genuinely unused.
#[cfg_attr(not(target_os = "windows"), allow(unused_variables))]
pub fn build(
    dstate: &DeviceState,
    opts: &MenuOptions,
) -> Result<(Menu, HashMap<String, DeviceState>)> {
    let MenuOptions {
        enforce,
        fan_rpm_range,
        pid,
        warning,
        config_problem,
        offer_reset,
        match_power_mode,
        windows_power_mode,
        refresh_rates,
        custom_colors,
        unsupported,
        keyboard_presets,
        battery_bar,
        ac_power,
        rules,
        running_rule,
        guard_notes,
        panel,
        usb_c_hold,
    } = *opts;
    // A setting this laptop lacks keeps its submenu, disabled, so the menu says why it
    // does nothing instead of hiding it.
    let label_for = |label: &str, feature: Optional| {
        if unsupported.contains(feature) {
            format!("{label} (not supported)")
        } else {
            label.to_string()
        }
    };
    let mut event_handlers = std::collections::HashMap::new();
    let menu = Menu::new();

    // A conflict the user should know about goes first, where it can't be missed. It is a
    // label, not an action: the tray never stops another program's services.
    if let Some(text) = warning {
        menu.append(&MenuItem::new(format!("⚠ {text}"), false, None))?;
    }
    if let Some(text) = config_problem {
        menu.append(&MenuItem::new(format!("⚠ {text}"), false, None))?;
    }
    // The way out of a config that doesn't parse, other than fixing it by hand. Offered only
    // then: anywhere else a one-click wipe of every setting is a trap.
    if offer_reset {
        menu.append(&MenuItem::with_id(
            "reset_config",
            "Reset settings to defaults",
            true,
            None,
        ))?;
    }
    // Which saved profile the picks below go to. The tray keeps one for plugged in and one
    // for battery and switches between them by itself, which the menu never used to say.
    menu.append(&MenuItem::new(
        if ac_power {
            "Plugged in: changes apply while plugged in"
        } else {
            "On battery: changes apply while on battery"
        },
        false,
        None,
    ))?;
    for note in guard_notes {
        menu.append(&MenuItem::new(note, false, None))?;
    }
    menu.append(&PredefinedMenuItem::separator())?;

    // perf
    let perf_modes = Submenu::new("Performance mode", true);
    // The simple (non-Custom) modes are uniform: id == Debug name, enabled when
    // not current, checked when current. Custom is built separately below.
    for (mode, label) in [
        (PerfMode::Battery, "Battery"),
        (PerfMode::Silent, "Silent"),
        (PerfMode::Balanced, "Balanced"),
        (PerfMode::Performance, "Performance"),
        (PerfMode::Hyperboost, "Hyperboost"),
    ] {
        let id = format!("{:?}", mode);
        perf_modes.append(&CheckMenuItem::with_id(
            id.clone(),
            perf_label(label, mode, usb_c_hold),
            dstate.perf_mode != mode,
            dstate.perf_mode == mode,
            None,
        ))?;
        event_handlers.insert(
            id,
            DeviceState {
                perf_mode: mode,
                // Max fan is Custom-only, so switching to a non-Custom mode clears it.
                max_fan: false,
                ..*dstate
            },
        );
    }

    // custom
    let cpu_boosts: Vec<CheckMenuItem> = CpuBoost::iter()
        .map(|boost| {
            let event_id = format!("cpu_boost:{:?}", boost);
            event_handlers.insert(event_id.clone(), dstate.delta(boost));
            let checked = matches!(dstate.perf_mode, PerfMode::Custom(b, _) if b == boost);
            CheckMenuItem::with_id(event_id, format!("{:?}", boost), !checked, checked, None)
        })
        .collect();

    let gpu_boosts: Vec<CheckMenuItem> = GpuBoost::iter()
        .map(|boost| {
            let event_id = format!("gpu_boost:{:?}", boost);
            event_handlers.insert(event_id.clone(), dstate.delta(boost));
            let checked = matches!(dstate.perf_mode, PerfMode::Custom(_, b) if b == boost);
            CheckMenuItem::with_id(event_id, format!("{:?}", boost), !checked, checked, None)
        })
        .collect();

    let separator = PredefinedMenuItem::separator();

    // Disabled header items so the two boost groups are labeled -- without them the
    // submenu is just "Low/Medium/High/Boost/Overclock / --- / Low/Medium/High" and you
    // can't tell which axis is which. (HW-verified 2026-07-09: all five CPU levels and
    // all three GPU levels apply + read back on PID 0x029f.)
    let cpu_header = MenuItem::new("CPU boost", false, None);
    let gpu_header = MenuItem::new("GPU boost", false, None);

    // Max fan speed: Custom-only (the EC rejects the command in other modes), so it lives
    // in the Custom submenu as a checkbox. Toggling it from a non-Custom mode promotes to
    // Custom, seeding the documented boost defaults exactly like a CPU/GPU boost pick does.
    // On a laptop without it the item is disabled and unchecked, whatever the profile holds.
    let has_max_fan = !unsupported.contains(Optional::MaxFan);
    let max_fan_now =
        has_max_fan && matches!(dstate.perf_mode, PerfMode::Custom(..)) && dstate.max_fan;
    let max_fan_target = {
        let perf_mode = if matches!(dstate.perf_mode, PerfMode::Custom(..)) {
            dstate.perf_mode
        } else {
            PerfMode::Custom(CpuBoost::Boost, GpuBoost::High)
        };
        DeviceState {
            perf_mode,
            max_fan: !max_fan_now,
            ..*dstate
        }
    };
    event_handlers.insert("max_fan".to_string(), max_fan_target);
    let max_fan_item = CheckMenuItem::with_id(
        "max_fan",
        label_for("Max fan speed", Optional::MaxFan),
        has_max_fan,
        max_fan_now,
        None,
    );
    let separator2 = PredefinedMenuItem::separator();

    let custom_items: Vec<&dyn IsMenuItem> = std::iter::once(&cpu_header as &dyn IsMenuItem)
        .chain(cpu_boosts.iter().map(|i| i as &dyn IsMenuItem))
        .chain([&separator as &dyn IsMenuItem])
        .chain(std::iter::once(&gpu_header as &dyn IsMenuItem))
        .chain(gpu_boosts.iter().map(|i| i as &dyn IsMenuItem))
        .chain([&separator2 as &dyn IsMenuItem])
        .chain(std::iter::once(&max_fan_item as &dyn IsMenuItem))
        .collect();

    let custom_label = perf_label(
        "Custom",
        PerfMode::Custom(CpuBoost::Boost, GpuBoost::High),
        usb_c_hold,
    );
    perf_modes.append(&Submenu::with_items(custom_label, true, &custom_items)?)?;

    // Couple the Windows power mode to the perf mode (opt-in). Next to the choice it
    // follows, and while on, a line says what Windows is actually set to.
    #[cfg(target_os = "windows")]
    {
        perf_modes.append(&PredefinedMenuItem::separator())?;
        perf_modes.append(&CheckMenuItem::with_id(
            "toggle_power_mode",
            "Match Windows power to Razer performance mode",
            true,
            match_power_mode,
            None,
        ))?;
        if let (true, Some(mode)) = (match_power_mode, windows_power_mode) {
            perf_modes.append(&MenuItem::new(format!("Windows: {mode}"), false, None))?;
        }
    }

    menu.append(&perf_modes)?;

    // Fan Speed
    let (fan_min, fan_max) = fan_rpm_range;
    // Manual presets spanning this chassis's usable range, always including both endpoints
    // (the step may not land on `fan_max` exactly, so append it if missing).
    let mut fan_rpms: Vec<u16> = (fan_min..=fan_max).step_by(FAN_RPM_STEP as usize).collect();
    if fan_rpms.last() != Some(&fan_max) {
        fan_rpms.push(fan_max);
    }
    let fan_speeds: Vec<CheckMenuItem> = [CheckMenuItem::with_id(
        "fan_speeds:auto",
        "Auto",
        dstate.fan_speed != FanSpeed::Auto,
        dstate.fan_speed == FanSpeed::Auto,
        None,
    )]
    .into_iter()
    .chain(fan_rpms.into_iter().map(|rpm| {
        let event_id = format!("fan_speeds:{}", rpm);
        event_handlers.insert(
            event_id.clone(),
            DeviceState {
                fan_speed: FanSpeed::Manual(rpm),
                ..*dstate
            },
        );
        let runs_at = preset_runs_at(pid, dstate, rpm);
        let label = fan_preset_label(rpm, fan_rpm_range, runs_at);
        CheckMenuItem::with_id(
            event_id,
            label,
            dstate.fan_speed != FanSpeed::Manual(rpm),
            dstate.fan_speed == FanSpeed::Manual(rpm),
            None,
        )
    }))
    .collect();
    event_handlers.insert(
        "fan_speeds:auto".to_string(),
        DeviceState {
            fan_speed: FanSpeed::Auto,
            ..*dstate
        },
    );

    menu.append(&Submenu::with_items(
        "Fan",
        true,
        &fan_speeds
            .iter()
            .map(|i| i as &dyn IsMenuItem)
            .collect::<Vec<_>>(),
    )?)?;

    // Display refresh rate for the current power source. Shown only when the display
    // offers more than one rate at its current resolution. A pick is stored in the
    // AC/battery profile like every other setting, so it switches with the power source.
    #[cfg(target_os = "windows")]
    if refresh_rates.len() > 1 {
        let leave_checked = dstate.display_refresh_hz.is_none();
        let mut items = vec![CheckMenuItem::with_id(
            "refresh:none",
            "Leave as Windows has it",
            !leave_checked,
            leave_checked,
            None,
        )];
        event_handlers.insert(
            "refresh:none".to_string(),
            DeviceState {
                display_refresh_hz: None,
                ..*dstate
            },
        );
        for hz in refresh_rates {
            let id = format!("refresh:{hz}");
            let checked = dstate.display_refresh_hz == Some(*hz);
            items.push(CheckMenuItem::with_id(
                id.clone(),
                format!("{hz} Hz"),
                !checked,
                checked,
                None,
            ));
            event_handlers.insert(
                id,
                DeviceState {
                    display_refresh_hz: Some(*hz),
                    ..*dstate
                },
            );
        }
        menu.append(&Submenu::with_items(
            "Screen refresh rate",
            true,
            &items
                .iter()
                .map(|i| i as &dyn IsMenuItem)
                .collect::<Vec<_>>(),
        )?)?;
    }

    // The Mini-LED dual-mode panel's native mode, on a laptop that has the panel. Not a
    // profile setting: it is firmware state that takes effect at the next start, so the
    // ids are handled in main.rs, which writes it, confirms it and offers a restart. Never
    // written at startup, by a profile or by a reset.
    if let Some(panel) = panel {
        let items: Vec<CheckMenuItem> = PanelMode::ALL
            .into_iter()
            .map(|mode| {
                let checked = panel.selected == mode;
                CheckMenuItem::with_id(
                    panel_id(mode),
                    panel_label(mode, panel),
                    !checked,
                    checked,
                    None,
                )
            })
            .collect();
        let note = MenuItem::new("Takes effect after a restart", false, None);
        menu.append(&Submenu::with_items(
            "Panel mode",
            true,
            &items
                .iter()
                .map(|i| i as &dyn IsMenuItem)
                .chain(std::iter::once(&note as &dyn IsMenuItem))
                .collect::<Vec<_>>(),
        )?)?;
    }

    // logo
    let modes = LogoMode::iter()
        .map(|mode| {
            let event_id = format!("logo_mode:{:?}", mode);
            event_handlers.insert(
                event_id.clone(),
                DeviceState {
                    lights_mode: LightsMode {
                        logo_mode: mode,
                        ..dstate.lights_mode
                    },
                    ..*dstate
                },
            );
            CheckMenuItem::with_id(
                event_id,
                format!("{:?}", mode),
                dstate.lights_mode.logo_mode != mode,
                dstate.lights_mode.logo_mode == mode,
                None,
            )
        })
        .collect::<Vec<_>>();

    // Appended after Keyboard lighting.
    let logo_menu = Submenu::with_items(
        label_for("Logo lighting", Optional::Logo),
        !unsupported.contains(Optional::Logo),
        &modes
            .iter()
            .map(|i| i as &dyn IsMenuItem)
            .collect::<Vec<_>>(),
    )?;

    // Keep keyboard lit (the always-on keep-alive). In the Keyboard lighting submenu.
    let always_on_item = CheckMenuItem::with_id(
        "lights_always_on",
        "Keep keyboard lit",
        true,
        dstate.lights_mode.always_on == LightsAlwaysOn::Enable,
        None,
    );
    event_handlers.insert(
        "lights_always_on".to_string(),
        DeviceState {
            lights_mode: LightsMode {
                always_on: match dstate.lights_mode.always_on {
                    LightsAlwaysOn::Enable => LightsAlwaysOn::Disable,
                    LightsAlwaysOn::Disable => LightsAlwaysOn::Enable,
                },
                ..dstate.lights_mode
            },
            ..*dstate
        },
    );

    // Brightness submenu: 0..100% in 10% steps, mapped onto the device's full
    // 0..255 range. The hardware Fn keys use a 16-step ladder that doesn't line
    // up with the 10% marks, so an external (Fn-key) value usually lands between
    // our steps -- we highlight the *nearest* percent step so there's always
    // exactly one check. The exact 0..255 value still shows in the tooltip.
    let nearest_percent: u8 =
        crate::state::nearest_brightness_percent(dstate.lights_mode.keyboard_brightness);

    let brightness_modes: Vec<CheckMenuItem> = (0u8..=100)
        .step_by(10)
        .map(|percent| {
            let event_id = format!("brightness:{}", percent);
            event_handlers.insert(
                event_id.clone(),
                DeviceState {
                    lights_mode: LightsMode {
                        keyboard_brightness: percent_to_brightness(percent),
                        ..dstate.lights_mode
                    },
                    ..*dstate
                },
            );
            CheckMenuItem::with_id(
                event_id,
                format!("{}%", percent),
                percent != nearest_percent,
                percent == nearest_percent,
                None,
            )
        })
        .collect();

    let brightness_menu = Submenu::with_items(
        label_for("Brightness", Optional::KeyboardBrightness),
        !unsupported.contains(Optional::KeyboardBrightness),
        &brightness_modes
            .iter()
            .map(|i| i as &dyn IsMenuItem)
            .collect::<Vec<_>>(),
    )?;

    // Keyboard lighting. A pick is stored and applied as intent. Effects are EC-animated and
    // readable (0x0f82) but never reconciled. A custom color is a host-written frame that the
    // EC does not keep, so the tray repaints it (see `ProgramState::paint_keyboard`); both work
    // in Normal mode, so the Fn media keys keep working.
    let mut with_lighting = |id: String, lights_mode: LightsMode| {
        event_handlers.insert(
            id,
            DeviceState {
                lights_mode,
                ..*dstate
            },
        );
    };
    let current_color = dstate.lights_mode.keyboard_color;
    let mut kbd_items: Vec<Box<dyn IsMenuItem>> = Vec::new();
    for effect in KeyboardEffect::iter() {
        let event_id = format!("kbd_effect:{:?}", effect);
        with_lighting(
            event_id.clone(),
            LightsMode {
                keyboard_effect: Some(effect),
                keyboard_color: None,
                ..dstate.lights_mode
            },
        );
        let checked = current_color.is_none() && dstate.lights_mode.keyboard_effect == Some(effect);
        kbd_items.push(Box::new(CheckMenuItem::with_id(
            event_id,
            format!("{:?}", effect),
            !checked,
            checked,
            None,
        )));
    }
    if custom_colors {
        kbd_items.push(Box::new(PredefinedMenuItem::separator()));
        let choices = keyboard_presets
            .iter()
            .enumerate()
            .filter_map(|(i, p)| {
                p.color()
                    .map(|c| (format!("kbd_color:{i}"), p.name.clone(), c))
            })
            .chain(std::iter::once((
                "kbd_color:perf".to_string(),
                "Follow performance mode".to_string(),
                KeyboardColor::FollowPerfMode,
            )));
        for (event_id, label, color) in choices {
            with_lighting(
                event_id.clone(),
                LightsMode {
                    keyboard_color: Some(color),
                    ..dstate.lights_mode
                },
            );
            let checked = current_color == Some(color);
            kbd_items.push(Box::new(CheckMenuItem::with_id(
                event_id, label, !checked, checked, None,
            )));
        }
    }
    kbd_items.push(Box::new(PredefinedMenuItem::separator()));
    kbd_items.push(Box::new(brightness_menu));
    kbd_items.push(Box::new(PredefinedMenuItem::separator()));
    if custom_colors {
        kbd_items.push(Box::new(CheckMenuItem::with_id(
            "toggle_battery_bar",
            "Battery bar",
            true,
            battery_bar,
            None,
        )));
    }
    kbd_items.push(Box::new(always_on_item));

    menu.append(&Submenu::with_items(
        "Keyboard lighting",
        true,
        &kbd_items.iter().map(|i| i.as_ref()).collect::<Vec<_>>(),
    )?)?;
    menu.append(&logo_menu)?;

    // battery care submenu

    // Charge-limit presets. The EC accepts every whole percent 50..=100 (HW-verified), so
    // this list is a UI convenience, not the limit of what's possible -- the CLI
    // (`battery-care set <50-100>`) reaches any value, and a config hand-set to e.g. 88
    // is honored and shown as the current value below. Presets stop at 5% steps up to 80
    // (the healthy-longevity band) then add 90/95, which the old 8-variant enum could not
    // express at all.
    let battery_care_percents = [50u8, 60, 70, 75, 80, 85, 90, 95];
    let mut battery_care_options: Vec<(BatteryCare, String, String)> = battery_care_percents
        .iter()
        .map(|p| {
            (
                BatteryCare::from_percent(*p).expect("preset percents are in range"),
                format!("{p}%"),
                format!("battery_care_{p}"),
            )
        })
        .collect();
    battery_care_options.push((
        BatteryCare::DISABLE,
        "Off (100%)".to_string(),
        "battery_care_disable".to_string(),
    ));

    // If the active limit isn't one of the presets (set via CLI or hand-edited config),
    // surface it so the menu still shows exactly one checkmark and never misreports the
    // device. Without this a custom 88% would display as "no limit set".
    if !battery_care_options
        .iter()
        .any(|(mode, _, _)| *mode == dstate.battery_care)
    {
        let pct = dstate.battery_care.to_percent();
        battery_care_options.push((
            dstate.battery_care,
            format!("{pct}% (custom)"),
            format!("battery_care_{pct}"),
        ));
        battery_care_options.sort_by_key(|(mode, _, _)| mode.to_percent());
    }

    let battery_care_items: Vec<CheckMenuItem> = battery_care_options
        .iter()
        .map(|(mode, label, id)| {
            event_handlers.insert(
                id.to_string(),
                DeviceState {
                    battery_care: *mode,
                    ..*dstate
                },
            );
            let checked = dstate.battery_care == *mode;
            CheckMenuItem::with_id(id, label, !checked, checked, None)
        })
        .collect();

    menu.append(&Submenu::with_items(
        label_for("Charge limit", Optional::BatteryCare),
        !unsupported.contains(Optional::BatteryCare),
        &battery_care_items
            .iter()
            .map(|i| i as &dyn IsMenuItem)
            .collect::<Vec<_>>(),
    )?)?;

    // Game rules: a check mark per app rule, and the way to edit them by hand. The ids are
    // handled in main.rs (see rules.rs), not through `event_handlers`: a rule is config, not
    // a device state.
    let rule_items: Vec<Box<dyn IsMenuItem>> = if rules.is_empty() {
        vec![Box::new(MenuItem::new("No rules yet", false, None))]
    } else {
        rules
            .iter()
            .enumerate()
            .map(|(i, rule)| {
                Box::new(CheckMenuItem::with_id(
                    crate::rules::toggle_id(i, rule),
                    crate::rules::menu_label(rule, running_rule == Some(i)),
                    true,
                    rule.enabled,
                    None,
                )) as Box<dyn IsMenuItem>
            })
            .collect()
    };
    let game_rules = Submenu::new("Game rules", true);
    for item in &rule_items {
        game_rules.append(item.as_ref())?;
    }
    game_rules.append(&PredefinedMenuItem::separator())?;
    game_rules.append(&MenuItem::with_id(
        crate::rules_window::OPEN_ID,
        "Rules window\u{2026}",
        true,
        None,
    ))?;
    game_rules.append(&MenuItem::with_id(
        crate::rules::EDIT_ID,
        "Edit rules\u{2026}",
        true,
        None,
    ))?;
    menu.append(&game_rules)?;

    menu.append(&PredefinedMenuItem::separator())?;

    // Enforce settings (opt-in "win against Synapse"). Windows-only, since
    // Synapse is a Windows product. Off by default.
    #[cfg(target_os = "windows")]
    {
        menu.append(&CheckMenuItem::with_id(
            "toggle_enforce",
            "Undo changes made by Synapse",
            true,
            enforce,
            None,
        ))?;
    }

    // Start with Windows (launch at login). Windows-only.
    #[cfg(target_os = "windows")]
    {
        menu.append(&CheckMenuItem::with_id(
            "toggle_autostart",
            "Start with Windows",
            true,
            crate::platform::autostart_enabled(),
            None,
        ))?;
    }

    // gpu task killer
    menu.append(&PredefinedMenuItem::separator())?;
    let terminate_item = MenuItem::with_id(
        "dgpu_terminate_proc",
        "Close apps using the GPU",
        true,
        None,
    );
    menu.append(&terminate_item)?;
    menu.append(&MenuItem::with_id(
        "dgpu_sleep_check",
        "What's keeping the GPU awake?",
        true,
        None,
    ))?;
    // footer
    menu.append(&PredefinedMenuItem::separator())?;
    menu.append(&PredefinedMenuItem::about(None, Some(about())))?;
    menu.append(&PredefinedMenuItem::quit(None))?;

    Ok((menu, event_handlers))
}

fn about() -> tray_icon::menu::AboutMetadata {
    tray_icon::menu::AboutMetadata {
        name: Some(crate::PKG_NAME.into()),
        version: Some(env!("CARGO_PKG_VERSION").into()),
        authors: Some(
            env!("CARGO_PKG_AUTHORS")
                .split(';')
                .map(|a| a.trim().to_string())
                .collect::<Vec<_>>(),
        ),
        website: Some(format!(
            "{}\nLog: {}",
            env!("CARGO_PKG_HOMEPAGE"),
            crate::get_logging_file_path().display()
        )),
        comments: Some(env!("CARGO_PKG_DESCRIPTION").into()),
        ..Default::default()
    }
}

/// What the fans run at instead of a manual preset of `rpm` in `dstate`'s perf mode on the
/// laptop with `pid`, when a measured floor lifts them. `None` while Max Fan is on: it drives
/// the fans past any set point.
fn preset_runs_at(pid: u16, dstate: &DeviceState, rpm: u16) -> Option<u16> {
    if dstate.max_fan {
        return None;
    }
    librazer::unsupported::manual_fan_runs_at(pid, dstate.perf_mode.wire(), rpm)
}

/// A manual fan preset's label. The chassis range's ends are marked (below min the EC holds
/// the fan at min, above max it clamps). A preset the current perf mode runs faster, as
/// Custom does below 3800 on the Blade 16 (2023), says what the fans run at instead: the EC
/// keeps the set point and reads it back, so the bare number would be wrong.
///
/// Labeled, not clamped or hidden: the pick is stored in the power source's profile and
/// outlives the perf mode (the left-click cycle, an Action, the next Balanced), where the
/// set point is followed again.
fn fan_preset_label(rpm: u16, (min, max): (u16, u16), runs_at: Option<u16>) -> String {
    match runs_at {
        Some(floor) => format!("{rpm} RPM (runs at {floor})"),
        None if rpm == min => format!("{rpm} RPM (min)"),
        None if rpm == max => format!("{rpm} RPM (max)"),
        None => format!("{rpm} RPM"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use librazer::types::{CpuBoost, GpuBoost};

    const BLADE16: u16 = 0x029f;
    const RANGE: (u16, u16) = (2000, 5000);
    const CUSTOM: PerfMode = PerfMode::Custom(CpuBoost::Medium, GpuBoost::High);

    fn label_with(pid: u16, perf_mode: PerfMode, max_fan: bool, rpm: u16) -> String {
        let dstate = DeviceState {
            perf_mode,
            max_fan,
            ..DeviceState::default()
        };
        fan_preset_label(rpm, RANGE, preset_runs_at(pid, &dstate, rpm))
    }

    fn label(pid: u16, perf_mode: PerfMode, rpm: u16) -> String {
        label_with(pid, perf_mode, false, rpm)
    }

    #[test]
    fn modes_a_usb_c_charger_holds_are_labeled_only_while_held() {
        for mode in [PerfMode::Performance, PerfMode::Hyperboost, CUSTOM] {
            assert_eq!(perf_label("X", mode, true), "X (Balanced on USB-C)");
            assert_eq!(perf_label("X", mode, false), "X");
        }
        for mode in [PerfMode::Battery, PerfMode::Silent, PerfMode::Balanced] {
            assert_eq!(perf_label("X", mode, true), "X");
        }
    }

    #[test]
    fn panel_ids_round_trip_and_a_new_selection_says_after_restart() {
        for mode in PanelMode::ALL {
            assert_eq!(panel_from_id(&panel_id(mode)), Some(mode));
        }
        assert_eq!(panel_from_id("panel:4k"), None);
        assert_eq!(panel_from_id("fan_speeds:auto"), None);
        let running = crate::program::PanelState {
            at_start: PanelMode::Fhd240,
            selected: PanelMode::Fhd240,
        };
        assert_eq!(panel_label(PanelMode::Fhd240, running), "1920x1200, 240 Hz");
        assert_eq!(panel_label(PanelMode::Uhd120, running), "3840x2400, 120 Hz");
        let pending = crate::program::PanelState {
            selected: PanelMode::Uhd120,
            ..running
        };
        assert_eq!(
            panel_label(PanelMode::Uhd120, pending),
            "3840x2400, 120 Hz (after restart)"
        );
        assert_eq!(panel_label(PanelMode::Fhd240, pending), "1920x1200, 240 Hz");
    }

    #[test]
    fn presets_below_the_custom_floor_say_what_they_run_at() {
        assert_eq!(label(BLADE16, CUSTOM, 2000), "2000 RPM (runs at 3800)");
        assert_eq!(label(BLADE16, CUSTOM, 3600), "3600 RPM (runs at 3800)");
        assert_eq!(label(BLADE16, CUSTOM, 4000), "4000 RPM");
        assert_eq!(label(BLADE16, CUSTOM, 5000), "5000 RPM (max)");
        // Every boost pair: the runs found the same floor whatever the boosts.
        let other = PerfMode::Custom(CpuBoost::Low, GpuBoost::Low);
        assert_eq!(label(BLADE16, other, 2400), "2400 RPM (runs at 3800)");
    }

    #[test]
    fn max_fan_on_drops_the_floor_label() {
        assert_eq!(label_with(BLADE16, CUSTOM, true, 2400), "2400 RPM");
        assert_eq!(label_with(BLADE16, CUSTOM, true, 2000), "2000 RPM (min)");
        assert_eq!(
            label_with(BLADE16, CUSTOM, false, 2400),
            "2400 RPM (runs at 3800)"
        );
    }

    #[test]
    fn presets_outside_custom_or_on_other_models_are_unchanged() {
        for perf in [PerfMode::Balanced, PerfMode::Silent, PerfMode::Hyperboost] {
            assert_eq!(label(BLADE16, perf, 2000), "2000 RPM (min)", "{perf:?}");
            assert_eq!(label(BLADE16, perf, 2400), "2400 RPM", "{perf:?}");
        }
        // Unknown until the device is detected, and any model without a measured floor.
        for pid in [0, 0x02a0, 0x02b7] {
            assert_eq!(label(pid, CUSTOM, 2000), "2000 RPM (min)", "{pid:#06x}");
            assert_eq!(label(pid, CUSTOM, 3000), "3000 RPM", "{pid:#06x}");
        }
    }
}
