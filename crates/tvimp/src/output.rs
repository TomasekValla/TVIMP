//! Where the sound goes: the output mode (Bit-perfect = exclusive (WASAPI, ALSA), the file's own samples, volume on the
//! device's hardware; Normal = shared like Spotify, software volume, normalization and effects) and the device picker.

use std::cell::RefCell;

use slint::{ComponentHandle, ModelRc, SharedString, VecModel};
use tvimp_audio::output::{DeviceInfo, ShareMode};

use crate::{MainWindow, OutputDevice};

thread_local! {
    static DEVICES: RefCell<Vec<DeviceInfo>> = const { RefCell::new(Vec::new()) };
}

fn cfg<R>(f: impl FnOnce(&crate::config::Config) -> R) -> Option<R> {
    crate::ui::app().map(|a| f(&a.borrow().cfg))
}

pub fn bit_perfect() -> bool {
    cfg(|c| c.bit_perfect).unwrap_or(true)
}

pub fn mode() -> ShareMode {
    if bit_perfect() {
        ShareMode::Exclusive
    } else {
        ShareMode::Shared
    }
}

pub fn refresh_devices() {
    #[cfg(any(windows, target_os = "linux"))]
    let list = tvimp_audio::output::sys::devices().unwrap_or_default();
    #[cfg(not(any(windows, target_os = "linux")))]
    let list: Vec<DeviceInfo> = Vec::new();
    DEVICES.with(|d| *d.borrow_mut() = list);
}

/// The chosen device, or the system default.
pub fn current_device() -> Option<DeviceInfo> {
    let id = cfg(|c| c.device.clone()).flatten();
    DEVICES.with(|d| {
        let d = d.borrow();
        match &id {
            Some(id) => d.iter().find(|x| &x.id == id).cloned(),
            None => d.iter().find(|x| x.default).cloned(),
        }
    })
}

/// Bit-perfect mode on a device with a hardware volume: the volume slider is the device's own volume, so the samples
/// stay untouched.
pub fn hw_volume() -> bool {
    bit_perfect() && current_device().is_some_and(|d| d.hw_volume)
}

pub fn set_hw_volume(level: f64) {
    if !hw_volume() {
        return;
    }
    #[cfg(windows)]
    tvimp_audio::output::sys::set_endpoint_volume(cfg(|c| c.device.clone()).flatten().as_deref(), level.clamp(0.0, 1.0) as f32);
    let _ = level;
}

pub fn read_hw_volume() -> Option<f64> {
    if !hw_volume() {
        return None;
    }
    #[cfg(windows)]
    return tvimp_audio::output::sys::endpoint_volume(cfg(|c| c.device.clone()).flatten().as_deref()).map(|v| v as f64);
    #[cfg(not(windows))]
    None
}

/// The picker's rows: "System default" first, then every device.
pub fn fill_picker(ui: &MainWindow) {
    refresh_devices();
    let chosen = cfg(|c| c.device.clone()).flatten();
    let mut rows = Vec::new();
    let default_name = DEVICES.with(|d| d.borrow().iter().find(|x| x.default).map(|x| x.name.clone())).unwrap_or_default();
    rows.push(OutputDevice {
        name: if cfg!(windows) { "Follow the Windows default" } else { "Follow the system default" }.into(),
        note: if default_name.is_empty() { SharedString::default() } else { format!("Now: {default_name}").into() },
        selected: chosen.is_none(),
        bluetooth: false,
    });
    DEVICES.with(|d| {
        for x in d.borrow().iter() {
            let mut note = Vec::new();
            if x.default {
                note.push(if cfg!(windows) { "Windows default" } else { "Default for Bit-perfect" });
            }
            if x.bluetooth {
                note.push("Bluetooth, never bit-perfect");
            }
            if x.hw_volume {
                note.push("Hardware volume");
            }
            rows.push(OutputDevice {
                name: x.name.clone().into(),
                note: note.join(" \u{00b7} ").into(),
                selected: chosen.as_deref() == Some(x.id.as_str()),
                bluetooth: x.bluetooth,
            });
        }
    });
    ui.set_devices(ModelRc::new(VecModel::from(rows)));
    ui.set_bit_perfect(bit_perfect());
}

fn changed() {
    if let Some(pb) = crate::player::get() {
        let mut p = pb.borrow_mut();
        p.reopen_output();
        p.sync_volume();
        p.apply_dsp();
        p.queue_upcoming();
    }
}

pub fn wire(ui: &MainWindow) {
    refresh_devices();
    ui.on_open_output(|| {
        if let Some(ui) = crate::ui::app().and_then(|a| a.borrow().ui.upgrade()) {
            fill_picker(&ui);
            ui.set_output_open(!ui.get_output_open());
        }
    });
    ui.on_pick_device(|i| {
        let id = if i <= 0 { None } else { DEVICES.with(|d| d.borrow().get(i as usize - 1).map(|x| x.id.clone())) };
        if let Some(app) = crate::ui::app() {
            let mut a = app.borrow_mut();
            a.cfg.device = id;
            a.cfg.save();
        }
        changed();
        if let Some(ui) = crate::ui::app().and_then(|a| a.borrow().ui.upgrade()) {
            fill_picker(&ui);
        }
    });
    ui.on_set_bit_perfect(|on| {
        if let Some(app) = crate::ui::app() {
            let mut a = app.borrow_mut();
            a.cfg.bit_perfect = on;
            a.cfg.save();
        }
        changed();
        if let Some(ui) = crate::ui::app().and_then(|a| a.borrow().ui.upgrade()) {
            fill_picker(&ui);
        }
    });
    let _ = ui.as_weak();
}
