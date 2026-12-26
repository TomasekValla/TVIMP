//! Smooth scrolling for every list of the window (library, Up next, settings, the full screen panel), the way the
//! naTiVeFS windows and browsers do it: each wheel notch moves a target 100 px on, and the shown position glides there
//! on an ease-out curve (fast at once, then settling, 230 ms). A new notch starts a new glide from where the list is
//! right now, so the list answers the very next frame.
//!
//! The glide is stepped right before every frame the window draws, and evaluated at the moment that frame reaches the
//! screen (the next vertical blank of the monitor, from the compositor's timing): frames that start a little early or
//! late still show exactly where the list should be when they are seen, so the motion is even at 240 Hz.
//! Middle-button autoscroll is stepped here too (by the real time between frames, not by a timer).
//!
//! The same hook records frames for the wheel benchmark (see `snapshot.rs`).

use std::cell::{Cell, RefCell};
use std::time::{Duration, Instant};

use slint::ComponentHandle;

use crate::MainWindow;

/// How long one glide takes.
const GLIDE: f64 = 0.230;

/// How the shown position follows its target (the benchmark compares them; the app uses `Mode::Vsync`).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Mode {
    /// Critically damped spring (what TVIMP used before: soft start, so the first frames barely move).
    Spring,
    /// The ease-out glide evaluated when the frame starts (what Slint's `animate` and naTiVeFS do).
    Curve,
    /// The ease-out glide evaluated at the moment the frame will be on screen.
    Vsync,
    /// `Vsync`, and the frames are paced by the monitor: each starts right after a vertical blank, one per refresh
    /// (Slint wakes every 4.0 ms, a 240 Hz monitor every 4.17 ms: some refreshes got two frames, the next none).
    Paced,
}

thread_local! {
    static MODE: Cell<Mode> = Cell::new(match std::env::var("TVIMP_SCROLL").as_deref() {
        Ok("spring") => Mode::Spring,
        Ok("curve") => Mode::Curve,
        Ok("vsync") => Mode::Vsync,
        Ok("paced") => Mode::Paced,
        // the pacing needs the monitor's timing from Windows; elsewhere the compositor paces the frames
        _ if !cfg!(windows) => Mode::Vsync,
        _ => Mode::Paced,
    });
}

pub fn set_mode(m: Mode) {
    MODE.with(|c| c.set(m));
}

/// The ease-out curve of naTiVeFS: cubic-bezier(0.2, 0.7, 0.3, 1).
fn ease(p: f64) -> f64 {
    if p <= 0.0 {
        return 0.0;
    }
    if p >= 1.0 {
        return 1.0;
    }
    let (x1, y1, x2, y2) = (0.2, 0.7, 0.3, 1.0);
    let bx = |s: f64| 3.0 * (1.0 - s) * (1.0 - s) * s * x1 + 3.0 * (1.0 - s) * s * s * x2 + s * s * s;
    let by = |s: f64| 3.0 * (1.0 - s) * (1.0 - s) * s * y1 + 3.0 * (1.0 - s) * s * s * y2 + s * s * s;
    // x(s) rises monotonically: bisection finds the curve parameter of this time
    let (mut lo, mut hi) = (0.0f64, 1.0f64);
    for _ in 0..40 {
        let mid = (lo + hi) / 2.0;
        if bx(mid) < p {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    by((lo + hi) / 2.0)
}

/// One scrolled list: where it is, where it goes.
#[derive(Default)]
struct Glide {
    from: f64,
    to: f64,
    start: Option<Instant>,
    /// what was last written to the window (anything else there was set by the UI itself and wins)
    shown: f64,
    // the spring of `Mode::Spring`
    pos: f64,
    vel: f64,
}

impl Glide {
    fn at(&self, t: Instant) -> f64 {
        match self.start {
            Some(s) => {
                let p = t.saturating_duration_since(s).as_secs_f64() / GLIDE;
                self.from + (self.to - self.from) * ease(p)
            }
            None => self.to,
        }
    }

    /// One frame: `now` is when it starts, `seen` when it will be on screen. Returns the position and whether it
    /// still moves.
    fn step(&mut self, target: f64, shown_now: f64, now: Instant, seen: Instant, dt: f64, mode: Mode) -> (f64, bool) {
        // the UI put the list somewhere itself (a new page at the top): start from there
        if (shown_now - self.shown).abs() > 0.5 {
            *self = Glide { from: shown_now, to: shown_now, shown: shown_now, pos: shown_now, ..Default::default() };
        }
        if mode == Mode::Spring {
            const OMEGA: f64 = 24.0;
            let mut left = dt.min(0.1);
            while left > 0.0 {
                let h = left.min(1.0 / 480.0);
                let acc = OMEGA * OMEGA * (target - self.pos) - 2.0 * OMEGA * self.vel;
                self.vel += acc * h;
                self.pos += self.vel * h;
                left -= h;
            }
            if (target - self.pos).abs() < 0.25 && self.vel.abs() < 4.0 {
                self.pos = target;
                self.vel = 0.0;
            }
            self.to = target;
            self.start = None;
            self.shown = self.pos;
            return (self.pos, self.pos != target);
        }
        if (target - self.to).abs() > 0.001 {
            // a new notch: a new glide from where the list is at this moment
            self.from = self.at(now);
            self.to = target;
            self.start = Some(now);
        }
        let mut p = self.at(seen);
        let moving = self.start.is_some_and(|s| seen.saturating_duration_since(s).as_secs_f64() < GLIDE);
        if !moving {
            self.start = None;
            p = self.to;
        }
        self.pos = p;
        self.vel = 0.0;
        self.shown = p;
        (p, moving)
    }

    /// Jumps (autoscroll, or a new page at the top).
    fn jump(&mut self, to: f64) {
        *self = Glide { from: to, to, shown: to, pos: to, ..Default::default() };
    }
}

#[derive(Default)]
struct State {
    last: Option<Instant>,
    lists: [Glide; 4],
    /// the frames of the wheel benchmark: (start, seen, library position, end)
    rec: Option<Vec<(Instant, Instant, f64, Option<Instant>)>>,
}

thread_local! {
    static STATE: RefCell<State> = RefCell::new(State::default());
}

/// When a frame started now will be on screen: the first vertical blank of the monitor after it is drawn (about 1.5
/// ms), from the compositor's timing. Without that timing: now.
#[cfg(windows)]
fn seen_at(now: Instant) -> Instant {
    use windows::Win32::Graphics::Dwm::{DwmGetCompositionTimingInfo, DWM_TIMING_INFO};
    use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
    let mut info = DWM_TIMING_INFO { cbSize: std::mem::size_of::<DWM_TIMING_INFO>() as u32, ..Default::default() };
    let (mut qpc, mut freq) = (0i64, 0i64);
    unsafe {
        if DwmGetCompositionTimingInfo(Default::default(), &mut info).is_err()
            || QueryPerformanceCounter(&mut qpc).is_err()
            || QueryPerformanceFrequency(&mut freq).is_err()
        {
            return now;
        }
    }
    let (period, vblank) = (info.qpcRefreshPeriod as i64, info.qpcVBlank as i64);
    if period <= 0 || freq <= 0 {
        return now;
    }
    let lead = freq * 3 / 2000; // 1.5 ms
    // the first blank at or after now + lead (the compositor's blank can lie a refresh or two ahead)
    let ahead = qpc + lead - vblank;
    let k = if ahead <= 0 { -((-ahead) / period) } else { (ahead + period - 1) / period };
    let next = vblank + k * period;
    let wait = (next - qpc).max(0) as f64 / freq as f64;
    now + Duration::from_secs_f64(wait.min(0.05))
}

#[cfg(not(windows))]
fn seen_at(now: Instant) -> Instant {
    now
}

#[derive(Default)]
struct Pacer {
    /// when the last frame was drawn
    drawn: Option<Instant>,
    /// the vertical blank this frame is made for (taken by `before_frame`)
    seen: Option<Instant>,
    /// the beat thread asked for this redraw
    tick: bool,
    /// the refresh period
    period: Option<Duration>,
}

thread_local! {
    static PACER: RefCell<Pacer> = RefCell::new(Pacer::default());
    static WINDOW: RefCell<Option<slint::Weak<MainWindow>>> = const { RefCell::new(None) };
}

/// The UI wants another frame on the next beat.
static WANT: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static BEAT: std::sync::OnceLock<std::thread::Thread> = std::sync::OnceLock::new();
/// The benchmark's trace of the beat: (what, when) - 0 woke, 1 posted, 2 tick arrived, 3 drawn on a tick, 4 dropped
pub static TRACE: std::sync::Mutex<Option<Vec<(u8, Instant)>>> = std::sync::Mutex::new(None);
pub fn trace(what: u8) {
    if let Ok(mut t) = TRACE.lock() {
        if let Some(v) = t.as_mut() {
            v.push((what, Instant::now()));
        }
    }
}

/// Asks for a frame on the next beat (wakes the beat thread when it rests).
fn want() {
    if !WANT.swap(true, std::sync::atomic::Ordering::AcqRel) {
        if let Some(t) = BEAT.get() {
            t.unpark();
        }
    }
}

/// Time to draw and present a frame before its vertical blank.
const LEAD: Duration = Duration::from_micros(1500);

/// The beat: right after every vertical blank of the monitor, when the UI wants a frame, it is woken to draw one.
/// Slint on its own redraws every 4.0 ms by a timer, a 240 Hz monitor shows a frame every 4.17 ms: about ten times a
/// second two frames fell into one refresh (one never seen) and the next refresh had none, a visible hitch.
fn beat_thread() {
    let started = std::thread::Builder::new()
        .name("frame-beat".into())
        .spawn(|| {
            // the next beat: one period after the last one (a fresh look at the monitor's timing only when the beat
            // drifted from it; working the next blank out anew each time skipped one now and then)
            let mut next: Option<Instant> = None;
            loop {
            // at rest it sleeps until someone wants a frame
            if !WANT.load(std::sync::atomic::Ordering::Acquire) {
                trace(6);
                let parked = Instant::now();
                std::thread::park_timeout(Duration::from_millis(250));
                trace(7);
                // a short rest (the UI asks again right after drawing) keeps the beat
                if parked.elapsed() > Duration::from_millis(9) {
                    next = None;
                }
                continue;
            }
            // no monitor timing (remote desktop, no compositor): a plain 4 ms beat, frames must still come
            let (vb, per) = vblank_grid().unwrap_or_else(|| (Instant::now(), Duration::from_millis(4)));
            let now = Instant::now();
            let p = per.as_secs_f64();
            // the first blank after now (the compositor's blank can lie a refresh or two ahead)
            let fresh = blank_at_or_after(vb, per, now + Duration::from_micros(1));
            let beat = match next {
                Some(n) if n > now && n <= now + per + Duration::from_micros(500) => {
                    // still on the monitor's grid (within half a millisecond)?
                    let off = if n >= vb { n.duration_since(vb).as_secs_f64() } else { vb.duration_since(n).as_secs_f64() };
                    let phase = off % p;
                    if phase < 0.0005 || phase > p - 0.0005 { n } else { fresh }
                }
                _ => fresh,
            };
            next = Some(beat + per);
            if let Ok(mut t) = TRACE.lock() {
                if let Some(v) = t.as_mut() {
                    v.push((8, beat));
                    v.push((9, vb));
                }
            }
            sleep_until(beat + Duration::from_micros(250));
            trace(0);
            if WANT.swap(false, std::sync::atomic::Ordering::AcqRel) {
                trace(1);
                let _ = slint::invoke_from_event_loop(|| {
                    trace(2);
                    PACER.with(|p| p.borrow_mut().tick = true);
                    WINDOW.with(|w| {
                        if let Some(ui) = w.borrow().as_ref().and_then(|w| w.upgrade()) {
                            use slint::winit_030::WinitWindowAccessor;
                            ui.window().with_winit_window(|w| w.request_redraw());
                        }
                    });
                });
            }
            }
        });
    if let Ok(h) = started {
        let _ = BEAT.set(h.thread().clone());
    }
}

/// The window is about to draw (`Mode::Paced`). While things move, only the beat's redraws draw (Slint's own ones in
/// between are dropped and wait for the next beat); after a rest a redraw draws at once (a click answers without
/// waiting). Slint's animations are moved to this moment, so everything on screen is sampled in step with the monitor.
fn pace() -> slint::winit_030::EventResult {
    use slint::winit_030::EventResult;
    if MODE.with(Cell::get) != Mode::Paced {
        return EventResult::Propagate;
    }
    let now = Instant::now();
    let (tick, drawn, period) = PACER.with(|p| {
        let mut p = p.borrow_mut();
        (std::mem::take(&mut p.tick), p.drawn, p.period)
    });
    let per = period.unwrap_or(Duration::from_micros(4167));
    let busy = drawn.is_some_and(|d| now.duration_since(d) < per * 2);
    if busy && !tick {
        trace(4);
        want();
        return EventResult::PreventDefault;
    }
    trace(if tick { 3 } else { 5 });
    let grid = vblank_grid();
    let seen = grid.map(|(vb, per)| blank_at_or_after(vb, per, now + LEAD));
    PACER.with(|p| {
        let mut p = p.borrow_mut();
        p.drawn = Some(now);
        p.seen = seen;
        if let Some((_, per)) = grid {
            p.period = Some(per);
        }
    });
    slint::platform::update_timers_and_animations();
    EventResult::Propagate
}

/// The first vertical blank at or after `t` on the grid of `vb` (a blank, before or after `t`) every `per`.
fn blank_at_or_after(vb: Instant, per: Duration, t: Instant) -> Instant {
    let p = per.as_secs_f64();
    if t <= vb {
        vb - per * (vb.duration_since(t).as_secs_f64() / p).floor() as u32
    } else {
        vb + per * (t.duration_since(vb).as_secs_f64() / p).ceil() as u32
    }
}

/// Sleeps (the last bit spinning: a sleep can overshoot by half a millisecond).
fn sleep_until(t: Instant) {
    loop {
        let now = Instant::now();
        if now >= t {
            return;
        }
        let left = t - now;
        // sleeps nearly all the way (a busy wait of more than a tenth of a millisecond kept a core awake 240 times a
        // second for nothing)
        if left > Duration::from_micros(250) {
            std::thread::sleep(left - Duration::from_micros(150));
        } else {
            std::hint::spin_loop();
        }
    }
}

/// Middle-button autoscroll speed (px/s) for the pointer this far from where the button went down: 16 px around it
/// stand still, past that the speed grows with the distance.
fn auto_speed(d: f64) -> f64 {
    let d = if d > 16.0 { d - 16.0 } else if d < -16.0 { d + 16.0 } else { 0.0 };
    d * 8.75
}

/// Moves every list one frame further; asks for the next frame while any moves.
fn before_frame(ui: &MainWindow) {
    crate::shapes::new_frame();
    let mode = MODE.with(Cell::get);
    let auto = ui.get_auto_list();
    let now = Instant::now();
    let paced = PACER.with(|p| p.borrow_mut().seen.take());
    let seen = match mode {
        Mode::Spring | Mode::Curve => now,
        Mode::Vsync => seen_at(now),
        Mode::Paced => paced.filter(|s| *s >= now).unwrap_or_else(|| seen_at(now)),
    };
    let moving = STATE.with(|s| {
        let mut s = s.borrow_mut();
        let dt = s.last.map_or(1.0 / 240.0, |t| now.duration_since(t).as_secs_f64());
        s.last = Some(now);
        let mut moving = false;

        // the library list (a new folder / search starts at the top at once)
        let mut target = ui.get_scroll_target() as f64;
        if auto == 0 {
            let max = ui.get_max_scroll() as f64;
            target = (s.lists[0].to + auto_speed((ui.get_auto_my() - ui.get_auto_y0()) as f64) * dt).clamp(0.0, max);
            ui.set_scroll_target(target as f32);
            s.lists[0].jump(target);
            moving = true;
        } else if ui.get_scroll_instant() {
            s.lists[0].jump(target);
        }
        let (p, m) = s.lists[0].step(target, ui.get_scroll_pos() as f64, now, seen, dt, mode);
        moving |= m;
        if (ui.get_scroll_pos() as f64 - p).abs() > 0.001 {
            ui.set_scroll_pos(p as f32);
        }
        if let Some(rec) = s.rec.as_mut() {
            rec.push((now, seen, p, None));
        }

        // Up next
        let mut qt = ui.get_q_scroll_target() as f64;
        if auto == 1 {
            let max = ui.get_q_max_y() as f64;
            qt = (s.lists[1].to + auto_speed((ui.get_auto_my() - ui.get_auto_y0()) as f64) * dt).clamp(0.0, max);
            ui.set_q_scroll_target(qt as f32);
            s.lists[1].jump(qt);
            moving = true;
        }
        let (p, m) = s.lists[1].step(qt, ui.get_q_scroll_pos() as f64, now, seen, dt, mode);
        moving |= m;
        if (ui.get_q_scroll_pos() as f64 - p).abs() > 0.001 {
            ui.set_q_scroll_pos(p as f32);
        }

        // the full screen panel
        let (p, m) = s.lists[2].step(ui.get_fs_scroll_target() as f64, ui.get_fs_scroll_pos() as f64, now, seen, dt, mode);
        moving |= m;
        if (ui.get_fs_scroll_pos() as f64 - p).abs() > 0.001 {
            ui.set_fs_scroll_pos(p as f32);
        }

        // settings
        let (p, m) = s.lists[3].step(ui.get_set_scroll_target() as f64, ui.get_set_scroll() as f64, now, seen, dt, mode);
        moving |= m;
        if (ui.get_set_scroll() as f64 - p).abs() > 0.001 {
            ui.set_set_scroll(p as f32);
        }
        moving || s.rec.is_some()
    });
    // cards of rows that came in off screen, one per frame
    let revealing = crate::ui::app().and_then(|a| a.try_borrow_mut().ok().map(|mut a| a.reveal_step())).unwrap_or(false);
    let moving = moving || revealing;
    if moving {
        if mode == Mode::Paced {
            want();
        }
        ui.window().request_redraw();
    } else {
        STATE.with(|s| s.borrow_mut().last = None);
    }
}

fn after_frame() {
    trace(20);
    STATE.with(|s| {
        if let Some(last) = s.borrow_mut().rec.as_mut().and_then(|r| r.last_mut()) {
            if last.3.is_none() {
                last.3 = Some(Instant::now());
            }
        }
    });
}

/// The wheel benchmark starts recording frames.
pub fn record_start() {
    STATE.with(|s| s.borrow_mut().rec = Some(Vec::new()));
}

/// The recorded frames: (start, seen, library position, end).
pub fn record_stop() -> Vec<(Instant, Instant, f64, Option<Instant>)> {
    STATE.with(|s| s.borrow_mut().rec.take().unwrap_or_default())
}

/// The monitor's vertical blanks: (one of them, the period), as `Instant`s.
#[cfg(windows)]
pub fn vblank_grid() -> Option<(Instant, Duration)> {
    use windows::Win32::Graphics::Dwm::{DwmGetCompositionTimingInfo, DWM_TIMING_INFO};
    use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
    let mut info = DWM_TIMING_INFO { cbSize: std::mem::size_of::<DWM_TIMING_INFO>() as u32, ..Default::default() };
    let (mut qpc, mut freq) = (0i64, 0i64);
    let now = Instant::now();
    unsafe {
        DwmGetCompositionTimingInfo(Default::default(), &mut info).ok()?;
        QueryPerformanceCounter(&mut qpc).ok()?;
        QueryPerformanceFrequency(&mut freq).ok()?;
    }
    let back = (qpc - info.qpcVBlank as i64) as f64 / freq as f64;
    let at = if back >= 0.0 { now - Duration::from_secs_f64(back) } else { now + Duration::from_secs_f64(-back) };
    Some((at, Duration::from_secs_f64(info.qpcRefreshPeriod as f64 / freq as f64)))
}

#[cfg(not(windows))]
pub fn vblank_grid() -> Option<(Instant, Duration)> {
    None
}

/// The snapshot harness draws without frame callbacks: it steps the lists itself.
pub fn harness_step(ms: u64) {
    let Some(ui) = crate::ui::app().and_then(|a| a.try_borrow().ok().and_then(|a| a.ui.upgrade())) else { return };
    STATE.with(|s| s.borrow_mut().last = Some(Instant::now() - Duration::from_millis(ms)));
    // the harness has no monitor timing: evaluate where the glide is after this time
    let mode = MODE.with(Cell::get);
    MODE.with(|c| c.set(Mode::Curve));
    STATE.with(|s| {
        for g in s.borrow_mut().lists.iter_mut() {
            if let Some(st) = g.start.as_mut() {
                *st -= Duration::from_millis(ms);
            }
        }
    });
    before_frame(&ui);
    MODE.with(|c| c.set(mode));
}

/// Hooks the glides (and the benchmarks' frame timing) to the window's frames.
pub fn install(ui: &MainWindow) {
    let weak = ui.as_weak();
    let _ = ui.window().set_rendering_notifier(move |state, api| match state {
        slint::RenderingState::RenderingSetup => crate::perf::setup(api),
        slint::RenderingState::BeforeRendering => {
            crate::snapshot::bench_before();
            crate::perf::before_frame();
            if let Some(ui) = weak.upgrade() {
                before_frame(&ui);
            }
        }
        slint::RenderingState::AfterRendering => {
            after_frame();
            crate::snapshot::bench_after();
            crate::perf::after_frame();
        }
        _ => {}
    });
    // frames paced by the monitor (see `pace`)
    WINDOW.with(|w| *w.borrow_mut() = Some(ui.as_weak()));
    beat_thread();
    {
        use slint::winit_030::{winit, EventResult, WinitWindowAccessor};
        ui.window().on_winit_window_event(|_, ev| {
            if matches!(ev, winit::event::WindowEvent::RedrawRequested) {
                return pace();
            }
            // files or folders dragged in from Explorer join the queue (several at once arrive one by one)
            if let winit::event::WindowEvent::DroppedFile(p) = ev {
                crate::handover::dropped(p.clone());
                return EventResult::PreventDefault;
            }
            if matches!(ev, winit::event::WindowEvent::Moved(_) | winit::event::WindowEvent::Resized(_)) {
                crate::window::changed();
            }
            EventResult::Propagate
        });
    }
    // a list or panel scrolls: the controls under the pointer leave the wheel to it until half a second after the last
    // step (scrolling the full screen deck had turned knobs it passed over)
    let weak = ui.as_weak();
    ui.on_wheel_used(move || {
        thread_local! {
            static LATCH: slint::Timer = slint::Timer::default();
        }
        let Some(ui) = weak.upgrade() else { return };
        ui.global::<crate::WheelLatch>().set_on(true);
        let weak = ui.as_weak();
        LATCH.with(|t| {
            t.start(slint::TimerMode::SingleShot, Duration::from_millis(500), move || {
                if let Some(ui) = weak.upgrade() {
                    ui.global::<crate::WheelLatch>().set_on(false);
                }
            })
        });
    });
    // a new target (or autoscroll starting) wakes the frames up
    let weak = ui.as_weak();
    ui.on_scroll_kick(move || {
        if let Some(ui) = weak.upgrade() {
            ui.window().request_redraw();
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ease_out_starts_fast_and_ends_at_rest() {
        assert_eq!(ease(0.0), 0.0);
        assert_eq!(ease(1.0), 1.0);
        // a fifth of the time covers about half of the way (the list answers at once)
        assert!(ease(0.2) > 0.4, "{}", ease(0.2));
        let mut last = 0.0;
        for i in 1..=100 {
            let v = ease(i as f64 / 100.0);
            assert!(v >= last);
            last = v;
        }
    }

    #[test]
    fn a_new_notch_continues_from_where_the_list_is() {
        let t0 = Instant::now();
        let mut g = Glide::default();
        let (p, _) = g.step(100.0, 0.0, t0, t0, 0.004, Mode::Curve);
        assert_eq!(p, 0.0);
        let t1 = t0 + Duration::from_millis(50);
        let (p1, moving) = g.step(100.0, p, t1, t1, 0.05, Mode::Curve);
        assert!(moving && p1 > 40.0, "{p1}");
        let (p2, _) = g.step(200.0, p1, t1, t1, 0.0, Mode::Curve);
        assert!((p2 - p1).abs() < 0.01, "no jump on a new notch: {p1} -> {p2}");
        let t2 = t1 + Duration::from_millis(400);
        let (p3, moving) = g.step(200.0, p2, t2, t2, 0.4, Mode::Curve);
        assert!(!moving && p3 == 200.0);
    }
}
