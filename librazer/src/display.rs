//! Pure display-targeting logic for the laptop's internal panel.
//!
//! The Windows tray supplies the active paths and named-device operations.
//! Keep selection and validation here so tests never change a real display.

use anyhow::{ensure, Context, Result};
use std::collections::BTreeSet;
use std::fmt;

/// Full DisplayConfig source identity, including the graphics adapter LUID.
///
/// Separate adapters can reuse the same numeric source `id`, so comparing `id`
/// alone would conflate unrelated displays.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct SourceId {
    pub adapter_low: u32,
    pub adapter_high: i32,
    pub id: u32,
}

/// One active DisplayConfig path, reduced to the fields targeting uses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ActivePath {
    pub source: SourceId,
    pub is_internal: bool,
}

/// Mode fields relevant to refresh-rate enumeration and validation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DisplayMode {
    pub width: u32,
    pub height: u32,
    pub bits_per_pel: u32,
    pub refresh_hz: u32,
}

/// Validate a raw UTF-16 `viewGdiDeviceName` buffer from DisplayConfig.
///
/// Requires a NUL terminator, non-empty non-whitespace text, and valid UTF-16.
pub fn valid_gdi_device_name(raw: &[u16]) -> Option<String> {
    let nul = raw.iter().position(|&c| c == 0)?;
    let text = String::from_utf16(&raw[..nul]).ok()?;
    if text.trim().is_empty() {
        return None;
    }
    Some(text)
}

/// First active internal panel source, regardless of ordering or clone state.
///
/// Used for diagnostics (`internal_panel_modes`), which remain useful when the
/// internal panel is cloned to an external monitor.
fn first_internal_source(paths: &[ActivePath]) -> Option<SourceId> {
    paths.iter().find(|p| p.is_internal).map(|p| p.source)
}

/// Select the sole active internal panel source if it is unambiguous and unshared.
///
/// Fails closed when no internal path is active, when multiple internal paths
/// are active, or when any other active path shares the same full [`SourceId`]
/// (including adapter LUID), such as in clone/duplicate mode.
fn control_target<B: DisplayBackend>(backend: &B) -> Result<(SourceId, B::Device)> {
    let paths = backend
        .active_paths()
        .context("could not query active display paths")?;
    let mut internal = paths.iter().filter(|p| p.is_internal);
    let source = internal
        .next()
        .context("no active internal display")?
        .source;
    ensure!(
        internal.next().is_none(),
        "multiple active internal displays"
    );
    ensure!(
        paths.iter().filter(|p| p.source == source).count() == 1,
        "the laptop display shares a source with another screen"
    );
    let device = backend
        .source_device_name(source)
        .context("no device name for the laptop display")?;
    // GDI changes a named device. Even distinct source IDs must resolve to
    // distinct names before we can treat the panel as independently writable.
    for other in paths.iter().filter(|p| !p.is_internal) {
        let name = backend
            .source_device_name(other.source)
            .context("could not identify another active display")?;
        ensure!(
            name != device,
            "another screen shares the laptop display device"
        );
    }
    Ok((source, device))
}

/// Distinct refresh rates above 1 Hz offered at `current`'s resolution and bit depth, ascending.
fn offered_refresh_rates(current: DisplayMode, modes: &[DisplayMode]) -> Vec<u32> {
    let mut rates = BTreeSet::new();
    for mode in modes {
        if mode.width == current.width
            && mode.height == current.height
            && mode.bits_per_pel == current.bits_per_pel
            && mode.refresh_hz > 1
        {
            rates.insert(mode.refresh_hz);
        }
    }
    rates.into_iter().collect()
}

/// Minimal seam over DisplayConfig and GDI so targeting and write behavior are testable.
pub trait DisplayBackend {
    type Device: fmt::Debug + Eq;
    type Mode;

    fn active_paths(&self) -> Option<Vec<ActivePath>>;
    fn source_device_name(&self, source: SourceId) -> Option<Self::Device>;
    fn current_mode(&self, device: &Self::Device) -> Option<(DisplayMode, Self::Mode)>;
    fn enum_modes(&self, device: &Self::Device) -> Vec<DisplayMode>;
    fn apply_refresh_rate(
        &mut self,
        device: &Self::Device,
        current: Self::Mode,
        hz: u32,
    ) -> Result<()>;
}

/// Diagnostic mode list for the laptop's active internal panel, including clone mode.
pub fn internal_panel_modes_with<B: DisplayBackend>(backend: &B) -> Option<Vec<(u32, u32, u32)>> {
    let paths = backend.active_paths()?;
    let source = first_internal_source(&paths)?;
    let device = backend.source_device_name(source)?;
    let modes = backend.enum_modes(&device);
    Some(
        modes
            .into_iter()
            .map(|m| (m.width, m.height, m.refresh_hz))
            .collect(),
    )
}

/// Refresh rates offered by the unique, unshared internal panel at its current mode.
pub fn refresh_rates_with<B: DisplayBackend>(backend: &B) -> Vec<u32> {
    let Ok((_, device)) = control_target(backend) else {
        return Vec::new();
    };
    let Some((current, _)) = backend.current_mode(&device) else {
        return Vec::new();
    };
    offered_refresh_rates(current, &backend.enum_modes(&device))
}

/// Read, validate and write against one named laptop display. Re-check its
/// identity after enumerating modes in case a dock or lid changed the topology.
pub fn set_refresh_rate_with<B: DisplayBackend>(backend: &mut B, hz: u32) -> Result<()> {
    let target = control_target(backend)?;
    let device = &target.1;
    let (current, raw_mode) = backend
        .current_mode(device)
        .context("no current laptop display mode")?;
    if current.refresh_hz == hz {
        return Ok(());
    }
    ensure!(
        offered_refresh_rates(current, &backend.enum_modes(device)).contains(&hz),
        "{hz} Hz is not offered at the current resolution for {device:?}"
    );
    ensure!(
        control_target(backend)? == target,
        "laptop display changed during mode selection"
    );
    backend.apply_refresh_rate(device, raw_mode, hz)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    const PANEL: ActivePath = ActivePath {
        source: SourceId {
            adapter_low: 2,
            adapter_high: 0,
            id: 0,
        },
        is_internal: true,
    };
    // The external primary uses the same numeric source ID on another adapter.
    const EXTERNAL: ActivePath = ActivePath {
        source: SourceId {
            adapter_low: 1,
            ..PANEL.source
        },
        is_internal: false,
    };
    const CLONE: ActivePath = ActivePath {
        is_internal: false,
        ..PANEL
    };
    const CURRENT: DisplayMode = DisplayMode {
        width: 2560,
        height: 1600,
        bits_per_pel: 32,
        refresh_hz: 240,
    };

    fn at(hz: u32) -> DisplayMode {
        DisplayMode {
            refresh_hz: hz,
            ..CURRENT
        }
    }

    struct Fake {
        paths: Option<Vec<ActivePath>>,
        name: Option<&'static str>,
        external_name: Option<&'static str>,
        current: Option<DisplayMode>,
        disconnected: Cell<bool>,
        unplug_during_enum: bool,
        enumerations: Cell<usize>,
        writes: Vec<u32>,
        fail_write: bool,
    }

    impl Fake {
        fn new(paths: &[ActivePath]) -> Self {
            Self {
                paths: Some(paths.to_vec()),
                name: Some(r"\\.\DISPLAY2"),
                external_name: Some(r"\\.\DISPLAY1"),
                current: Some(CURRENT),
                disconnected: Cell::new(false),
                unplug_during_enum: false,
                enumerations: Cell::new(0),
                writes: Vec::new(),
                fail_write: false,
            }
        }
    }

    impl DisplayBackend for Fake {
        type Device = &'static str;
        type Mode = DisplayMode;

        fn active_paths(&self) -> Option<Vec<ActivePath>> {
            if self.disconnected.get() {
                return Some(vec![EXTERNAL]);
            }
            self.paths.clone()
        }

        fn source_device_name(&self, source: SourceId) -> Option<Self::Device> {
            if source == PANEL.source {
                self.name
            } else {
                self.external_name
            }
        }

        fn current_mode(&self, device: &Self::Device) -> Option<(DisplayMode, Self::Mode)> {
            assert_eq!(*device, r"\\.\DISPLAY2");
            self.current.map(|m| (m, m))
        }

        fn enum_modes(&self, device: &Self::Device) -> Vec<DisplayMode> {
            assert_eq!(*device, r"\\.\DISPLAY2");
            self.enumerations.set(self.enumerations.get() + 1);
            self.disconnected.set(self.unplug_during_enum);
            vec![CURRENT, at(60)]
        }

        fn apply_refresh_rate(
            &mut self,
            device: &Self::Device,
            current: Self::Mode,
            hz: u32,
        ) -> Result<()> {
            assert_eq!(*device, r"\\.\DISPLAY2");
            assert_eq!(current, CURRENT);
            self.writes.push(hz);
            ensure!(!self.fail_write, "driver rejected mode");
            Ok(())
        }
    }

    #[test]
    fn internal_only_and_extended_target_the_panel_in_either_order() {
        for paths in [vec![PANEL], vec![EXTERNAL, PANEL], vec![PANEL, EXTERNAL]] {
            let mut d = Fake::new(&paths);
            assert_eq!(refresh_rates_with(&d), [60, 240]);
            assert!(set_refresh_rate_with(&mut d, 144).is_err());
            set_refresh_rate_with(&mut d, 60).unwrap();
            assert_eq!(d.writes, [60]);
        }
    }

    #[test]
    fn both_halves_of_adapter_id_and_source_number_distinguish_displays() {
        for source in [
            SourceId {
                adapter_high: -1,
                ..PANEL.source
            },
            SourceId {
                id: 1,
                ..PANEL.source
            },
        ] {
            let mut d = Fake::new(&[ActivePath { source, ..EXTERNAL }, PANEL]);
            set_refresh_rate_with(&mut d, 60).unwrap();
            assert_eq!(d.writes, [60]);
        }
    }

    fn assert_blocked(mut d: Fake) {
        assert!(refresh_rates_with(&d).is_empty());
        assert!(set_refresh_rate_with(&mut d, 60).is_err());
        assert!(d.writes.is_empty());
        assert_eq!(d.enumerations.get(), 0);
    }

    #[test]
    fn external_only_missing_or_ambiguous_panel_cannot_be_changed() {
        assert_blocked(Fake::new(&[EXTERNAL]));
        assert_blocked(Fake::new(&[]));
        assert_blocked(Fake::new(&[PANEL, PANEL]));
        assert_blocked(Fake::new(&[
            PANEL,
            ActivePath {
                is_internal: true,
                ..EXTERNAL
            },
        ]));
    }

    #[test]
    fn aliases_and_unresolved_external_sources_cannot_be_changed() {
        let mut alias = Fake::new(&[EXTERNAL, PANEL]);
        alias.external_name = alias.name;
        assert_blocked(alias);
        assert_blocked(Fake {
            external_name: None,
            ..Fake::new(&[PANEL, EXTERNAL])
        });
    }

    #[test]
    fn lookup_failures_never_fall_back_to_primary() {
        assert_blocked(Fake {
            paths: None,
            ..Fake::new(&[PANEL])
        });
        assert_blocked(Fake {
            name: None,
            ..Fake::new(&[PANEL])
        });
        assert_blocked(Fake {
            current: None,
            ..Fake::new(&[PANEL])
        });
    }

    #[test]
    fn clone_allows_read_only_panel_diagnostics_but_no_control() {
        for paths in [[PANEL, CLONE], [CLONE, PANEL]] {
            let d = Fake::new(&paths);
            assert_eq!(
                internal_panel_modes_with(&d).unwrap(),
                [(2560, 1600, 240), (2560, 1600, 60)]
            );
            assert_blocked(Fake::new(&paths));
        }
    }

    #[test]
    fn closing_lid_during_enumeration_cancels_write() {
        let mut d = Fake::new(&[EXTERNAL, PANEL]);
        d.unplug_during_enum = true;
        assert!(set_refresh_rate_with(&mut d, 60).is_err());
        assert!(d.writes.is_empty());
    }

    #[test]
    fn current_rate_skips_enumeration_and_write() {
        let mut d = Fake::new(&[PANEL]);
        set_refresh_rate_with(&mut d, 240).unwrap();
        assert_eq!(d.enumerations.get(), 0);
        assert!(d.writes.is_empty());
    }

    #[test]
    fn failed_write_is_reported_without_a_retry() {
        let mut d = Fake::new(&[PANEL]);
        d.fail_write = true;
        assert_eq!(
            set_refresh_rate_with(&mut d, 60).unwrap_err().to_string(),
            "driver rejected mode"
        );
        assert_eq!(d.writes, [60]);
    }

    #[test]
    fn validates_terminated_nonempty_device_names() {
        assert_eq!(valid_gdi_device_name(&[65, 0]), Some("A".into()));
        for bad in [&[0][..], &[32, 0], &[65; 32], &[0xd800, 0]] {
            assert!(valid_gdi_device_name(bad).is_none());
        }
    }

    #[test]
    fn filters_modes_by_resolution_depth_and_frequency() {
        let modes = [
            CURRENT,
            at(0),
            at(1),
            at(60),
            at(60),
            at(120),
            DisplayMode {
                bits_per_pel: 16,
                ..at(90)
            },
            DisplayMode {
                width: 1920,
                ..at(165)
            },
            DisplayMode {
                height: 1440,
                ..at(144)
            },
        ];
        assert_eq!(offered_refresh_rates(CURRENT, &modes), [60, 120, 240]);
    }
}
