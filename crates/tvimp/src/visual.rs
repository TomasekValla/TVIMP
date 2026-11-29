//! The background visualizer switch (the field itself is drawn by `fullscreen`).

use slint::ComponentHandle;

pub fn toggle_bg() {
    let Some(app) = crate::ui::app() else { return };
    let mut a = app.borrow_mut();
    a.cfg.bg_visualizer = !a.cfg.bg_visualizer;
    a.cfg.save();
    if let Some(ui) = a.ui.upgrade() {
        ui.set_bg_vis(a.cfg.bg_visualizer);
        ui.global::<crate::Theme>().set_see_through(a.cfg.bg_visualizer);
    }
    drop(a);
    crate::fullscreen::schedule();
}
