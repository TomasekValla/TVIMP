//! The full-screen player (mockup layout, naTiVeFS content) and both visualizers: the naTiVeFS particle field
//! behind the full-screen player, and the same field small, soft and dark behind the library ("background
//! visualizer"). One frame timer drives them; it runs only while something visible moves.

use std::cell::RefCell;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use slint::{ComponentHandle, Image, Rgba8Pixel, SharedPixelBuffer};
use tvimp_audio::vis::{Analysis, Field};

use crate::{Deck, MainWindow};

struct Vis {
    analysis: Option<Analysis>,
    field: Option<Field>,
    bg_field: Option<Field>,
    bufs: [Option<SharedPixelBuffer<Rgba8Pixel>>; 2],
    bg_buf: Option<SharedPixelBuffer<Rgba8Pixel>>,
    /// Counts background frames (the dither pattern changes with it).
    bg_tick: u32,
    next: usize,
    last: Option<Instant>,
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
        analysis: None,
        field: None,
        bg_field: None,
        bufs: [None, None],
        bg_buf: None,
        bg_tick: 0,
        next: 0,
        last: None,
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
        if v.rate != rate {
            v.analysis = None;
        }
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
    let settled = VIS.with(|v| v.borrow().analysis.as_ref().is_none_or(Analysis::settled));
    let bg_settled = BG_SETTLED.load(Ordering::Acquire) && !FORCE_BG.load(Ordering::Acquire);
    let run = (fs && (playing || !settled || (ui.global::<Deck>().get_vis_on() && VIS.with(|v| v.borrow().field.is_none()))))
        || (bg && (playing || !bg_settled));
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
        if let Some(a) = v.analysis.as_mut() {
            a.rest();
        }
        BG_REST.store(true, Ordering::Release);
    });
}

/// One frame of the background visualizer for its thread: the sound since the last one and the picture's size.
struct BgJob {
    samples: Option<Vec<f32>>,
    dt: f32,
    bpm: Option<f64>,
    tempo: f32,
    w: usize,
    h: usize,
    scale: f32,
    rate: u32,
}

/// The background thread is drawing a frame (a new one is only sent when it is done: never a queue of old ones).
static BG_BUSY: AtomicBool = AtomicBool::new(false);
/// Its sound analysis has calmed down (nothing left moving after the music stopped).
static BG_SETTLED: AtomicBool = AtomicBool::new(true);
/// The frames start again after a pause: the analysis forgets its loudness memory.
static BG_REST: AtomicBool = AtomicBool::new(false);
/// The benchmark runs the background visualizer without music (`TVIMP_SNAP_BGVIS`).
pub static FORCE_BG: AtomicBool = AtomicBool::new(false);

thread_local! {
    static BG_TX: RefCell<Option<std::sync::mpsc::Sender<BgJob>>> = const { RefCell::new(None) };
}

/// Hands a frame to the background visualizer's thread. The field, its blur and the sound analysis took several
/// milliseconds of the UI thread every 16 ms: scrolling the library behind it stuttered.
fn bg_send(job: BgJob) {
    if BG_BUSY.swap(true, Ordering::AcqRel) {
        return;
    }
    let sent = BG_TX.with(|t| {
        let mut t = t.borrow_mut();
        let tx = t.get_or_insert_with(|| {
            let (tx, rx) = std::sync::mpsc::channel::<BgJob>();
            let _ = std::thread::Builder::new().name("bg-visualizer".into()).spawn(move || bg_worker(rx));
            tx
        });
        tx.send(job).is_ok()
    });
    if !sent {
        BG_BUSY.store(false, Ordering::Release);
    }
}

fn bg_worker(rx: std::sync::mpsc::Receiver<BgJob>) {
    crate::sys::below_normal_thread();
    let mut analysis: Option<(u32, Analysis)> = None;
    let mut field: Option<Field> = None;
    let mut bufs: [Option<SharedPixelBuffer<Rgba8Pixel>>; 3] = [None, None, None];
    let mut next = 0usize;
    let mut tick = 0u32;
    while let Ok(job) = rx.recv() {
        let (bw, bh) = (job.w, job.h);
        if analysis.as_ref().is_none_or(|(r, _)| *r != job.rate) {
            analysis = Some((job.rate, Analysis::new(job.rate)));
        }
        let Some((_, a)) = analysis.as_mut() else { continue };
        if BG_REST.swap(false, Ordering::AcqRel) {
            a.rest();
        }
        a.update(job.samples.as_deref(), job.dt, job.bpm, job.tempo);
        BG_SETTLED.store(a.settled(), Ordering::Release);
        // the background field: drawn at a fifth of the size, then truly blurred (a near-Gaussian, in floating
        // point, dithered back to 8 bit) so the stretched picture is smooth instead of blocky and banded
        let s = job.scale / 5.0;
        if field.as_ref().is_none_or(|f| f.width != bw || f.height != bh) {
            field = Some(Field::new_filled(bw, bh, s, bw as f32 / s * 0.5, bh as f32 / s * 0.45));
        }
        // three pictures in turn: the one on screen is never drawn into
        let i = next;
        next = (next + 1) % 3;
        if bufs[i].as_ref().is_none_or(|b| b.width() != bw as u32 || b.height() != bh as u32) {
            bufs[i] = Some(SharedPixelBuffer::new(bw as u32, bh as u32));
        }
        let (Some(f), Some(buf)) = (field.as_mut(), bufs[i].as_mut()) else { continue };
        f.draw(buf.make_mut_bytes(), a, job.dt, s, None);
        tick = tick.wrapping_add(1);
        soften(buf.make_mut_bytes(), bw, bh, ((4.0 * job.scale) as usize).clamp(2, 8), tick);
        let out = buf.clone();
        let _ = slint::invoke_from_event_loop(move || {
            BG_BUSY.store(false, Ordering::Release);
            if let Some(ui) = window() {
                if ui.get_bg_vis() && !ui.get_fs_open() {
                    ui.set_bg_frame(Image::from_rgba8_premultiplied(out));
                }
            }
        });
    }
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

/// One box blur of radius `r` along rows (`horizontal`) or columns, `src` -> `dst`, edges clamped.
fn blur_pass(src: &[f32], dst: &mut [f32], w: usize, h: usize, r: usize, horizontal: bool) {
    let (len, lines) = if horizontal { (w, h) } else { (h, w) };
    let at = |line: usize, i: usize| if horizontal { (line * w + i) * 4 } else { (i * w + line) * 4 };
    let inv = 1.0 / (2 * r + 1) as f32;
    for line in 0..lines {
        for c in 0..4 {
            let get = |i: isize| src[at(line, i.clamp(0, len as isize - 1) as usize) + c];
            let mut sum: f32 = (-(r as isize)..=r as isize).map(get).sum();
            for i in 0..len {
                dst[at(line, i) + c] = sum * inv;
                sum += get(i as isize + r as isize + 1) - get(i as isize - r as isize);
            }
        }
    }
}

fn frame() {
    let Some(ui) = window() else { return };
    let deck = ui.global::<Deck>();
    let fs = ui.get_fs_open();
    let bg = ui.get_bg_vis() && !fs;
    let samples = crate::player::get().and_then(|p| p.try_borrow().ok().and_then(|p| p.scope(16384)));
    let playing = samples.is_some();
    let still = crate::ui::app().is_some_and(|a| a.borrow().cfg.still_cover);
    let keep = VIS.with(|v| {
        let mut v = v.borrow_mut();
        let v = &mut *v;
        let now = Instant::now();
        let dt = v.last.map_or(1.0 / 60.0, |t| now.duration_since(t).as_secs_f32().clamp(0.001, 0.05));
        v.last = Some(now);
        let rate = v.rate;
        let tempo = crate::sound::get().map_or(1.0, |s| s.borrow().rack.values[2] as f32);
        let scale = ui.window().scale_factor();
        let size = ui.window().size();
        let (pw, ph) = (size.width as usize, size.height as usize);
        if bg && pw > 0 {
            bg_send(BgJob { samples: samples.clone(), dt, bpm: v.bpm, tempo, w: (pw / 5).max(2), h: (ph / 5).max(2), scale, rate });
        }
        if !fs {
            return bg && (playing || !BG_SETTLED.load(Ordering::Acquire) || FORCE_BG.load(Ordering::Acquire));
        }
        let a = v.analysis.get_or_insert_with(|| Analysis::new(rate));
        a.update(samples.as_deref(), dt, v.bpm, tempo);
        // the disc turns while playing (7 s a turn at normal speed, faster or slower with the tempo) and pulses on
        // the bass; the pulse eases in over the first second and a half of playback and is smoothed, so a start or a
        // loud first beat does not throw the disc
        if playing && !still {
            v.angle = (v.angle + dt * 360.0 / 7.0 * tempo.max(0.1)) % 360.0;
            v.pulse_in = (v.pulse_in + dt / 1.5).min(1.0);
        } else if !playing {
            v.pulse_in = 0.0;
        }
        let ease = v.pulse_in * v.pulse_in * (3.0 - 2.0 * v.pulse_in);
        let target = if still { 1.0 } else { 1.0 + (a.disc_scale() - 1.0) * ease };
        v.pulse += (target - v.pulse) * (1.0 - (-dt / 0.06).exp());
        deck.set_disc_angle(v.angle);
        deck.set_disc_scale(v.pulse);
        if fs && deck.get_vis_on() && pw > 0 && ph > 0 {
            if v.field.as_ref().is_none_or(|f| f.width != pw || f.height != ph) {
                // centred on the disc (left half, a bit above the middle)
                let (lw, lh) = (pw as f32 / scale, ph as f32 / scale);
                let mut f = Field::new(pw, ph, scale, lw * 0.27, lh * 0.42);
                if let Some(old) = &v.field {
                    f.carry_from(old);
                }
                v.field = Some(f);
            }
            let i = v.next;
            v.next = 1 - i;
            if v.bufs[i].as_ref().is_none_or(|b| b.width() != pw as u32 || b.height() != ph as u32) {
                v.bufs[i] = Some(SharedPixelBuffer::new(pw as u32, ph as u32));
            }
            if let (Some(f), Some(buf), Some(a)) = (v.field.as_mut(), v.bufs[i].as_mut(), v.analysis.as_ref()) {
                let t0 = Instant::now();
                f.draw(buf.make_mut_bytes(), a, dt, scale, None);
                deck.set_vis_frame(Image::from_rgba8_premultiplied(buf.clone()));
                prof("full screen field", t0);
            }
        }
        playing || !v.analysis.as_ref().is_none_or(Analysis::settled)
    });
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
    use super::soften;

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
