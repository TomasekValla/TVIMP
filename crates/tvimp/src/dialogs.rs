//! In-window dialogs: a text prompt and a confirmation (drawn by app.slint, answered here).

use std::cell::RefCell;

type OnText = Box<dyn FnOnce(String)>;
type OnOk = Box<dyn FnOnce()>;

enum Pending {
    Text(OnText),
    Confirm(OnOk),
}

thread_local! {
    static PENDING: RefCell<Option<Pending>> = const { RefCell::new(None) };
}

fn window() -> Option<crate::MainWindow> {
    crate::ui::app().and_then(|a| a.borrow().ui.upgrade())
}

pub fn prompt(title: &str, label: &str, value: &str, ok: &str, danger: bool, on: impl FnOnce(String) + 'static) {
    let Some(ui) = window() else { return };
    PENDING.with(|p| *p.borrow_mut() = Some(Pending::Text(Box::new(on))));
    ui.set_dlg_title(title.into());
    ui.set_dlg_text(label.into());
    ui.set_dlg_value(value.into());
    ui.set_dlg_ok(ok.into());
    ui.set_dlg_danger(danger);
    ui.set_dlg_input(true);
    ui.set_dlg_suffix("".into());
    ui.set_dlg_open(true);
    ui.invoke_dlg_focus();
}

/// Grey text after the prompt's input (the extension that stays when renaming).
pub fn suffix(text: &str) {
    if let Some(ui) = window() {
        ui.set_dlg_suffix(text.into());
    }
}

pub fn confirm(title: &str, text: &str, ok: &str, danger: bool, on: impl FnOnce() + 'static) {
    let Some(ui) = window() else { return };
    PENDING.with(|p| *p.borrow_mut() = Some(Pending::Confirm(Box::new(on))));
    ui.set_dlg_title(title.into());
    ui.set_dlg_text(text.into());
    ui.set_dlg_ok(ok.into());
    ui.set_dlg_danger(danger);
    ui.set_dlg_input(false);
    ui.set_dlg_open(true);
}

pub fn wire(ui: &crate::MainWindow) {
    ui.on_dlg_accept(|value| {
        if let Some(ui) = window() {
            ui.set_dlg_open(false);
            ui.invoke_focus_main();
        }
        match PENDING.with(|p| p.borrow_mut().take()) {
            Some(Pending::Text(f)) => f(value.to_string()),
            Some(Pending::Confirm(f)) => f(),
            None => {}
        }
    });
    ui.on_dlg_cancel(|| {
        if let Some(ui) = window() {
            ui.set_dlg_open(false);
            ui.invoke_focus_main();
        }
        PENDING.with(|p| *p.borrow_mut() = None);
    });
}
