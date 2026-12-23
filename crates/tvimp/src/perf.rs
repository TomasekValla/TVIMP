//! "How smoothly does it run?": TVIMP moves by itself for about ten seconds (the list, then the full screen), every
//! frame is timed, and the result says in words what is slow. The numbers go to `performance.txt`.

use std::cell::{Cell, RefCell};
use std::fmt::Write;
use std::rc::Rc;
use std::time::{Duration, Instant};

use slint::ComponentHandle;

use crate::{Deck, MainWindow};

/// What is measured.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Scene {
    List,
    ListNoBackground,
    FullVisualizer,
    FullDisc,
}

impl Scene {
    fn name(self) -> &'static str {
        match self {
            Scene::List => "Scrolling the list",
            Scene::ListNoBackground => "Scrolling, background visualizer off",
            Scene::FullVisualizer => "Full screen, visualizer",
            Scene::FullDisc => "Full screen, disc only",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
struct Result {
    name: &'static str,
    fps: f64,
    /// Frames a second it should reach here.
    goal: f64,
    /// Frames after which at least one more was missing, %.
    late: f64,
    median: f64,
    p95: f64,
    worst: f64,
    /// Drawing one frame, ms (average, p95).
    draw: (f64, f64),
}

impl Result {
    fn smooth(&self) -> bool {
        self.fps >= self.goal * 0.85 && self.late < 10.0
    }
}

/// The last frame's start, and (start, drawing ms) of the frames of a running scene.
type Frames = (Option<Instant>, Option<Vec<(Instant, f64)>>);

thread_local! {
    static FRAMES: RefCell<Frames> = const { RefCell::new((None, None)) };
    static RUNNING: Cell<bool> = const { Cell::new(false) };
    static GPU: RefCell<String> = const { RefCell::new(String::new()) };
}

/// The renderer is ready: which graphics driver draws the window.
pub fn setup(api: &slint::GraphicsAPI) {
    if let slint::GraphicsAPI::NativeOpenGL { get_proc_address } = api {
        let f = get_proc_address(c"glGetString");
        if f.is_null() {
            return;
        }
        const RENDERER: u32 = 0x1F01;
        // glGetString(GL_RENDERER): a static, zero-terminated text of the driver
        let text = unsafe {
            let f: extern "system" fn(u32) -> *const std::ffi::c_char = std::mem::transmute(f);
            let p = f(RENDERER);
            if p.is_null() { String::new() } else { std::ffi::CStr::from_ptr(p).to_string_lossy().into_owned() }
        };
        GPU.with(|g| *g.borrow_mut() = text);
    }
}

/// The processor draws instead of the graphics card (no driver, a virtual machine).
fn software(gpu: &str) -> bool {
    let g = gpu.to_lowercase();
    ["llvmpipe", "softpipe", "swrast", "swiftshader", "gdi generic", "basic render"].iter().any(|s| g.contains(s))
}

pub fn before_frame() {
    if RUNNING.get() {
        FRAMES.with(|f| f.borrow_mut().0 = Some(Instant::now()));
    }
}

pub fn after_frame() {
    if RUNNING.get() {
        FRAMES.with(|f| {
            let mut f = f.borrow_mut();
            if let (Some(t), Some(v)) = (f.0, f.1.as_mut()) {
                v.push((t, t.elapsed().as_secs_f64() * 1000.0));
            }
        });
    }
}

fn evaluate(name: &'static str, frames: &[(Instant, f64)], goal: f64) -> Option<Result> {
    if frames.len() < 20 {
        return None;
    }
    let mut gaps: Vec<f64> = frames.windows(2).map(|w| (w[1].0 - w[0].0).as_secs_f64() * 1000.0).collect();
    let mut draw: Vec<f64> = frames.iter().map(|f| f.1).collect();
    let span: f64 = gaps.iter().sum::<f64>() / 1000.0;
    let limit = 1900.0 / goal;
    let late = gaps.iter().filter(|g| **g > limit).count() as f64 * 100.0 / gaps.len() as f64;
    gaps.sort_by(f64::total_cmp);
    draw.sort_by(f64::total_cmp);
    let at = |v: &[f64], q: f64| v[((v.len() - 1) as f64 * q).round() as usize];
    Some(Result {
        name,
        fps: gaps.len() as f64 / span.max(0.001),
        goal,
        late,
        median: at(&gaps, 0.5),
        p95: at(&gaps, 0.95),
        worst: at(&gaps, 1.0),
        draw: (draw.iter().sum::<f64>() / draw.len() as f64, at(&draw, 0.95)),
    })
}

/// What it means, in words. `reading`: tracks of the library not analysed yet.
fn verdict(results: &[Result], gpu: &str, light: bool, reading: usize) -> String {
    if results.is_empty() {
        return "Nothing could be measured here.".into();
    }
    if software(gpu) {
        return "TVIMP is drawn by the processor, not by the graphics card. That is the main brake: look for the graphics driver.".into();
    }
    let slow: Vec<&Result> = results.iter().filter(|r| !r.smooth()).collect();
    if slow.is_empty() {
        return "Everything runs smoothly.".into();
    }
    if reading > 0 {
        return format!("TVIMP is still analysing {reading} tracks in the background, which slows it down. Measure again when it is done.");
    }
    let is = |n: Scene| results.iter().find(|r| r.name == n.name()).map(|r| r.smooth());
    if is(Scene::List) == Some(false) && is(Scene::ListNoBackground) == Some(true) {
        "The background visualizer slows the lists down.".into()
    } else if is(Scene::FullVisualizer) == Some(false) && is(Scene::FullDisc) == Some(true) {
        "The full screen visualizer is what this computer has trouble with.".into()
    } else if slow.iter().all(|r| r.draw.1 < 400.0 / r.goal) {
        // (the time to draw is TVIMP's own part; what the graphics card needs shows only in the wait after it)
        let more = if light { "A smaller window helps the graphics card." } else { "Light mode and a smaller window give the graphics card less to do." };
        format!("TVIMP prepares its pictures quickly, but the graphics card or the system shows them late. {more}")
    } else if light {
        "Drawing the window itself is slow here, even in light mode. A smaller window helps.".into()
    } else {
        "This computer has trouble redrawing the window all the time. Light mode stops what moves by itself.".into()
    }
}

struct Job {
    scenes: Vec<Scene>,
    results: Vec<Result>,
    hz: f64,
    // what was set before
    vis_on: bool,
    bg: bool,
    settings: bool,
    scroll: f32,
    /// Another page was opened to have something to scroll.
    moved: bool,
    quit: bool,
}

fn window() -> Option<MainWindow> {
    crate::ui::app().and_then(|a| a.borrow().ui.upgrade())
}

fn refresh_rate(ui: &MainWindow) -> f64 {
    use slint::winit_030::WinitWindowAccessor;
    ui.window().with_winit_window(|w| w.current_monitor().and_then(|m| m.refresh_rate_millihertz())).flatten().map_or(60.0, |m| m as f64 / 1000.0).clamp(24.0, 1000.0)
}

/// Runs the measurement. `quit`: development (`TVIMP_PERF=1`), the numbers are printed and TVIMP ends.
pub fn start(quit: bool) {
    let Some(ui) = window() else { return };
    if RUNNING.replace(true) {
        return;
    }
    let light = crate::visual::light();
    let mut scenes = vec![Scene::List];
    if ui.get_bg_vis() {
        scenes.push(Scene::ListNoBackground);
    }
    if !light {
        scenes.extend([Scene::FullVisualizer, Scene::FullDisc]);
    }
    let job = Job {
        scenes,
        results: Vec::new(),
        hz: refresh_rate(&ui),
        vis_on: ui.global::<Deck>().get_vis_on(),
        bg: ui.get_bg_vis(),
        settings: ui.get_settings_open(),
        scroll: ui.get_scroll_target(),
        moved: false,
        quit,
    };
    ui.set_settings_open(false);
    let job = Rc::new(RefCell::new(job));
    if ui.get_max_scroll() < 600.0 {
        if let Some(a) = crate::ui::app() {
            a.borrow_mut().show_browse(crate::browse::ALBUMS, true);
            job.borrow_mut().moved = true;
        }
    }
    next(job, 0);
}

fn later(ms: u64, f: impl FnOnce() + 'static) {
    slint::Timer::single_shot(Duration::from_millis(ms), f);
}

fn next(job: Rc<RefCell<Job>>, i: usize) {
    let Some(ui) = window() else { return };
    let Some(scene) = job.borrow().scenes.get(i).copied() else { return finish(&ui, &job) };
    let deck = ui.global::<Deck>();
    let full = matches!(scene, Scene::FullVisualizer | Scene::FullDisc);
    if full {
        deck.set_vis_on(scene == Scene::FullVisualizer);
    }
    if scene == Scene::ListNoBackground {
        ui.set_bg_vis(false);
    } else {
        ui.set_bg_vis(job.borrow().bg);
    }
    // moves as if music played, also without it
    crate::fullscreen::FORCE.store(full || (job.borrow().bg && scene == Scene::List), std::sync::atomic::Ordering::Release);
    if ui.get_fs_open() != full {
        crate::fullscreen::toggle(false);
    }
    crate::fullscreen::schedule();
    // the first moments (opening, loading covers) do not count
    later(700, move || {
        FRAMES.with(|f| *f.borrow_mut() = (None, Some(Vec::with_capacity(1024))));
        let wheel = slint::Timer::default();
        if !full {
            let down = Cell::new(true);
            let weak = ui.as_weak();
            wheel.start(slint::TimerMode::Repeated, Duration::from_millis(30), move || {
                let Some(ui) = weak.upgrade() else { return };
                let (at, max) = (ui.get_scroll_target(), ui.get_max_scroll());
                if at >= max {
                    down.set(false);
                } else if at <= 0.0 {
                    down.set(true);
                }
                ui.set_scroll_target((at + if down.get() { 40.0 } else { -40.0 }).clamp(0.0, max));
            });
        }
        later(2300, move || {
            drop(wheel);
            let frames = FRAMES.with(|f| f.borrow_mut().1.take()).unwrap_or_default();
            {
                let mut j = job.borrow_mut();
                // the full screen moves about 60 times a second, lists as often as the monitor shows a picture
                let goal = if full { j.hz.min(60.0) } else { j.hz };
                let r = evaluate(scene.name(), &frames, goal);
                j.results.extend(r);
            }
            next(job, i + 1);
        });
    });
}

fn finish(ui: &MainWindow, job: &Rc<RefCell<Job>>) {
    crate::fullscreen::FORCE.store(false, std::sync::atomic::Ordering::Release);
    RUNNING.set(false);
    let j = job.borrow();
    if ui.get_fs_open() {
        crate::fullscreen::toggle(false);
    }
    ui.global::<Deck>().set_vis_on(j.vis_on);
    ui.set_bg_vis(j.bg);
    if j.moved {
        if let Some(a) = crate::ui::app() {
            a.borrow_mut().go_back();
        }
    } else {
        ui.set_scroll_target(j.scroll);
    }
    ui.set_settings_open(j.settings);
    crate::fullscreen::schedule();

    let gpu = GPU.with(|g| g.borrow().clone());
    let light = crate::visual::light();
    let reading = crate::ui::app().map_or(0, |a| {
        let a = a.borrow();
        let sh = &a.scanner.shared;
        if sh.paused.load(std::sync::atomic::Ordering::Acquire) { 0 } else { a.scanner.pending() + sh.busy.load(std::sync::atomic::Ordering::Acquire) }
    });
    let says = verdict(&j.results, &gpu, light, reading);
    let size = ui.window().size();
    let mut report = format!(
        "TVIMP {} on {}\nGraphics: {}\nWindow: {} x {}, scale {}, monitor {:.0} Hz\nLight mode: {}, background visualizer: {}\nTracks still to analyse: {reading}\n\n",
        env!("CARGO_PKG_VERSION"),
        std::env::consts::OS,
        if gpu.is_empty() { "unknown" } else { &gpu },
        size.width,
        size.height,
        ui.window().scale_factor(),
        j.hz,
        if light { "on" } else { "off" },
        if j.bg { "on" } else { "off" },
    );
    let mut text = format!("{says}\n");
    for r in &j.results {
        let _ = writeln!(
            report,
            "{}: {:.0} fps (goal {:.0}), {:.0} % late; time between frames: median {:.1} ms, p95 {:.1} ms, worst {:.1} ms; drawing: average {:.1} ms, p95 {:.1} ms",
            r.name, r.fps, r.goal, r.late, r.median, r.p95, r.worst, r.draw.0, r.draw.1
        );
        let _ = write!(text, "\n{}: {:.0} of {:.0} frames a second{}", r.name, r.fps.min(r.goal), r.goal, if r.smooth() { "" } else { ", not smooth" });
    }
    let _ = write!(report, "\n{says}\n");
    let file = crate::paths::config_dir().join("performance.txt");
    let saved = std::fs::write(&file, &report);
    if j.quit {
        println!("{report}");
        let _ = slint::quit_event_loop();
        return;
    }
    if !light && reading == 0 && j.results.iter().any(|r| !r.smooth()) {
        crate::dialogs::confirm("How smoothly TVIMP runs", &text, "Turn on light mode", false, || crate::visual::set_light(true));
    } else {
        crate::dialogs::confirm("How smoothly TVIMP runs", &text, "Show the numbers", false, move || {
            if let Err(e) = saved.map_err(|e| e.to_string()).and_then(|_| opener::open(&file).map_err(|e| e.to_string())) {
                crate::player::toast(&format!("Cannot open the report: {e}"));
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frames(ms: &[f64]) -> Vec<(Instant, f64)> {
        let mut t = Instant::now();
        std::iter::once(0.0)
            .chain(ms.iter().copied())
            .map(|m| {
                t += Duration::from_secs_f64(m / 1000.0);
                (t, 2.0)
            })
            .collect()
    }

    #[test]
    fn even_frames_are_smooth_and_dropped_ones_are_not() {
        let good = evaluate(Scene::List.name(), &frames(&[16.7; 100]), 60.0).unwrap();
        assert!(good.smooth() && good.late == 0.0 && (good.fps - 59.9).abs() < 0.2, "{good:?}");
        let mut v = vec![16.7; 100];
        v.iter_mut().step_by(4).for_each(|g| *g = 33.4);
        let bad = evaluate(Scene::FullVisualizer.name(), &frames(&v), 60.0).unwrap();
        assert!(!bad.smooth() && (bad.late - 25.0).abs() < 0.1, "{bad:?}");
        assert!(evaluate("x", &frames(&[16.0; 5]), 60.0).is_none(), "too few to say anything");
        let disc = Result { name: Scene::FullDisc.name(), ..good.clone() };
        assert!(verdict(&[good.clone(), bad, disc], "Some GPU", false, 0).contains("full screen visualizer"));
        assert_eq!(verdict(&[good.clone()], "Some GPU", false, 0), "Everything runs smoothly.");
        assert!(verdict(&[Result { fps: 30.0, ..good.clone() }], "Some GPU", false, 1600).contains("1600 tracks"));
        assert!(verdict(&[], "", false, 0).contains("Nothing could"));
        let waits = Result { fps: 30.0, ..good.clone() };
        assert!(verdict(&[waits.clone()], "Some GPU", false, 0).contains("graphics card or the system"));
        assert!(verdict(&[Result { draw: (25.0, 30.0), ..waits }], "Some GPU", false, 0).contains("Light mode stops"));
        assert!(verdict(&[good], "llvmpipe (LLVM 19)", false, 0).contains("processor"));
    }
}
