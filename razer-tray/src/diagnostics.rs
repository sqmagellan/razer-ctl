//! An on-demand, read-only support report. The picker and probe run off the
//! event loop. A fresh handle keeps ordinary tray traffic out of the report.
use anyhow::{ensure, Context, Result};
use librazer::{capture::Machine, descriptor::SUPPORTED, device::Device, matching, probe};
use std::path::Path;

pub const SAVE: &str = "save_diagnostics";

fn save(path: &Path, expected_pid: u16) -> Result<()> {
    let device = Device::detect()?.recording();
    let (ids, model_number) = Device::enumerate()?;
    let info = device.info();
    ensure!(
        info.pid == expected_pid && ids.contains(&expected_pid),
        "The connected keyboard changed. Reopen the tray and try again."
    );
    let machine = Machine {
        pid: info.pid,
        catalogued: matching::find_descriptor(&model_number, SUPPORTED).is_some(),
        model_number,
        profile: info.name.to_string(),
    };
    let report = probe::run(
        &device,
        machine,
        concat!("razer-tray ", env!("CARGO_PKG_VERSION")),
    );
    let json = report.to_json()?;
    std::fs::write(path, json).context("Could not write the selected file")
}

fn choose_and_save(pid: u16) -> Result<()> {
    let Some(path) = native_dialog::FileDialog::new()
        .set_title("Save read-only device report")
        .set_filename("razer-probe.json")
        .add_filter("JSON device report", &["json"])
        .show_save_single_file()?
    else {
        return Ok(());
    };
    ensure!(
        path.extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("json")),
        "Choose a file with a .json extension."
    );
    save(&path, pid)?;
    crate::platform::notify(
        "Device report saved locally. Review it before sharing. Nothing was uploaded.",
    );
    Ok(())
}

pub fn open(pid: u16) {
    use std::sync::atomic::{AtomicBool, Ordering};
    static BUSY: AtomicBool = AtomicBool::new(false);
    if BUSY.swap(true, Ordering::Relaxed) {
        crate::platform::notify("A device report is already in progress.");
        return;
    }
    let started = std::thread::Builder::new()
        .name("device-report".into())
        .spawn(move || {
            // Cleared on a panic too, or one failed report would block the rest.
            struct Done;
            impl Drop for Done {
                fn drop(&mut self) {
                    BUSY.store(false, Ordering::Relaxed);
                }
            }
            let _done = Done;
            if let Err(e) = choose_and_save(pid) {
                log::warn!("device report: {e:#}");
                let _ = native_dialog::MessageDialog::new()
                    .set_title("Razer Tray")
                    .set_type(native_dialog::MessageType::Error)
                    .set_text(&format!("Could not save the device report.\n\n{e:#}"))
                    .show_alert();
            }
        });
    if started.is_err() {
        BUSY.store(false, Ordering::Relaxed);
        crate::platform::notify("Could not start the device report.");
    }
}

#[test]
#[ignore = "Requires a Blade and an explicit unused output path"]
fn hardware_read_only_report() {
    let path = std::path::PathBuf::from(std::env::var_os("RAZER_TEST_REPORT").unwrap());
    assert!(!path.exists());
    save(&path, Device::detect().unwrap().info().pid).unwrap();
}
