//! The background visualizer switch and light mode (the field itself is drawn by `fullscreen`).

use std::sync::atomic::{AtomicBool, Ordering};

use slint::ComponentHandle;

static LIGHT: AtomicBool = AtomicBool::new(false);

/// Light mode: nothing moves by itself (visualizers, the turning disc, the spectrum, the playing bars), so the window
/// is only redrawn when something happens.
pub fn light() -> bool {
    LIGHT.load(Ordering::Acquire)
}

/// Shows the settings of the effects (at the start and after a change).
pub fn show(ui: &crate::MainWindow, cfg: &crate::config::Config) {
    LIGHT.store(cfg.light, Ordering::Release);
    ui.global::<crate::PlayState>().set_light(cfg.light);
    let bg = cfg.bg_visualizer && !cfg.light;
    ui.set_bg_vis(bg);
    ui.global::<crate::Theme>().set_see_through(bg);
}

fn change(f: impl FnOnce(&mut crate::config::Config)) {
    let Some(app) = crate::ui::app() else { return };
    {
        let mut a = app.borrow_mut();
        f(&mut a.cfg);
        a.cfg.save();
        if let Some(ui) = a.ui.upgrade() {
            show(&ui, &a.cfg);
        }
    }
    crate::fullscreen::schedule();
    crate::sound::spectrum_schedule();
}

/// Something light mode keeps off was asked for: says so. True: it stays off.
pub fn refuse() -> bool {
    if light() {
        crate::player::toast("Light mode is on: Settings, System");
    }
    light()
}

pub fn toggle_bg() {
    if !refuse() {
        change(|c| c.bg_visualizer = !c.bg_visualizer);
    }
}

pub fn set_light(on: bool) {
    change(|c| c.light = on);
}
