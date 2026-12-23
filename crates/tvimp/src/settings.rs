//! The settings page (playback, library, system, about) and the keyboard-shortcuts page with rebinding.

use std::cell::RefCell;

use slint::{ModelRc, SharedString, VecModel};

use crate::{MainWindow, ShortcutRow};

thread_local! {
    /// The action whose new key the shortcut editor is waiting for.
    static CAPTURING: RefCell<Option<String>> = const { RefCell::new(None) };
}

fn window() -> Option<MainWindow> {
    crate::ui::app().and_then(|a| a.borrow().ui.upgrade())
}

/// What a shortcut belongs to, for the page's groups.
fn group(id: &str) -> &'static str {
    match id {
        "play-pause" | "next" | "prev" | "seek-fwd" | "seek-back" | "seek-fwd-long" | "seek-back-long" | "vol-up" | "vol-down" | "mute" | "shuffle"
        | "repeat" => "Playback",
        "nav-library" | "nav-queue" | "nav-albums" | "nav-artists" | "nav-smart" | "nav-wrapped" | "search" | "search-alt" | "up" | "back" | "forward" | "pin" => "Find your way",
        "view-cards" | "view-list" | "view-compact" | "fullscreen" | "sound" | "bg-vis" => "Views",
        _ => "App",
    }
}

/// Opens the page: 0 playback, 1 library, 2 system, 3 shortcuts, 4 about.
pub fn open(page: i32) {
    let Some(ui) = window() else { return };
    fill(&ui);
    ui.set_settings_page(page);
    ui.set_settings_open(true);
}

/// The shortcut rows and the library folders.
pub fn fill(ui: &MainWindow) {
    let Some(app) = crate::ui::app() else { return };
    let a = app.borrow();
    // grouped, each group under its heading row
    let mut rows: Vec<ShortcutRow> = Vec::new();
    for g in ["Playback", "Find your way", "Views", "App"] {
        rows.push(ShortcutRow { header: true, label: g.into(), ..Default::default() });
        for (id, label, default) in crate::shortcuts::ACTIONS.iter().filter(|(id, _, _)| group(id) == g) {
            let key = crate::shortcuts::binding(&a.cfg, id);
            let keys: Vec<SharedString> = key.split('+').filter(|k| !k.is_empty()).map(SharedString::from).collect();
            rows.push(ShortcutRow {
                header: false,
                id: (*id).into(),
                label: (*label).into(),
                keys: ModelRc::new(VecModel::from(keys)),
                changed: key != *default,
            });
        }
    }
    ui.set_shortcuts(ModelRc::new(VecModel::from(rows)));
    let roots: Vec<SharedString> = a.cfg.roots.iter().map(|r| SharedString::from(r.to_string_lossy().as_ref())).collect();
    ui.set_roots_list(ModelRc::new(VecModel::from(roots)));
    ui.set_capturing(CAPTURING.with(|c| c.borrow().clone()).unwrap_or_default().into());
    // the loudness switches are off limits only in bit-perfect mode
    ui.set_bit_perfect(a.cfg.bit_perfect);
    ui.set_still_cover(a.cfg.still_cover);
    ui.set_close_to_tray(a.cfg.close_to_tray);
    ui.set_autoplay(a.cfg.autoplay);
    ui.set_update_auto(a.cfg.update_check);
    ui.set_on_top(a.cfg.on_top);
        {
        ui.set_explorer_menu_on(crate::desktop::explorer_menu_on());
        ui.set_is_default_player(crate::desktop::is_default_player());
    }
    crate::visual::show(ui, &a.cfg);
    ui.set_discord_on(a.cfg.discord);
    ui.set_discord_app_id(a.cfg.discord_app_id.clone().into());
    ui.set_discord_covers(a.cfg.discord_covers);
    ui.set_lastfm_on(a.cfg.lastfm);
    ui.set_lastfm_key(a.cfg.lastfm_key.clone().into());
    ui.set_lastfm_secret(a.cfg.lastfm_secret.clone().into());
    ui.set_lastfm_user(a.cfg.lastfm_user.clone().into());
}

/// Changes one setting, saves, and refreshes the page (and what follows the setting).
fn change(f: impl FnOnce(&mut crate::config::Config), refill: bool) {
    let Some(app) = crate::ui::app() else { return };
    {
        let mut a = app.borrow_mut();
        f(&mut a.cfg);
        a.cfg.save();
    }
    if refill {
        if let Some(ui) = window() {
            fill(&ui);
        }
    }
    crate::integrations::settings_changed();
}

/// The shortcut editor is waiting for a key: it takes this one (Escape cancels). The action that had the key before
/// gets the old key of this one, so nothing is lost.
pub fn capture_key(combo: &str) -> bool {
    let Some(id) = CAPTURING.with(|c| c.borrow().clone()) else { return false };
    CAPTURING.with(|c| *c.borrow_mut() = None);
    let Some(app) = crate::ui::app() else { return true };
    if combo != "Escape" {
        let mut a = app.borrow_mut();
        let old = crate::shortcuts::binding(&a.cfg, &id);
        let other = crate::shortcuts::ACTIONS.iter().map(|(x, _, _)| *x).find(|x| *x != id && crate::shortcuts::binding(&a.cfg, x).eq_ignore_ascii_case(combo));
        set_binding(&mut a.cfg, &id, combo);
        let note = other.map(|o| {
            set_binding(&mut a.cfg, o, &old);
            let label = crate::shortcuts::ACTIONS.iter().find(|(x, _, _)| *x == o).map_or(o, |(_, l, _)| *l);
            format!("{combo} was on \u{201c}{label}\u{201d}: it now has {old}")
        });
        a.cfg.save();
        drop(a);
        if let Some(n) = note {
            app.borrow().toast(&n);
        }
    }
    if let Some(ui) = window() {
        fill(&ui);
    }
    true
}

fn set_binding(cfg: &mut crate::config::Config, id: &str, key: &str) {
    cfg.shortcuts.retain(|(a, _)| a != id);
    let default = crate::shortcuts::ACTIONS.iter().find(|(a, _, _)| *a == id).map(|(_, _, k)| *k).unwrap_or("");
    if key != default {
        cfg.shortcuts.push((id.to_string(), key.to_string()));
    }
}

pub fn wire(ui: &MainWindow) {
    ui.on_open_settings(|| open(0));
    ui.on_open_shortcuts(|| open(3));
    ui.on_settings_close(|| {
        CAPTURING.with(|c| *c.borrow_mut() = None);
        if let Some(ui) = window() {
            ui.set_capturing("".into());
            ui.set_settings_open(false);
        }
    });
    ui.on_shortcut_change(|id| {
        // an empty id cancels the waiting
        CAPTURING.with(|c| *c.borrow_mut() = (!id.is_empty()).then(|| id.to_string()));
        if let Some(ui) = window() {
            ui.set_capturing(id);
        }
    });
    ui.on_shortcut_reset(|id| {
        let Some(app) = crate::ui::app() else { return };
        {
            let mut a = app.borrow_mut();
            if id.is_empty() {
                a.cfg.shortcuts.clear();
            } else {
                a.cfg.shortcuts.retain(|(x, _)| x.as_str() != id.as_str());
            }
            a.cfg.save();
        }
        if let Some(ui) = window() {
            fill(&ui);
        }
    });
    ui.on_remove_root_at(|i| {
        let Some(app) = crate::ui::app() else { return };
        let path = app.borrow().cfg.roots.get(i as usize).cloned();
        if let Some(p) = path {
            app.borrow_mut().remove_root(&p);
        }
        if let Some(ui) = window() {
            fill(&ui);
        }
    });
    ui.on_rescan_library(|| {
        if let Some(app) = crate::ui::app() {
            let a = app.borrow();
            a.scanner.rescan(a.cfg.roots.clone());
            a.toast("Rescanning the library");
        }
    });
    ui.on_out_close_to_tray(|v| {
        if let Some(app) = crate::ui::app() {
            let mut a = app.borrow_mut();
            a.cfg.close_to_tray = v;
            a.cfg.save();
        }
                crate::desktop::set_tray(v);
        if let Some(ui) = window() {
            ui.set_close_to_tray(v);
        }
    });
    ui.on_update_check(|| crate::update::check_now(false));
    ui.on_update_install(crate::update::install_found);
    ui.on_update_auto_set(|v| {
        if let Some(app) = crate::ui::app() {
            let mut a = app.borrow_mut();
            a.cfg.update_check = v;
            a.cfg.save();
        }
        if let Some(ui) = window() {
            ui.set_update_auto(v);
        }
    });
    ui.on_out_autoplay(|v| {
        if let Some(app) = crate::ui::app() {
            let mut a = app.borrow_mut();
            a.cfg.autoplay = v;
            a.cfg.save();
        }
        if let Some(ui) = window() {
            ui.set_autoplay(v);
        }
    });
    ui.on_out_on_top(|v| {
        if let Some(app) = crate::ui::app() {
            let mut a = app.borrow_mut();
            a.cfg.on_top = v;
            a.cfg.save();
        }
        if let Some(ui) = window() {
                        crate::handover::set_on_top(&ui, v);
            ui.set_on_top(v);
        }
    });
        ui.on_sys_explorer_menu(|v| {
        let ok = crate::desktop::set_explorer_menu(v);
        if let Some(app) = crate::ui::app() {
            let a = app.borrow();
            a.toast(match (ok, v) {
                (true, true) if cfg!(windows) => "Explorer menu added (Windows 11: under Show more options)",
                (true, true) => "Added to Dolphin's menu",
                (true, false) => "Menu removed",
                (false, _) => "The system refused the change",
            });
        }
        if let Some(ui) = window() {
            ui.set_explorer_menu_on(crate::desktop::explorer_menu_on());
        }
    });
        ui.on_sys_make_default(|| {
        if !crate::desktop::make_default() {
            if let Some(app) = crate::ui::app() {
                app.borrow().toast("The system refused the registration");
            }
            return;
        }
        // Windows asks in its own window: the row follows once the user picks TVIMP there (checked for 2 min)
        let started = std::time::Instant::now();
        let timer = std::rc::Rc::new(slint::Timer::default());
        let t2 = timer.clone();
        timer.start(slint::TimerMode::Repeated, std::time::Duration::from_secs(1), move || {
            let yes = crate::desktop::is_default_player();
            if let Some(ui) = window() {
                ui.set_is_default_player(yes);
            }
            if yes || started.elapsed() > std::time::Duration::from_secs(120) {
                t2.stop();
            }
        });
        std::mem::forget(timer);
    });
    ui.on_out_light(crate::visual::set_light);
    ui.on_measure_smoothness(|| crate::perf::start(false));
    ui.on_out_still_cover(|v| {
        if let Some(app) = crate::ui::app() {
            let mut a = app.borrow_mut();
            a.cfg.still_cover = v;
            a.cfg.save();
        }
        if let Some(ui) = window() {
            ui.set_still_cover(v);
        }
    });
    ui.on_discord_toggle(|v| change(|c| c.discord = v, true));
    ui.on_discord_covers_toggle(|v| change(|c| c.discord_covers = v, true));
    // typed text: saved as it comes, the field keeps its own text (no refill while typing)
    ui.on_discord_app_id_edited(|t| change(|c| c.discord_app_id = t.trim().to_string(), false));
    ui.on_lastfm_toggle(|v| change(|c| c.lastfm = v, true));
    ui.on_lastfm_key_edited(|t| change(|c| c.lastfm_key = t.trim().to_string(), false));
    ui.on_lastfm_secret_edited(|t| change(|c| c.lastfm_secret = t.trim().to_string(), false));
    ui.on_lastfm_connect(|| {
        if window().is_some_and(|u| u.get_lastfm_waiting()) {
            crate::integrations::lastfm_finish();
        } else {
            crate::integrations::lastfm_connect();
        }
    });
    ui.on_lastfm_disconnect(|| {
        change(
            |c| {
                c.lastfm_session.clear();
                c.lastfm_user.clear();
            },
            true,
        );
        if let Some(ui) = window() {
            ui.set_lastfm_status("".into());
        }
    });
    ui.on_open_link(|url| {
        let _ = opener::open(url.as_str());
    });
}
