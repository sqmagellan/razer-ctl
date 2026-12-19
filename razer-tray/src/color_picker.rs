//! Windows' color dialog runs off the tray thread so polling and power changes
//! continue. Only the color comes back from it, never a stale device state.

use crate::state::DeviceState;
use librazer::keyboard::{self, KeyboardColor, Rgb};
use std::thread::JoinHandle;

pub const MENU_ID: &str = "choose_static_color";

pub struct Picker {
    profile: (bool, Option<bool>),
    before: DeviceState,
    dialog: JoinHandle<Option<Rgb>>,
}

impl Picker {
    pub fn open(profile: (bool, Option<bool>), before: DeviceState) -> Self {
        let initial = before
            .lights_mode
            .keyboard_color
            .map_or(Rgb::new(255, 255, 255), |c| {
                keyboard::render(c, before.perf_mode, None)[0][0]
            });
        Self {
            profile,
            before,
            dialog: std::thread::spawn(move || {
                let picked = choose(initial);
                crate::platform::wake_main_loop();
                picked
            }),
        }
    }

    pub fn finished(&self) -> bool {
        self.dialog.is_finished()
    }

    pub fn result(
        self,
        profile: (bool, Option<bool>),
        current: DeviceState,
    ) -> Option<DeviceState> {
        let rgb = self.dialog.join().ok()??;
        if self.profile != profile || !same_lighting(self.before, current) {
            crate::platform::notify(
                "The profile or lighting changed. Choose the color again to apply it.",
            );
            return None;
        }
        let mut picked = current;
        picked.lights_mode.keyboard_color = Some(KeyboardColor::solid(rgb));
        Some(picked)
    }
}

fn same_lighting(a: DeviceState, b: DeviceState) -> bool {
    a.lights_mode.keyboard_color == b.lights_mode.keyboard_color
        && a.lights_mode.keyboard_effect == b.lights_mode.keyboard_effect
}

fn choose(initial: Rgb) -> Option<Rgb> {
    use windows::Win32::Foundation::COLORREF;
    use windows::Win32::UI::Controls::Dialogs::{
        ChooseColorW, CommDlgExtendedError, CC_FULLOPEN, CC_RGBINIT, CHOOSECOLORW,
    };
    let mut custom = [COLORREF(0xffffff); 16];
    let mut dialog = CHOOSECOLORW {
        lStructSize: std::mem::size_of::<CHOOSECOLORW>() as u32,
        rgbResult: COLORREF(u32::from_le_bytes([initial.r, initial.g, initial.b, 0])),
        lpCustColors: custom.as_mut_ptr(),
        Flags: CC_RGBINIT | CC_FULLOPEN,
        ..Default::default()
    };
    // SAFETY: the dialog and its 16 writable COLORREFs outlive this synchronous call.
    if !unsafe { ChooseColorW(&mut dialog) }.as_bool() {
        // Zero indicates Cancel, which leaves both the profile and keyboard alone.
        let error = unsafe { CommDlgExtendedError() };
        if error.0 != 0 {
            log::warn!("ChooseColorW failed: {error:?}");
            crate::platform::notify("Could not open the color picker. Try a preset instead.");
        }
        return None;
    }
    let [r, g, b, _] = dialog.rgbResult.0.to_le_bytes();
    Some(Rgb::new(r, g, b))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn picker(pick: Option<Rgb>) -> Picker {
        Picker {
            profile: (true, None),
            before: DeviceState::default(),
            dialog: std::thread::spawn(move || pick),
        }
    }

    #[test]
    fn cancel_does_nothing_and_a_color_keeps_intervening_changes() {
        let mut current = DeviceState::default();
        current.lights_mode.keyboard_brightness = 180;
        assert!(picker(None).result((true, None), current).is_none());
        let rgb = Rgb::new(10, 30, 50);
        let picked = picker(Some(rgb)).result((true, None), current).unwrap();
        current.lights_mode.keyboard_color = Some(KeyboardColor::solid(rgb));
        assert_eq!(picked, current);
        assert!(!same_lighting(DeviceState::default(), current));
    }
}
