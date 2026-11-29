//! The mini player window (`ui/mini.slint`): stays on top, mirrors the main window's now playing a few times a
//! second, and drives the player. Closing it only hides it; TVIMP keeps running.

use std::cell::RefCell;
use std::time::Duration;

use slint::ComponentHandle;

use crate::MiniPlayer;

thread_local! {
    static MINI: RefCell<Option<MiniPlayer>> = const { RefCell::new(None) };
    static SYNC: slint::Timer = slint::Timer::default();
    static OPEN: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn main_window() -> Option<crate::MainWindow> {
    crate::ui::app().and_then(|a| a.try_borrow().ok().and_then(|a| a.ui.upgrade()))
}

fn with_player(f: impl FnOnce(&mut crate::player::Playback)) {
    if let Some(pb) = crate::player::get() {
        f(&mut pb.borrow_mut());
    }
}

fn make() -> Option<MiniPlayer> {
    let m = MiniPlayer::new().ok()?;
    let weak = m.as_weak();
    m.on_drag(move || {
        if let Some(m) = weak.upgrade() {
            use slint::winit_030::WinitWindowAccessor;
            m.window().with_winit_window(|w| {
                let _ = w.drag_window();
            });
        }
    });
    m.on_toggle_play(|| with_player(|p| p.toggle()));
    m.on_next(|| with_player(|p| p.next(true)));
    m.on_prev(|| with_player(|p| p.prev()));
    m.on_love(crate::player::toggle_love);
    m.on_open_main(|| {
        close();
        #[cfg(windows)]
        crate::desktop::show_window();
    });
    m.on_close(close);
    m.window().on_close_requested(|| {
        close();
        slint::CloseRequestResponse::HideWindow
    });
    Some(m)
}

/// Copies the main window's now playing into the mini player.
fn sync() {
    let Some(ui) = main_window() else { return };
    MINI.with(|m| {
        let m = m.borrow();
        let Some(m) = m.as_ref() else { return };
        let np = ui.get_np();
        m.set_has_track(ui.get_has_track());
        if m.get_track_title() != np.title {
            m.set_track_title(np.title.clone());
            m.set_art(np.art.clone());
        }
        let who = if np.artist.is_empty() { np.genre.clone() } else { np.artist.clone() };
        if m.get_track_artist() != who {
            m.set_track_artist(who);
        }
        let has = ui.get_np_has_cover();
        if m.get_has_cover() != has || has && m.get_cover() != ui.get_np_cover() {
            m.set_cover(ui.get_np_cover());
            m.set_has_cover(has);
        }
        m.set_playing(ui.get_playing());
        m.set_position(ui.get_position());
        m.set_loved(ui.get_np_loved());
    });
}

/// Opens the mini player (or closes it when it is open).
pub fn toggle() {
    if OPEN.with(|o| o.get()) {
        close();
        return;
    }
    let made = MINI.with(|m| {
        let mut m = m.borrow_mut();
        if m.is_none() {
            *m = make();
        }
        m.is_some()
    });
    if !made {
        return;
    }
    OPEN.with(|o| o.set(true));
    sync();
    MINI.with(|m| {
        if let Some(m) = m.borrow().as_ref() {
            let _ = m.show();
        }
    });
    SYNC.with(|t| t.start(slint::TimerMode::Repeated, Duration::from_millis(200), sync));
    // the real window exists a moment after show: then it goes on top, bottom right of the main window's monitor
    let monitor = main_window().and_then(|ui| {
        use slint::winit_030::WinitWindowAccessor;
        ui.window().with_winit_window(|w| w.current_monitor()).flatten()
    });
    slint::Timer::single_shot(Duration::from_millis(60), move || {
        MINI.with(|m| {
            let m = m.borrow();
            let Some(m) = m.as_ref() else { return };
            use slint::winit_030::winit::window::WindowLevel;
            use slint::winit_030::WinitWindowAccessor;
            m.window().with_winit_window(|w| {
                w.set_window_level(WindowLevel::AlwaysOnTop);
                if let Some(mon) = monitor.clone().or_else(|| w.current_monitor()) {
                    let (mp, ms, ws) = (mon.position(), mon.size(), w.outer_size());
                    let scale = mon.scale_factor();
                    let x = mp.x + ms.width as i32 - ws.width as i32 - (24.0 * scale) as i32;
                    let y = mp.y + ms.height as i32 - ws.height as i32 - (72.0 * scale) as i32;
                    w.set_outer_position(slint::winit_030::winit::dpi::PhysicalPosition::new(x, y));
                }
            });
        });
    });
}

pub fn close() {
    OPEN.with(|o| o.set(false));
    SYNC.with(|t| t.stop());
    MINI.with(|m| {
        if let Some(m) = m.borrow().as_ref() {
            let _ = m.hide();
        }
    });
}
