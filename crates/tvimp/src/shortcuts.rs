//! Keyboard shortcuts: actions with default keys, overridable in the settings (`Config::shortcuts`).

use std::cell::RefCell;
use std::rc::Rc;

use slint::platform::Key;
use slint::SharedString;

use crate::ui::App;

/// (action id, description, default key)
pub const ACTIONS: &[(&str, &str, &str)] = &[
    ("play-pause", "Play / pause", "Space"),
    ("nav-home", "Home", "Ctrl+0"),
    ("nav-library", "Library", "Ctrl+1"),
    ("nav-queue", "Queue", "Ctrl+2"),
    ("nav-albums", "Albums", "Ctrl+3"),
    ("nav-artists", "Artists", "Ctrl+4"),
    ("nav-smart", "Smart lists", "Ctrl+5"),
    ("nav-wrapped", "Wrapped", "Ctrl+6"),
    ("next", "Next track", "Ctrl+Right"),
    ("prev", "Previous track (restart after 3 s)", "Ctrl+Left"),
    ("seek-fwd", "Forward 5 s", "Right"),
    ("seek-back", "Back 5 s", "Left"),
    ("seek-fwd-long", "Forward 30 s", "Shift+Right"),
    ("seek-back-long", "Back 30 s", "Shift+Left"),
    ("vol-up", "Volume up", "Up"),
    ("vol-down", "Volume down", "Down"),
    ("mute", "Mute", "M"),
    ("shuffle", "Shuffle", "S"),
    ("repeat", "Repeat: off / all / one", "R"),
    ("search", "Search", "Ctrl+K"),
    ("search-alt", "Search (alternative)", "Ctrl+F"),
    ("fullscreen", "Full-screen player", "F"),
    ("mini", "Mini player", "Ctrl+M"),
    ("sound", "Sound deck and equalizer", "E"),
    ("bg-vis", "Background visualizer", "V"),
    ("view-cards", "Cards view", "Alt+1"),
    ("view-list", "List view", "Alt+2"),
    ("view-compact", "Compact view", "Alt+3"),
    ("pin", "Pin / unpin this folder", "Ctrl+D"),
    ("up", "Go to the parent folder", "Backspace"),
    ("back", "Back", "Alt+Left"),
    ("forward", "Forward", "Alt+Right"),
    ("rescan", "Rescan the library", "F5"),
    ("love", "Like / unlike the playing track", "L"),
    ("help", "Keyboard shortcuts", "F1"),
    ("settings", "Settings", "Ctrl+,"),
    ("close", "Close the open panel", "Escape"),
];

fn key_name(text: &str) -> Option<String> {
    let specials: [(Key, &str); 20] = [
        (Key::Space, "Space"),
        (Key::LeftArrow, "Left"),
        (Key::RightArrow, "Right"),
        (Key::UpArrow, "Up"),
        (Key::DownArrow, "Down"),
        (Key::Return, "Enter"),
        (Key::Escape, "Escape"),
        (Key::Backspace, "Backspace"),
        (Key::Delete, "Delete"),
        (Key::Tab, "Tab"),
        (Key::Home, "Home"),
        (Key::End, "End"),
        (Key::PageUp, "PageUp"),
        (Key::PageDown, "PageDown"),
        (Key::F1, "F1"),
        (Key::F2, "F2"),
        (Key::F3, "F3"),
        (Key::F5, "F5"),
        (Key::F11, "F11"),
        (Key::F12, "F12"),
    ];
    for (k, n) in specials {
        if SharedString::from(k).as_str() == text {
            return Some(n.to_string());
        }
    }
    let mut chars = text.chars();
    let c = chars.next()?;
    if chars.next().is_some() || c.is_control() {
        return None;
    }
    // modifier presses alone arrive as private-use characters
    if ('\u{e000}'..='\u{f8ff}').contains(&c) {
        return None;
    }
    Some(c.to_uppercase().collect())
}

/// "Ctrl+Shift+K" for a key event; `None` for keys that cannot be bound.
pub fn combo(text: &str, ctrl: bool, shift: bool, alt: bool) -> Option<String> {
    let k = key_name(text)?;
    let mut s = String::new();
    if ctrl {
        s.push_str("Ctrl+");
    }
    if alt {
        s.push_str("Alt+");
    }
    // a shifted character already says so ("?" vs "/"), only named keys keep "Shift+"
    if shift && k.chars().count() > 1 {
        s.push_str("Shift+");
    }
    s.push_str(&k);
    Some(s)
}

pub fn binding(cfg: &crate::config::Config, action: &str) -> String {
    cfg.shortcuts
        .iter()
        .find(|(a, _)| a == action)
        .map(|(_, k)| k.clone())
        .or_else(|| ACTIONS.iter().find(|(a, _, _)| *a == action).map(|(_, _, k)| k.to_string()))
        .unwrap_or_default()
}

pub fn handle(app: &Rc<RefCell<App>>, text: &str, ctrl: bool, shift: bool, alt: bool) -> bool {
    let Some(c) = combo(text, ctrl, shift, alt) else { return false };
    // the shortcut editor is listening for a new key
    if crate::settings::capture_key(&c) {
        return true;
    }
    // with tracks selected, the arrows move the selection (Shift extends it), Enter plays, Escape lets go
    if list_keys(app, &c) {
        return true;
    }
    // typing starts a search: a letter or digit with no shortcut goes straight to the search field; one with a
    // shortcut waits 200 ms, and a second character in that time means typing (the shortcut is dropped)
    let typed = !ctrl && !alt && text.chars().count() == 1 && text.chars().next().is_some_and(|ch| ch.is_alphanumeric());
    if typed && type_to_search(app, text, &c) {
        return true;
    }
    let action = {
        let a = app.borrow();
        ACTIONS.iter().map(|(id, _, _)| *id).find(|id| binding(&a.cfg, id).eq_ignore_ascii_case(&c) || (*id == "help" && c == "?"))
    };
    let Some(action) = action else { return false };
    run(app, action);
    true
}

thread_local! {
    /// A single-letter shortcut waiting 200 ms to see whether the user is typing: (its character, its action).
    static PENDING: RefCell<Option<(String, &'static str)>> = const { RefCell::new(None) };
    static PENDING_TIMER: slint::Timer = slint::Timer::default();
}

fn start_search(app: &Rc<RefCell<App>>, text: &str) {
    let ui = app.borrow().ui.upgrade();
    if let Some(ui) = ui {
        ui.invoke_search_type(text.into());
    }
}

/// True when the key went to the search (now or after the wait).
fn type_to_search(app: &Rc<RefCell<App>>, text: &str, combo: &str) -> bool {
    // only in the library window (not over the full-screen player, settings or a dialog)
    let busy = app.borrow().ui.upgrade().is_none_or(|u| u.get_fs_open() || u.get_settings_open() || u.get_dlg_open() || u.get_props_open());
    if busy {
        return false;
    }
    // a second character while a shortcut waits: the user is typing
    if let Some((first, _)) = PENDING.with(|p| p.borrow_mut().take()) {
        PENDING_TIMER.with(slint::Timer::stop);
        start_search(app, &format!("{first}{text}"));
        return true;
    }
    let action = {
        let a = app.borrow();
        ACTIONS.iter().map(|(id, _, _)| *id).find(|id| binding(&a.cfg, id).eq_ignore_ascii_case(combo))
    };
    match action {
        None => {
            start_search(app, text);
            true
        }
        Some(action) => {
            PENDING.with(|p| *p.borrow_mut() = Some((text.to_string(), action)));
            let weak = Rc::downgrade(app);
            PENDING_TIMER.with(|t| {
                t.start(slint::TimerMode::SingleShot, std::time::Duration::from_millis(200), move || {
                    let Some((_, action)) = PENDING.with(|p| p.borrow_mut().take()) else { return };
                    if let Some(app) = weak.upgrade() {
                        run(&app, action);
                    }
                })
            });
            true
        }
    }
}

fn list_keys(app: &Rc<RefCell<App>>, c: &str) -> bool {
    if c == "Ctrl+A" {
        app.borrow_mut().select_all();
        return true;
    }
    if !app.borrow().has_selection() {
        return false;
    }
    let (cards, cols) = {
        let a = app.borrow();
        (a.cards_view(), a.columns() as i64)
    };
    let step = |d: i64, shift: bool| app.borrow_mut().move_cursor(d, shift);
    match c {
        "Up" => step(if cards { -cols } else { -1 }, false),
        "Down" => step(if cards { cols } else { 1 }, false),
        "Shift+Up" => step(if cards { -cols } else { -1 }, true),
        "Shift+Down" => step(if cards { cols } else { 1 }, true),
        // in the card grid left / right move too (in lists they keep seeking)
        "Left" if cards => step(-1, false),
        "Right" if cards => step(1, false),
        "Home" => step(-1_000_000, false),
        "End" => step(1_000_000, false),
        "Enter" => {
            let sel = app.borrow().selected_tracks();
            match sel.len() {
                0 => return false,
                1 => crate::player::play_from_view(sel[0]),
                _ => {
                    if let Some(pb) = crate::player::get() {
                        pb.borrow_mut().play_list(sel, 0, Some(false));
                    }
                }
            }
            true
        }
        "Escape" => {
            app.borrow_mut().clear_selection();
            true
        }
        // the queue: Delete takes the selected rows out of it (never the files)
        "Delete" if app.borrow().mode == crate::ui::Mode::Queue => {
            // places in the play order, last first (so the earlier ones stay where they are)
            let mut at: Vec<usize> = {
                let a = app.borrow();
                a.selected.iter().map(|r| a.queue_pos(*r)).collect()
            };
            at.sort_unstable_by(|x, y| y.cmp(x));
            if let Some(pb) = crate::player::get() {
                let mut p = pb.borrow_mut();
                for r in at {
                    p.remove_at(r);
                }
            }
            app.borrow_mut().show_queue(false);
            true
        }
        _ => false,
    }
}

pub fn run(app: &Rc<RefCell<App>>, action: &str) {
    let ui = app.borrow().ui.upgrade();
    let pb = crate::player::get();
    let with_pb = |f: &dyn Fn(&mut crate::player::Playback)| {
        if let Some(p) = &pb {
            f(&mut p.borrow_mut());
        }
    };
    match action {
        "play-pause" => with_pb(&|p| p.toggle()),
        // Back closes what is on top first (full-screen player, settings), then goes back in the history
        "settings" => crate::settings::open(0),
        "back" => {
            let (fs, settings) = ui.as_ref().map_or((false, false), |u| (u.get_fs_open(), u.get_settings_open()));
            if fs {
                crate::fullscreen::toggle(false);
            } else if settings {
                if let Some(u) = &ui {
                    u.invoke_settings_close();
                }
            } else {
                app.borrow_mut().go_back();
            }
        }
        "forward" => app.borrow_mut().go_forward(),
        "nav-home" | "nav-library" | "nav-queue" | "nav-albums" | "nav-artists" | "nav-smart" | "nav-wrapped" => {
            let n = match action {
                "nav-home" => 7,
                "nav-library" => 1,
                "nav-queue" => 2,
                "nav-albums" => 3,
                "nav-artists" => 4,
                "nav-wrapped" => 6,
                _ => 5,
            };
            if let Some(ui) = &ui {
                ui.invoke_nav(n);
            }
        }
        "next" => with_pb(&|p| p.next(true)),
        "prev" => with_pb(&|p| p.prev()),
        "seek-fwd" => with_pb(&|p| p.seek_by(5.0)),
        "seek-back" => with_pb(&|p| p.seek_by(-5.0)),
        "seek-fwd-long" => with_pb(&|p| p.seek_by(30.0)),
        "seek-back-long" => with_pb(&|p| p.seek_by(-30.0)),
        "vol-up" | "vol-down" => {
            let v = app.borrow().cfg.volume + if action == "vol-up" { 0.05 } else { -0.05 };
            with_pb(&|p| p.set_volume(v));
        }
        "mute" => with_pb(&|p| p.toggle_mute()),
        "shuffle" => with_pb(&|p| p.toggle_shuffle()),
        "repeat" => with_pb(&|p| p.cycle_repeat()),
        "search" | "search-alt" => {
            if let Some(ui) = &ui {
                ui.invoke_focus_search();
            }
        }
        "fullscreen" | "sound" => crate::fullscreen::toggle(action == "sound"),
        "mini" => crate::mini::toggle(),
        "bg-vis" => crate::visual::toggle_bg(),
        "view-cards" => app.borrow_mut().set_view(0),
        "view-list" => app.borrow_mut().set_view(1),
        "view-compact" => app.borrow_mut().set_view(2),
        "pin" => {
            let mode = app.borrow().mode.clone();
            if let crate::ui::Mode::Folder(p) = mode {
                app.borrow_mut().toggle_pin(&p);
            }
        }
        "up" => {
            let mode = app.borrow().mode.clone();
            if let crate::ui::Mode::Folder(p) = mode {
                let is_root = app.borrow().cfg.roots.contains(&p);
                if let (false, Some(parent)) = (is_root, p.parent()) {
                    app.borrow_mut().show_folder(parent, true);
                }
            }
        }
        "rescan" => {
            let a = app.borrow();
            a.scanner.rescan(a.cfg.roots.clone());
            a.toast("Rescanning the library");
        }
        "help" => crate::settings::open(3),
        "love" => crate::player::toggle_love(),
        "close" => {
            if let Some(ui) = &ui {
                if ui.get_menu_open() {
                    ui.set_menu_open(false);
                } else if ui.get_fs_open() {
                    crate::fullscreen::toggle(false);
                } else if ui.get_settings_open() {
                    ui.set_settings_open(false);
                }
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn combos() {
        assert_eq!(combo("k", true, false, false).as_deref(), Some("Ctrl+K"));
        assert_eq!(combo(" ", false, false, false).as_deref(), Some("Space"));
        assert_eq!(combo("?", false, true, false).as_deref(), Some("?"));
        let right: SharedString = Key::RightArrow.into();
        assert_eq!(combo(&right, false, true, false).as_deref(), Some("Shift+Right"));
    }
}
