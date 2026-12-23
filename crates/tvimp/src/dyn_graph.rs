//! The graph of the Dynamics card: the loudness of the whole playing track, and the line the leveler and the
//! compressor make of it. A thread of its own reads the track once and works out the lines; it starts only when the
//! card is on screen.

use std::cell::RefCell;
use std::path::Path;
use std::sync::mpsc::{Receiver, Sender};

use slint::ComponentHandle;
use tvimp_audio::dsp::overview::{Overview, Scan, View};
use tvimp_audio::dsp::{CompressorParams, LevelerParams};

use crate::{MainWindow, ToneUi};

/// Around the track's own loudness, dB: the top and the bottom of the graph.
const TOP: f64 = 9.0;
const BOTTOM: f64 = -25.0;
pub const HEIGHT: f64 = 112.0;
const COLUMNS: usize = 360;

#[derive(Debug, Clone, PartialEq)]
struct Want {
    path: String,
    rate: Option<u32>,
    channels: Option<u16>,
    leveler: LevelerParams,
    compressor: CompressorParams,
}

struct Ui {
    near: bool,
    width: f64,
    sent: Option<Want>,
    to: Option<Sender<Want>>,
    shown: Option<(View, f64)>,
}

thread_local! {
    static UI: RefCell<Ui> = const { RefCell::new(Ui { near: false, width: 0.0, sent: None, to: None, shown: None }) };
}

fn window() -> Option<MainWindow> {
    crate::ui::app().and_then(|a| a.borrow().ui.upgrade())
}

/// The track or the dynamics may have changed, or the card came on screen.
pub fn update() {
    if !UI.with(|u| u.borrow().near) {
        return;
    }
    let Some(ui) = window() else { return };
    let u = ui.global::<ToneUi>();
    let Some(pb) = crate::player::get() else { return };
    let Ok(p) = pb.try_borrow() else {
        // the player is busy (it loads a track): once it is free
        slint::Timer::single_shot(std::time::Duration::from_millis(50), update);
        return;
    };
    let Some(path) = p.current_path.clone() else {
        UI.with(|x| {
            let mut x = x.borrow_mut();
            x.sent = None;
            x.shown = None;
        });
        draw(&ui);
        u.set_dyn_state("Play a track to see its quiet and loud parts here.".into());
        return;
    };
    let e = p.normal_params();
    let (rate, channels) = p
        .current
        .and_then(|t| crate::ui::app().and_then(|a| a.try_borrow().ok().and_then(|a| a.scanner.shared.lib.read().ok().and_then(|l| l.tracks.get(t).map(|t| (t.rate, t.channels))))))
        .unwrap_or((None, None));
    drop(p);
    let want = Want { path, rate, channels, leveler: e.leveler, compressor: e.compressor };
    let new_track = UI.with(|x| {
        let mut x = x.borrow_mut();
        if x.sent.as_ref() == Some(&want) {
            return None;
        }
        let new = x.sent.as_ref().is_none_or(|s| s.path != want.path);
        if new {
            x.shown = None;
        }
        x.sent = Some(want.clone());
        let to = x.to.get_or_insert_with(|| {
            let (tx, rx) = std::sync::mpsc::channel();
            let _ = std::thread::Builder::new().name("dynamics-graph".into()).spawn(move || worker(rx));
            tx
        });
        let _ = to.send(want);
        Some(new)
    });
    if new_track == Some(true) {
        draw(&ui);
        u.set_dyn_state("Reading the track\u{2026}".into());
    }
}

/// Reads a track for the graph, until another one is asked for.
struct Reader<'a> {
    scan: Option<Scan>,
    path: &'a str,
    rx: &'a Receiver<Want>,
    /// A newer wish that came in meanwhile.
    next: Option<Want>,
}

impl crate::library::analyze::Samples for Reader<'_> {
    fn start(&mut self, rate: u32, channels: u16, seconds: Option<f64>) {
        self.scan = Some(Scan::new(rate, channels, seconds));
    }
    fn push(&mut self, buf: &[i32]) -> bool {
        if let Some(s) = &mut self.scan {
            s.push(buf);
        }
        while let Ok(w) = self.rx.try_recv() {
            self.next = Some(w);
        }
        self.next.as_ref().is_none_or(|n| n.path == self.path)
    }
    fn enough(&self) -> bool {
        true
    }
}

fn worker(rx: Receiver<Want>) {
    crate::sys::below_normal_thread();
    let mut have: Option<(String, Option<Overview>)> = None;
    let mut next: Option<Want> = None;
    loop {
        let Some(mut want) = next.take().or_else(|| rx.recv().ok()) else { return };
        // only the latest wish counts (a wheel over a number sends many)
        while let Ok(w) = rx.try_recv() {
            want = w;
        }
        if have.as_ref().is_none_or(|h| h.0 != want.path) {
            let mut r = Reader { scan: None, path: &want.path, rx: &rx, next: None };
            let done = crate::library::analyze::decode_all(Path::new(&want.path), want.rate, want.channels, &mut r);
            let (scan, newer) = (r.scan, r.next);
            if newer.as_ref().is_some_and(|n| n.path != want.path) {
                next = newer;
                continue;
            }
            have = Some((want.path.clone(), scan.filter(|_| done.is_ok()).map(Scan::finish)));
            if let Some(n) = newer {
                want = n;
            }
        }
        let track = have.as_ref().and_then(|h| h.1.as_ref());
        let view = track.and_then(|o| Some((o.view(&want.leveler, &want.compressor, COLUMNS)?, o.seconds())));
        let _ = slint::invoke_from_event_loop(move || {
            let Some(ui) = window() else { return };
            // a track change overtook it
            if !UI.with(|x| x.borrow().sent.as_ref().is_some_and(|s| s.path == want.path)) {
                return;
            }
            ui.global::<ToneUi>().set_dyn_state(if view.is_none() { "There is no graph for this track (silent, or not readable)." } else { "" }.into());
            UI.with(|x| x.borrow_mut().shown = view);
            draw(&ui);
        });
    }
}

fn y(v: f64) -> f64 {
    (TOP - v).clamp(0.0, TOP - BOTTOM) / (TOP - BOTTOM) * HEIGHT
}

fn line(v: &[f32], average: f64, width: f64) -> String {
    use std::fmt::Write;
    let mut s = String::with_capacity(v.len() * 14);
    for (i, l) in v.iter().enumerate() {
        let x = i as f64 / (v.len() - 1).max(1) as f64 * width;
        let _ = write!(s, "{} {x:.1} {:.1} ", if i == 0 { 'M' } else { 'L' }, y(*l as f64 - average));
    }
    s
}

fn draw(ui: &MainWindow) {
    let u = ui.global::<ToneUi>();
    UI.with(|x| {
        let x = x.borrow();
        let Some((v, _)) = x.shown.as_ref().filter(|_| x.width > 10.0) else {
            u.set_dyn_before("".into());
            u.set_dyn_after("".into());
            u.set_dyn_note("".into());
            return;
        };
        let on = x.sent.as_ref().is_some_and(|s| s.leveler.on || s.compressor.on);
        let before = line(&v.before, v.average, x.width);
        u.set_dyn_before(format!("{before}L {:.1} {HEIGHT} L 0 {HEIGHT} Z", x.width).into());
        u.set_dyn_after(if on { line(&v.after, v.average, x.width) } else { String::new() }.into());
        u.set_dyn_note(note(v.range, on).into());
    });
}

fn note(range: (f64, f64), on: bool) -> String {
    let (a, b) = (format!("{:.1}", range.0), format!("{:.1}", range.1));
    if on {
        format!("Quiet and loud parts: {a} dB apart, now {b} dB.")
    } else if range.0 < 3.0 {
        format!("Quiet and loud parts are only {a} dB apart: there is hardly anything to even out.")
    } else {
        format!("Quiet and loud parts are {a} dB apart.")
    }
}

/// The time and the loudness under the mouse (`at`: 0-1 over the graph), next to the track's own loudness.
fn hover(at: f32) -> String {
    UI.with(|x| {
        let x = x.borrow();
        let Some((v, secs)) = &x.shown else { return String::new() };
        let at = at.clamp(0.0, 1.0) as f64;
        let i = ((at * v.before.len() as f64) as usize).min(v.before.len() - 1);
        let db = |l: f32| {
            let d = ((l as f64 - v.average) * 10.0).round() / 10.0;
            if d <= -40.0 { "silence".to_string() } else { format!("{}{:.1} dB", if d > 0.0 { "+" } else if d < 0.0 { "\u{2212}" } else { "" }, d.abs()) }
        };
        let t = (at * secs) as u64;
        let mut s = format!("{}:{:02}   {}", t / 60, t % 60, db(v.before[i]));
        if x.sent.as_ref().is_some_and(|s| s.leveler.on || s.compressor.on) {
            s.push_str(&format!(" \u{2192} {}", db(v.after[i])));
        }
        s
    })
}

pub fn wire(ui: &MainWindow) {
    let u = ui.global::<ToneUi>();
    u.on_dyn_near(|near, w| {
        let resized = UI.with(|x| {
            let mut x = x.borrow_mut();
            x.near = near;
            let r = (x.width - w as f64).abs() > 0.5;
            x.width = w as f64;
            r
        });
        // from a layout pass: just after it
        slint::Timer::single_shot(std::time::Duration::ZERO, move || {
            update();
            if let Some(ui) = window().filter(|_| resized) {
                draw(&ui);
            }
        });
    });
    u.on_dyn_at(|at, _| hover(at).into());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_line_keeps_inside_the_graph() {
        assert_eq!((y(TOP), y(BOTTOM), y(40.0), y(-90.0)), (0.0, HEIGHT, 0.0, HEIGHT));
        assert_eq!(line(&[-10.0, -1.0], -10.0, 100.0), format!("M 0.0 {:.1} L 100.0 0.0 ", y(0.0)));
    }

    #[test]
    fn the_note_says_when_there_is_nothing_to_do() {
        assert!(note((1.4, 1.4), false).contains("hardly"));
        assert!(note((12.0, 6.5), true).contains("now 6.5"));
    }
}
