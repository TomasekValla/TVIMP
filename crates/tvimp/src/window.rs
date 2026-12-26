//! The main window's size and place: written down while TVIMP runs, the same again at the next start.

use std::time::Duration;

use slint::winit_030::WinitWindowAccessor;
use slint::ComponentHandle;

use crate::config::Config;
use crate::MainWindow;

/// Of a window that was never anything but maximized.
const SIZE: (u32, u32) = (1280, 800);

thread_local! {
    static LATER: slint::Timer = slint::Timer::default();
}

/// Before the window is shown the first time: its last size and place, maximized when it was (and at the very first
/// start). The size is always given: without one Slint resizes the window to its smallest comfortable size as it
/// appears, and that also ended the maximized state (a small window in the corner at every start).
pub fn restore(ui: &MainWindow, cfg: &Config) {
    let w = ui.window();
    match cfg.window.filter(|r| r.2 >= 400 && r.3 >= 300) {
        Some((x, y, width, height)) => {
            w.set_size(slint::PhysicalSize::new(width, height));
            if !std::env::var("TVIMP_WINDOW_POS").is_ok_and(|v| v.contains(',')) {
                w.set_position(slint::PhysicalPosition::new(x, y));
            }
        }
        None => w.set_size(slint::LogicalSize::new(SIZE.0 as f32, SIZE.1 as f32)),
    }
    if (cfg.maximized || cfg.window.is_none()) && std::env::var_os("TVIMP_NO_MAXIMIZE").is_none() {
        #[cfg(windows)]
        early::hold();
        w.set_maximized(true);
    }
}

/// winit shows a window that is created maximized for a moment, empty, hides it again, and shows it later in two steps
/// (its normal size, then maximized). It stays cloaked (invisible, but otherwise open) until that is over.
#[cfg(windows)]
mod early {
    use std::cell::Cell;

    use windows::core::BOOL;
    use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
    use windows::Win32::Graphics::Dwm::{DwmSetWindowAttribute, DWMWA_CLOAK};
    use windows::Win32::System::Threading::GetCurrentThreadId;
    use windows::Win32::UI::WindowsAndMessaging::{CallNextHookEx, IsWindowVisible, SetWindowsHookExW, UnhookWindowsHookEx, HCBT_MINMAX, HHOOK, SW_SHOWMAXIMIZED, WH_CBT};

    thread_local! {
        static HOOK: Cell<Option<HHOOK>> = const { Cell::new(None) };
        static CLOAKED: Cell<Option<HWND>> = const { Cell::new(None) };
    }

    fn cloak(hwnd: HWND, on: bool) -> bool {
        let v = BOOL::from(on);
        // SAFETY: a window of this thread and a BOOL that outlives the call
        unsafe { DwmSetWindowAttribute(hwnd, DWMWA_CLOAK, (&raw const v).cast(), size_of::<BOOL>() as u32) }.is_ok()
    }

    pub fn hold() {
        // SAFETY: a hook on this thread only, with a callback that lives as long as the program
        HOOK.with(|h| h.set(unsafe { SetWindowsHookExW(WH_CBT, Some(before), None, GetCurrentThreadId()) }.ok()));
    }

    fn unhook() {
        if let Some(h) = HOOK.with(|h| h.take()) {
            // SAFETY: set in `hold`, taken out only once
            let _ = unsafe { UnhookWindowsHookEx(h) };
        }
    }

    pub fn release() {
        unhook();
        if let Some(h) = CLOAKED.with(|c| c.take()) {
            cloak(h, false);
        }
    }

    /// Windows is about to maximize a window of this thread: the first one that is not on screen yet is the main one.
    unsafe extern "system" fn before(code: i32, w: WPARAM, l: LPARAM) -> LRESULT {
        let hwnd = HWND(w.0 as *mut _);
        // SAFETY: called by Windows with the arguments of a CBT hook
        unsafe {
            if code == HCBT_MINMAX as i32 && (l.0 & 0xffff) as i32 == SW_SHOWMAXIMIZED.0 && !IsWindowVisible(hwnd).as_bool() {
                unhook();
                if cloak(hwnd, true) {
                    CLOAKED.with(|c| c.set(Some(hwnd)));
                }
            }
            CallNextHookEx(None, code, w, l)
        }
    }
}

/// The window is open: it may be seen now (see `early`).
pub fn reveal() {
    #[cfg(windows)]
    early::release();
}

/// A window whose place is on no monitor any more (one was unplugged) comes to the main one.
pub fn bring_on_screen(ui: &MainWindow) {
    ui.window().with_winit_window(|w| {
        let Ok(at) = w.outer_position() else { return };
        if w.is_maximized() {
            return;
        }
        let size = w.outer_size();
        // enough of the title bar to take hold of
        let reachable = w.available_monitors().any(|m| {
            let (p, s) = (m.position(), m.size());
            let across = (at.x + size.width as i32).min(p.x + s.width as i32) - at.x.max(p.x);
            across >= 120 && at.y >= p.y - 10 && at.y <= p.y + s.height as i32 - 40
        });
        if let (false, Some(m)) = (reachable, w.primary_monitor().or_else(|| w.available_monitors().next())) {
            let (p, s) = (m.position(), m.size());
            let inner = w.inner_size();
            let fit = slint::winit_030::winit::dpi::PhysicalSize::new(inner.width.min(s.width * 9 / 10), inner.height.min(s.height * 8 / 10));
            let _ = w.request_inner_size(fit);
            w.set_outer_position(slint::winit_030::winit::dpi::PhysicalPosition::new(p.x + 40, p.y + 40));
        }
    });
}

/// It was moved, resized or maximized: written down once that is over.
pub fn changed() {
    LATER.with(|t| t.start(slint::TimerMode::SingleShot, Duration::from_millis(500), remember));
}

pub fn remember() {
    let Some(app) = crate::ui::app() else { return };
    let Ok(mut a) = app.try_borrow_mut() else { return changed() };
    let Some(ui) = a.ui.upgrade() else { return };
    let now = ui.window().with_winit_window(|w| {
        // minimized it has no size of its own
        if w.is_minimized().unwrap_or(false) {
            return None;
        }
        let monitor = w.current_monitor().map(|m| (m.position(), m.size(), m.scale_factor()));
        Some((w.is_maximized(), w.outer_position().ok(), w.inner_size(), monitor))
    });
    let Some((maximized, at, size, monitor)) = now.flatten() else { return };
    let c = &mut a.cfg;
    let before = (c.window, c.maximized);
    c.maximized = maximized;
    if !maximized {
        // Wayland does not tell where a window is
        let at = at.map(|p| (p.x, p.y)).or(c.window.map(|r| (r.0, r.1))).unwrap_or_default();
        c.window = Some((at.0, at.1, size.width, size.height));
    } else if let Some((p, s, scale)) = monitor {
        // the size it goes back to stays; maximized on another monitor, it opens on that one the next time
        let there = c.window.is_some_and(|r| {
            let (x, y) = (r.0 + r.2 as i32 / 2, r.1 + r.3 as i32 / 2);
            x >= p.x && x < p.x + s.width as i32 && y >= p.y && y < p.y + s.height as i32
        });
        if !there {
            let (width, height) = c.window.map_or(((SIZE.0 as f64 * scale) as u32, (SIZE.1 as f64 * scale) as u32), |r| (r.2, r.3));
            c.window = Some((p.x + 60, p.y + 60, width, height));
        }
    }
    if before != (c.window, c.maximized) {
        c.save();
    }
}
