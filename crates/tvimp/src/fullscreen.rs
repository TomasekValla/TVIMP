//! The full-screen player (mockup layout, naTiVeFS content) and both visualizers: the naTiVeFS particle field
//! behind the full-screen player, and the same field small, soft and dark behind the library ("background
//! visualizer"). One frame timer drives them, and a thread of their own draws them; both run only while something
//! visible moves.

use std::cell::RefCell;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use slint::{ComponentHandle, Image, Rgba8Pixel, SharedPixelBuffer};
use tvimp_audio::vis::{Analysis, Field};

use crate::{Deck, MainWindow};

struct Vis {
    last: Option<Instant>,
    /// Time not drawn yet (the thread was still busy with the frame before).
    owed: f32,
    timer: Option<slint::Timer>,
    angle: f32,
    /// The shown pulse (smoothed) and how far it has eased in since playback started (0..1).
    pulse: f32,
    pulse_in: f32,
    rate: u32,
    bpm: Option<f64>,
}

thread_local! {
    static VIS: RefCell<Vis> = const { RefCell::new(Vis {
        last: None,
        owed: 0.0,
        timer: None,
        angle: 0.0,
        pulse: 1.0,
        pulse_in: 0.0,
        rate: 44100,
        bpm: None,
    }) };
}

fn window() -> Option<MainWindow> {
    crate::ui::app().and_then(|a| a.borrow().ui.upgrade())
}

pub fn is_open() -> bool {
    window().is_some_and(|u| u.get_fs_open())
}

/// F / E / the buttons: open or close (E opens it too: the sound deck lives there).
/// Times a part of a frame for the benchmark (TVIMP_PROF=1): the average every 60 calls.
pub fn prof(what: &'static str, t0: Instant) {
    thread_local! {
        static P: RefCell<std::collections::HashMap<&'static str, (f64, u32, f64)>> = RefCell::new(std::collections::HashMap::new());
        static ON: bool = std::env::var_os("TVIMP_PROF").is_some();
    }
    if !ON.with(|o| *o) {
        return;
    }
    let e = t0.elapsed().as_secs_f64() * 1000.0;
    P.with(|p| {
        let mut p = p.borrow_mut();
        let x = p.entry(what).or_insert((0.0, 0, 0.0));
        x.0 += e;
        x.1 += 1;
        x.2 = x.2.max(e);
        if x.1 >= 60 {
            println!("prof {what}: avg {:.2} ms, max {:.2} ms", x.0 / x.1 as f64, x.2);
            *x = (0.0, 0, 0.0);
        }
    });
}

pub fn toggle(sound: bool) {
    let Some(ui) = window() else { return };
    let open = if sound { true } else { !ui.get_fs_open() };
    ui.set_fs_open(open);
    if open {
        // the device list is read again just after the first frame (asking Windows takes ~5 ms; the list from last
        // time shows meanwhile)
        let weak = ui.as_weak();
        slint::Timer::single_shot(Duration::from_millis(80), move || {
            if let Some(ui) = weak.upgrade() {
                if ui.get_fs_open() {
                    crate::output::fill_picker(&ui);
                }
            }
        });
        // the wash is made when the track changes, so it is there at once; only a track never washed yet (the one
        // resumed from the last session) gets it now, quickly
        let current = crate::player::get().and_then(|p| p.try_borrow().ok().and_then(|p| p.current_path.clone()));
        if BACKDROP_FOR.with(|b| *b.borrow() != current) {
            backdrop();
        }
    }
    schedule();
    crate::sound::spectrum_schedule();
}

/// A new track: tempo for the visualizer pulse, the blurred cover behind the full-screen player.
pub fn track_changed(rate: u32, bpm: Option<f64>) {
    VIS.with(|v| {
        let mut v = v.borrow_mut();
        v.rate = rate;
        v.bpm = bpm;
    });
    // called from inside the player (it is busy loading the track): read it a moment later, once it is free
    slint::Timer::single_shot(std::time::Duration::ZERO, || {
        // made even while the full screen is closed (a tiny blurred picture): opening it then shows it at once
        backdrop();
        schedule();
    });
}

/// The playing track has another cover now: the wash is made again.
pub fn cover_changed() {
    backdrop();
}

thread_local! {
    /// The track the full-screen wash was made for.
    static BACKDROP_FOR: RefCell<Option<String>> = const { RefCell::new(None) };
}

/// The full-screen backdrop: the cover, tiny, blurred and dark (a soft colour wash, not a picture).
fn backdrop() {
    let Some(pb) = crate::player::get() else { return };
    let Ok(p) = pb.try_borrow() else { return };
    let Some(path) = p.current_path.clone() else { return };
    BACKDROP_FOR.with(|b| *b.borrow_mut() = Some(path.clone()));
    let current = p.current;
    drop(p);
    let embedded = current.and_then(|t| crate::ui::app().map(|a| a.borrow().scanner.shared.lib.read().unwrap().tracks.get(t).map(|x| x.embedded_pic).unwrap_or(false))).unwrap_or(false);
    std::thread::spawn(move || {
        let img = crate::library::cover::large(&PathBuf::from(&path), embedded, 160).map(|i| {
            let small = image::imageops::resize(&i, 48, 48, image::imageops::FilterType::Triangle);
            let mut b = image::imageops::blur(&small, 6.0);
            for p in b.pixels_mut() {
                p.0 = [(p.0[0] as f32 * 0.45) as u8, (p.0[1] as f32 * 0.45) as u8, (p.0[2] as f32 * 0.45) as u8, 255];
            }
            SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(b.as_raw(), b.width(), b.height())
        });
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = window() {
                // the new wash goes into the hidden layer, then the layers swap (a cross-fade; as long as the music's
                // crossfade when there is one)
                let img = img.map(Image::from_rgba8).unwrap_or_default();
                let to_b = !ui.get_fs_backdrop_show_b();
                if to_b {
                    ui.set_fs_backdrop_b(img);
                } else {
                    ui.set_fs_backdrop(img);
                }
                // a track change seen in the full screen fades (as long as the music's crossfade); made while it is
                // closed, or right as it opens, it is simply there
                let ms = if !ui.get_fs_open() {
                    0
                } else if ui.get_xf_going() {
                    ((ui.get_xf_secs() * 1000.0) as i32).clamp(300, 12_000)
                } else {
                    250
                };
                ui.set_fs_backdrop_ms(ms);
                ui.set_fs_backdrop_show_b(to_b);
                ui.set_fs_has_backdrop(true);
            }
        });
    });
}

/// Runs the frame timer while the full-screen player or the background visualizer shows something moving.
pub fn schedule() {
    let Some(ui) = window() else { return };
    // never panics when the player is busy (then it counts as playing; the next frame checks again)
    let playing = crate::player::get().is_some_and(|p| p.try_borrow().map_or(true, |p| p.is_playing()));
    let fs = ui.get_fs_open();
    let bg = ui.get_bg_vis() && !fs;
    let settled = SETTLED.load(Ordering::Acquire);
    let force = FORCE.load(Ordering::Acquire);
    let first = ui.global::<Deck>().get_vis_on() && !DRAWN.load(Ordering::Acquire);
    let run = !crate::visual::light() && ((fs && (playing || force || !settled || first)) || (bg && (playing || force || !settled)));
    give_way(&ui, run && fs);
    VIS.with(|v| {
        let mut v = v.borrow_mut();
        if !run {
            v.timer = None;
            v.last = None;
            return;
        }
        if v.timer.is_some() {
            return;
        }
        let t = slint::Timer::default();
        t.start(slint::TimerMode::Repeated, Duration::from_millis(16), frame);
        v.timer = Some(t);
        // the frames start again after a pause in drawing: no fake drop from a stale loudness memory
        REST.store(true, Ordering::Release);
    });
}

/// The library's analysis waits while the full screen moves (and can be seen).
fn give_way(ui: &MainWindow, moving: bool) {
    use slint::winit_030::WinitWindowAccessor;
    let seen = || ui.window().is_visible() && !ui.window().with_winit_window(|w| w.is_minimized()).flatten().unwrap_or(false);
    crate::library::scanner::GIVE_WAY.store(moving && seen(), Ordering::Release);
}

/// What the thread draws.
#[derive(Clone, Copy, PartialEq)]
enum Picture {
    /// The small soft field behind the library.
    Background,
    /// The sharp one behind the full-screen player.
    Full,
    /// Only the sound is analysed (the disc's pulse).
    None,
}

/// One frame of a visualizer for its thread: the sound since the last one and the picture's size.
struct Job {
    picture: Picture,
    samples: Option<Vec<f32>>,
    dt: f32,
    bpm: Option<f64>,
    tempo: f32,
    w: usize,
    h: usize,
    scale: f32,
    rate: u32,
}

/// The thread is drawing a frame (a new one is only sent when it is done: never a queue of old ones).
static BUSY: AtomicBool = AtomicBool::new(false);
/// Its sound analysis has calmed down (nothing left moving after the music stopped).
static SETTLED: AtomicBool = AtomicBool::new(true);
/// The frames start again after a pause: the analysis forgets its loudness memory.
static REST: AtomicBool = AtomicBool::new(false);
/// The full screen has had a picture (opened while paused, it still gets one).
static DRAWN: AtomicBool = AtomicBool::new(false);
/// The benchmarks move the visualizers and the disc without music.
pub static FORCE: AtomicBool = AtomicBool::new(false);

thread_local! {
    static TX: RefCell<Option<std::sync::mpsc::Sender<Job>>> = const { RefCell::new(None) };
}

/// Hands a frame to the visualizers' thread, false when it is still busy. The fields, the blur and the sound analysis
/// took several milliseconds of the UI thread every 16 ms: scrolling stuttered.
fn send(job: Job) -> bool {
    if BUSY.swap(true, Ordering::AcqRel) {
        return false;
    }
    let sent = TX.with(|t| {
        let mut t = t.borrow_mut();
        let tx = t.get_or_insert_with(|| {
            let (tx, rx) = std::sync::mpsc::channel::<Job>();
            let _ = std::thread::Builder::new().name("visualizer".into()).spawn(move || worker(rx));
            tx
        });
        tx.send(job).is_ok()
    });
    if !sent {
        BUSY.store(false, Ordering::Release);
    }
    sent
}

/// Three pictures in turn: the one on screen is never drawn into.
#[derive(Default)]
struct Pictures {
    bufs: [Option<SharedPixelBuffer<Rgba8Pixel>>; 3],
    next: usize,
}

impl Pictures {
    fn draw(&mut self, w: usize, h: usize, f: impl FnOnce(&mut [u8])) -> SharedPixelBuffer<Rgba8Pixel> {
        let b = &mut self.bufs[self.next];
        self.next = (self.next + 1) % 3;
        if b.as_ref().is_none_or(|b| b.width() != w as u32 || b.height() != h as u32) {
            *b = Some(SharedPixelBuffer::new(w as u32, h as u32));
        }
        let b = b.as_mut().unwrap();
        f(b.make_mut_bytes());
        b.clone()
    }
}

fn worker(rx: std::sync::mpsc::Receiver<Job>) {
    crate::sys::below_normal_thread();
    let mut analysis: Option<(u32, Analysis)> = None;
    let (mut soft, mut full): (Option<Field>, Option<Field>) = (None, None);
    let mut pictures = Pictures::default();
    let mut tick = 0u32;
    let mut last = Picture::None;
    while let Ok(job) = rx.recv() {
        let (w, h) = (job.w, job.h);
        if analysis.as_ref().is_none_or(|(r, _)| *r != job.rate) {
            analysis = Some((job.rate, Analysis::new(job.rate)));
        }
        let Some((_, a)) = analysis.as_mut() else { continue };
        if REST.swap(false, Ordering::AcqRel) {
            a.rest();
        }
        a.update(job.samples.as_deref(), job.dt, job.bpm, job.tempo);
        SETTLED.store(a.settled(), Ordering::Release);
        if job.picture != last {
            // the other field's pictures have another size: their memory goes
            pictures = Pictures::default();
            last = job.picture;
        }
        let out = match job.picture {
            Picture::None => None,
            Picture::Background => {
                // drawn at a fifth of the size, then truly blurred (a near-Gaussian, in floating point, dithered back
                // to 8 bit) so the stretched picture is smooth instead of blocky and banded
                let s = job.scale / 5.0;
                if soft.as_ref().is_none_or(|f| f.width != w || f.height != h) {
                    soft = Some(Field::new_filled(w, h, s, w as f32 / s * 0.5, h as f32 / s * 0.45));
                }
                let Some(f) = soft.as_mut() else { continue };
                tick = tick.wrapping_add(1);
                Some(pictures.draw(w, h, |px| {
                    f.draw(px, a, job.dt, s, None);
                    soften(px, w, h, ((4.0 * job.scale) as usize).clamp(2, 8), tick);
                }))
            }
            Picture::Full => {
                if full.as_ref().is_none_or(|f| f.width != w || f.height != h) {
                    // centred on the disc (left half, a bit above the middle)
                    let (lw, lh) = (w as f32 / job.scale, h as f32 / job.scale);
                    let mut f = Field::new(w, h, job.scale, lw * 0.27, lh * 0.42);
                    if let Some(old) = &full {
                        f.carry_from(old);
                    }
                    full = Some(f);
                }
                let Some(f) = full.as_mut() else { continue };
                let t0 = Instant::now();
                let out = pictures.draw(w, h, |px| f.draw(px, a, job.dt, job.scale, None));
                prof("full screen field", t0);
                Some(out)
            }
        };
        let (picture, disc) = (job.picture, a.disc_scale());
        let _ = slint::invoke_from_event_loop(move || {
            BUSY.store(false, Ordering::Release);
            let Some(ui) = window() else { return };
            DISC.set(disc);
            let Some(out) = out else { return };
            let fs = ui.get_fs_open();
            if picture == Picture::Full {
                DRAWN.store(true, Ordering::Release);
                if fs {
                    ui.global::<Deck>().set_vis_frame(Image::from_rgba8_premultiplied(out));
                }
            } else if ui.get_bg_vis() && !fs {
                ui.set_bg_frame(Image::from_rgba8_premultiplied(out));
            }
        });
    }
}

thread_local! {
    /// How far the disc swells with the music right now.
    static DISC: std::cell::Cell<f32> = const { std::cell::Cell::new(1.0) };
}

thread_local! {
    /// The blur's two work buffers and its brightness gain (smoothed from frame to frame).
    static SOFT: RefCell<(Vec<f32>, Vec<f32>, f32)> = const { RefCell::new((Vec::new(), Vec::new(), 1.0)) };
}

/// Blurs an RGBA picture in place: three box blurs (horizontal + vertical each) are close to a Gaussian. Works in
/// floating point and dithers on the way back, so dark soft gradients do not band.
fn soften(px: &mut [u8], w: usize, h: usize, r: usize, tick: u32) {
    if w < 2 || h < 2 || px.len() < w * h * 4 {
        return;
    }
    SOFT.with(|s| {
        let mut s = s.borrow_mut();
        let (a, b, gain) = &mut *s;
        a.clear();
        a.extend(px[..w * h * 4].iter().map(|v| *v as f32));
        b.resize(a.len(), 0.0);
        let peak_before = a.iter().skip(3).step_by(4).fold(0.0f32, |m, v| m.max(*v));
        for _ in 0..3 {
            blur_pass(a, b, w, h, r, true);
            blur_pass(b, a, w, h, r, false);
        }
        // a blur spreads thin bright lines until they are barely there: the brightest glow is lifted back to
        // most of what it was (the gain glides, so it does not pump with every beat)
        let peak_after = a.iter().skip(3).step_by(4).fold(0.0f32, |m, v| m.max(*v));
        let target = if peak_after > 0.5 { (0.85 * peak_before / peak_after).clamp(1.0, 14.0) } else { *gain };
        *gain += (target - *gain) * 0.08;
        let g = *gain;
        // whole pixels, capped where the alpha would overflow: scaling each channel up to 255 on its own turned
        // the bright parts white (the hue was lost)
        if g > 1.001 {
            for p in a.chunks_exact_mut(4) {
                let f = if p[3] > 0.5 { g.min(255.0 / p[3]) } else { g };
                for v in p.iter_mut() {
                    *v *= f;
                }
            }
        }
        // triangular dither, a different pattern each frame (no fixed grain)
        let mut x: u32 = tick.wrapping_mul(0x9e37_79b9) | 1;
        for (o, v) in px.iter_mut().zip(a.iter()) {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            let n = ((x & 0xff) as f32 + ((x >> 8) & 0xff) as f32) / 255.0 - 1.0;
            *o = (v + n * 0.5).round().clamp(0.0, 255.0) as u8;
        }
    });
}

/// One box blur of radius `r` along rows (`horizontal`) or columns, `src` -> `dst`, edges clamped. A running sum per
/// channel; the columns are summed a whole row at a time, so memory is read in order.
fn blur_pass(src: &[f32], dst: &mut [f32], w: usize, h: usize, r: usize, horizontal: bool) {
    let inv = 1.0 / (2 * r + 1) as f32;
    let row = |y: usize| &src[y * w * 4..(y + 1) * w * 4];
    if horizontal {
        for y in 0..h {
            let (from, to) = (row(y).as_chunks::<4>().0, dst[y * w * 4..(y + 1) * w * 4].as_chunks_mut::<4>().0);
            let mut sum = [0.0f32; 4];
            for i in -(r as isize)..=r as isize {
                let p = from[i.clamp(0, w as isize - 1) as usize];
                (0..4).for_each(|c| sum[c] += p[c]);
            }
            for x in 0..w {
                let (add, sub) = (from[(x + r + 1).min(w - 1)], from[x.saturating_sub(r)]);
                for c in 0..4 {
                    to[x][c] = sum[c] * inv;
                    sum[c] += add[c] - sub[c];
                }
            }
        }
        return;
    }
    let mut sum = vec![0.0f32; w * 4];
    for i in -(r as isize)..=r as isize {
        sum.iter_mut().zip(row(i.clamp(0, h as isize - 1) as usize)).for_each(|(s, v)| *s += v);
    }
    for y in 0..h {
        let (add, sub) = (row((y + r + 1).min(h - 1)), row(y.saturating_sub(r)));
        for (((s, d), a), b) in sum.iter_mut().zip(&mut dst[y * w * 4..(y + 1) * w * 4]).zip(add).zip(sub) {
            *d = *s * inv;
            *s += a - b;
        }
    }
}

fn frame() {
    let Some(ui) = window() else { return };
    let deck = ui.global::<Deck>();
    let fs = ui.get_fs_open();
    let bg = ui.get_bg_vis() && !fs;
    let force = FORCE.load(Ordering::Acquire);
    let samples = crate::player::get().and_then(|p| p.try_borrow().ok().and_then(|p| p.scope(16384)));
    let playing = samples.is_some();
    let still = crate::ui::app().is_some_and(|a| a.borrow().cfg.still_cover);
    let keep = VIS.with(|v| {
        let mut v = v.borrow_mut();
        let v = &mut *v;
        let now = Instant::now();
        let dt = v.last.map_or(1.0 / 60.0, |t| now.duration_since(t).as_secs_f32().clamp(0.001, 0.05));
        v.last = Some(now);
        let tempo = crate::sound::get().map_or(1.0, |s| s.borrow().rack.values[2] as f32);
        let scale = ui.window().scale_factor();
        let size = ui.window().size();
        let (pw, ph) = (size.width as usize, size.height as usize);
        let sees = fs && deck.get_vis_on();
        if pw > 0 && ph > 0 && (fs || bg) {
            let (picture, w, h) = if sees {
                (Picture::Full, pw, ph)
            } else if bg {
                (Picture::Background, (pw / 5).max(2), (ph / 5).max(2))
            } else {
                (Picture::None, 0, 0)
            };
            v.owed = (v.owed + dt).min(0.05);
            if send(Job { picture, samples, dt: v.owed, bpm: v.bpm, tempo, w, h, scale, rate: v.rate }) {
                v.owed = 0.0;
            }
        }
        let going = playing || force || !SETTLED.load(Ordering::Acquire);
        if !fs {
            return bg && going;
        }
        // the disc turns while playing (7 s a turn at normal speed, faster or slower with the tempo) and pulses on
        // the bass; the pulse eases in over the first second and a half of playback and is smoothed, so a start or a
        // loud first beat does not throw the disc
        if (playing || force) && !still {
            v.angle = (v.angle + dt * 360.0 / 7.0 * tempo.max(0.1)) % 360.0;
            v.pulse_in = (v.pulse_in + dt / 1.5).min(1.0);
        } else if !playing {
            v.pulse_in = 0.0;
        }
        let ease = v.pulse_in * v.pulse_in * (3.0 - 2.0 * v.pulse_in);
        let target = if still { 1.0 } else { 1.0 + (DISC.get() - 1.0) * ease };
        v.pulse += (target - v.pulse) * (1.0 - (-dt / 0.06).exp());
        deck.set_disc_angle(v.angle);
        deck.set_disc_scale(v.pulse);
        going || (sees && !DRAWN.load(Ordering::Acquire))
    });
    let keep = keep && !crate::visual::light();
    give_way(&ui, keep && fs);
    if !keep {
        VIS.with(|v| {
            let mut v = v.borrow_mut();
            v.timer = None;
            v.last = None;
        });
    }
}

pub fn wire(ui: &MainWindow) {
    ui.on_open_fullscreen(|| toggle(false));
    ui.on_open_mini(crate::mini::toggle);
    ui.on_fullscreen_track(|t| {
        crate::player::play_from_view(t as usize);
        toggle(true);
    });
    ui.on_close_fullscreen(|| {
        if let Some(ui) = window() {
            ui.set_fs_open(false);
        }
        schedule();
        crate::sound::spectrum_schedule();
    });
    let d = ui.global::<Deck>();
    d.on_toggle_vis(|| {
        if crate::visual::refuse() {
            return;
        }
        if let Some(ui) = window() {
            let d = ui.global::<Deck>();
            d.set_vis_on(!d.get_vis_on());
        }
        schedule();
    });
    d.on_set_sound_scope(crate::sound::set_scope);
}

#[cfg(test)]
mod soften_tests {
    use super::{blur_pass, soften};

    /// Each value of a blurred picture is the plain average of its neighbours.
    #[test]
    fn the_running_sums_are_the_average() {
        let (w, h, r) = (23usize, 9usize, 5isize);
        let src: Vec<f32> = (0..w * h * 4).map(|i| (i * 7919 % 256) as f32).collect();
        for horizontal in [true, false] {
            let mut dst = vec![0.0; src.len()];
            blur_pass(&src, &mut dst, w, h, r as usize, horizontal);
            for (i, d) in dst.iter().enumerate() {
                let (c, x, y) = (i % 4, (i / 4 % w) as isize, (i / 4 / w) as isize);
                let at = |k: isize| if horizontal { ((x + k).clamp(0, w as isize - 1), y) } else { (x, (y + k).clamp(0, h as isize - 1)) };
                let mean = (-r..=r).map(|k| { let (x, y) = at(k); src[(y as usize * w + x as usize) * 4 + c] }).sum::<f32>() / (2 * r + 1) as f32;
                assert!((d - mean).abs() < 0.01, "{d} instead of {mean}");
            }
        }
    }

    /// A hard edge becomes a soft ramp: no value jumps by more than a few steps between neighbours.
    #[test]
    fn edges_become_smooth() {
        let (w, h) = (64, 8);
        let mut px = vec![0u8; w * h * 4];
        for y in 0..h {
            for x in w / 2..w {
                px[(y * w + x) * 4..(y * w + x) * 4 + 4].copy_from_slice(&[200, 120, 255, 255]);
            }
        }
        soften(&mut px, w, h, 6, 1);
        let row: Vec<i32> = (0..w).map(|x| px[(4 * w + x) * 4] as i32).collect();
        let step = row.windows(2).map(|p| (p[1] - p[0]).abs()).max().unwrap();
        assert!(step <= 14, "largest step {step}: {row:?}");
        assert!(row[0] <= 2 && row[w - 1] >= 198, "{row:?}");
    }

    /// A one-pixel line stays visible after the blur (it used to fade to almost nothing).
    #[test]
    fn thin_lines_keep_their_glow() {
        let (w, h) = (64, 64);
        let mut peak = 0;
        // a few frames, so the smoothed gain settles
        for tick in 0..60 {
            let mut px = vec![0u8; w * h * 4];
            for x in 0..w {
                px[(32 * w + x) * 4..(32 * w + x) * 4 + 4].copy_from_slice(&[255, 255, 255, 255]);
            }
            soften(&mut px, w, h, 4, tick);
            peak = (0..h).map(|y| px[(y * w + 10) * 4 + 3]).max().unwrap();
        }
        assert!(peak >= 160, "the line's glow peaks at {peak}");
    }
}
