//! Rounded pictures without clipping. The software renderer ignores corner radii when it clips, and clipping to a
//! rounded shape makes femtovg draw every cover into an extra layer. So the round corners (and the disc's circle) are
//! baked into the pictures' alpha here, once, and kept in a small cache.
//!
//! The typographic placeholder's background (tint plus a soft glow) is painted here too, with a little noise
//! (dithering) so the glow fades smoothly instead of in visible rings (banding).

use std::cell::RefCell;
use std::collections::{HashMap, HashSet, VecDeque};
use std::time::{Duration, Instant};

use slint::{ComponentHandle, Image, Rgba8Pixel, SharedPixelBuffer};

use crate::{Art, MainWindow, Shapes};

const CAPACITY: usize = 700;

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct Key {
    /// A fingerprint of the source picture (or of the placeholder's colours).
    source: u64,
    /// Corner radius in steps of 0.4 % of the side (125 = a circle).
    radius: i32,
    /// Which corners are round: 1 top left, 2 top right, 4 bottom left, 8 bottom right.
    corners: i32,
    /// Output side in pixels.
    side: u32,
}

#[derive(Default)]
struct Cache {
    images: HashMap<Key, Image>,
    order: VecDeque<Key>,
}

impl Cache {
    fn get_or(&mut self, key: Key, make: impl FnOnce() -> Image) -> Image {
        if let Some(i) = self.images.get(&key) {
            return i.clone();
        }
        let img = make();
        self.images.insert(key, img.clone());
        self.order.push_back(key);
        while self.order.len() > CAPACITY {
            if let Some(old) = self.order.pop_front() {
                self.images.remove(&old);
            }
        }
        img
    }
}

thread_local! {
    static CACHE: RefCell<Cache> = RefCell::new(Cache::default());
}

thread_local! {
    /// The scroll benchmark: time in the painters (round, art): total ms, calls, worst ms.
    pub static PAINT_TIME: RefCell<[(f64, u32, f64); 2]> = const { RefCell::new([(0.0, 0, 0.0); 2]) };
}

fn timed(which: usize, f: impl FnOnce() -> Image) -> Image {
    let t = Instant::now();
    let out = f();
    let e = t.elapsed().as_secs_f64() * 1000.0;
    PAINT_TIME.with(|p| {
        let mut p = p.borrow_mut();
        p[which].0 += e;
        p[which].1 += 1;
        p[which].2 = p[which].2.max(e);
    });
    out
}

pub fn wire(ui: &MainWindow) {
    let g = ui.global::<Shapes>();
    // the last argument (Shapes.gen) only makes Slint ask again when copies finished in the background
    g.on_round(|img, radius, corners, size, _gen| timed(0, || round(&img, radius, corners, size)));
    g.on_art(|art, radius, corners, size| timed(1, || placeholder(&art, radius, corners, size)));
    g.on_vinyl(|art, size| vinyl(&art, size));
    g.on_sheen(sheen);
    g.on_shadow(shadow);
    g.on_brand(brand);
    g.set_ready(true);
}

/// The TVFS accent (teal to violet at 135 degrees) on a rounded rectangle of `w` x `h` logical px with corner radius
/// `r`, painted at twice the size: the software renderer draws gradient backgrounds without their round corners.
fn brand(w: i32, h: i32, r: i32) -> Image {
    let (w, h) = (w.max(1), h.max(1));
    let mut source = 0xcbf2_9ce4_8422_2325u64;
    fnv(&mut source, &w.to_le_bytes());
    fnv(&mut source, &h.to_le_bytes());
    fnv(&mut source, b"brand");
    let key = Key { source, radius: r, corners: 19, side: 0 };
    CACHE.with(|c| {
        c.borrow_mut().get_or(key, || {
            let (pw, ph) = ((w * 2) as u32, (h * 2) as u32);
            let rr = (r.max(0) as f32 * 2.0).min(pw.min(ph) as f32 / 2.0);
            let (hw, hh) = (pw as f32 / 2.0, ph as f32 / 2.0);
            let (a, b) = ([0.0f32, 230.0, 189.0], [132.0f32, 85.0, 255.0]);
            let mut px = vec![0u8; (pw * ph * 4) as usize];
            for y in 0..ph {
                for x in 0..pw {
                    let fx = x as f32 + 0.5;
                    let fy = y as f32 + 0.5;
                    // rounded-rectangle distance: negative inside
                    let qx = (fx - hw).abs() - (hw - rr);
                    let qy = (fy - hh).abs() - (hh - rr);
                    let dist = (qx.max(0.0).powi(2) + qy.max(0.0).powi(2)).sqrt() + qx.max(qy).min(0.0) - rr;
                    let cover = (0.5 - dist).clamp(0.0, 1.0);
                    if cover <= 0.0 {
                        continue;
                    }
                    // 135 degrees: from the top left corner to the bottom right one
                    let t = ((fx / pw as f32) * pw as f32 + (fy / ph as f32) * ph as f32) / (pw + ph) as f32;
                    let i = ((y * pw + x) * 4) as usize;
                    for ch in 0..3 {
                        let v = a[ch] + (b[ch] - a[ch]) * t + noise(x, y, ch as u32 + 11) * 0.8;
                        px[i + ch] = v.round().clamp(0.0, 255.0) as u8;
                    }
                    px[i + 3] = (cover * 255.0).round() as u8;
                }
            }
            Image::from_rgba8(SharedPixelBuffer::clone_from_slice(&px, pw, ph))
        })
    })
}

/// A soft round shadow for the disc (drop shadows are drawn as rectangles by the software renderer). The disc fills
/// the middle two thirds of the picture.
fn shadow(size: i32) -> Image {
    let side = side_for(size, 900);
    let key = Key { source: 0x5ad0_0001, radius: 125, corners: 18, side };
    CACHE.with(|c| {
        c.borrow_mut().get_or(key, || {
            let s = side as f32;
            let rad = s / 2.0;
            let edge = s / 3.0;
            let blur = s * 0.13;
            let mut px = vec![0u8; (side * side * 4) as usize];
            for y in 0..side {
                for x in 0..side {
                    let fx = x as f32 + 0.5 - rad;
                    let fy = y as f32 + 0.5 - rad;
                    let d = (fx * fx + fy * fy).sqrt();
                    let t = ((d - (edge - blur)) / (2.0 * blur)).clamp(0.0, 1.0);
                    let a = 0.78 * (1.0 - t * t * (3.0 - 2.0 * t));
                    let i = ((y * side + x) * 4) as usize;
                    px[i + 3] = (a * 255.0 + noise(x, y, 9) * 0.6).round().clamp(0.0, 255.0) as u8;
                }
            }
            Image::from_rgba8(SharedPixelBuffer::clone_from_slice(&px, side, side))
        })
    })
}

/// The record for a track without a cover: black grooves with gaps between "tracks", a label in the placeholder
/// colours and the spindle hole. It turns as a whole; the light on it is [`sheen`], which stays still.
fn vinyl(art: &Art, size: i32) -> Image {
    let side = side_for(size, 1200);
    let (t, g) = (art.tint, art.glow);
    let mut source = 0xcbf2_9ce4_8422_2325u64;
    fnv(&mut source, &[t.red(), t.green(), t.blue(), t.alpha(), g.red(), g.green(), g.blue(), g.alpha(), 2]);
    let key = Key { source, radius: 125, corners: 16, side };
    CACHE.with(|c| {
        c.borrow_mut().get_or(key, || {
            let s = side as f32;
            let rad = s / 2.0;
            let tint = [t.red() as f32, t.green() as f32, t.blue() as f32];
            let glow = [g.red() as f32, g.green() as f32, g.blue() as f32];
            let strength = g.alpha() as f32 / 255.0;
            let label = 0.34;
            let mut px = vec![0u8; (side * side * 4) as usize];
            for y in 0..side {
                for x in 0..side {
                    let fx = x as f32 + 0.5 - rad;
                    let fy = y as f32 + 0.5 - rad;
                    let dist = (fx * fx + fy * fy).sqrt();
                    let r = dist / rad;
                    let edge = (rad - dist + 0.5).clamp(0.0, 1.0);
                    if edge <= 0.0 {
                        continue;
                    }
                    let i = ((y * side + x) * 4) as usize;
                    let rgb: [f32; 3] = if r < 0.028 {
                        // the spindle hole
                        [5.0, 7.0, 11.0]
                    } else if r < label {
                        // the label: the placeholder tint and glow, a thin darker ring at its edge
                        let lx = (fx / (label * rad) + 1.0) / 2.0;
                        let ly = (fy / (label * rad) + 1.0) / 2.0;
                        let d = (((lx - 0.8).powi(2) + (ly - 0.15).powi(2)).sqrt() / 0.95).min(1.0);
                        let a = strength * (1.0 - d * d).powi(2);
                        let ring = if r > label - 0.012 { 0.75 } else { 1.0 };
                        let mut c = [0.0; 3];
                        for ch in 0..3 {
                            c[ch] = (tint[ch] * (1.0 - a) + glow[ch] * a) * ring;
                        }
                        c
                    } else {
                        // grooves: a fine ripple, darker gaps between tracks, glossier lead-in and run-out
                        let groove = (dist * std::f32::consts::TAU / 2.6).sin() * 2.2;
                        let gap = [0.52f32, 0.66, 0.79, 0.90].iter().map(|g| (1.0 - ((r - g).abs() / 0.006)).max(0.0)).fold(0.0, f32::max);
                        let gloss = if r < label + 0.03 || r > 0.965 { 5.0 } else { 0.0 };
                        let v = 15.0 + groove + gloss - gap * 7.0;
                        [v, v + 1.5, v + 4.0]
                    };
                    for ch in 0..3 {
                        let v = rgb[ch] + noise(x, y, ch as u32 + 7) * 0.9;
                        px[i + ch] = v.round().clamp(0.0, 255.0) as u8;
                    }
                    px[i + 3] = (edge * 255.0).round() as u8;
                }
            }
            Image::from_rgba8(SharedPixelBuffer::clone_from_slice(&px, side, side))
        })
    })
}

/// The still light on a turning record: two soft wedges of reflection across the grooves and a faint rim.
fn sheen(size: i32) -> Image {
    let side = side_for(size, 1200);
    let key = Key { source: 0x5eee_0001, radius: 125, corners: 17, side };
    CACHE.with(|c| {
        c.borrow_mut().get_or(key, || {
            let s = side as f32;
            let rad = s / 2.0;
            let mut px = vec![0u8; (side * side * 4) as usize];
            for y in 0..side {
                for x in 0..side {
                    let fx = x as f32 + 0.5 - rad;
                    let fy = y as f32 + 0.5 - rad;
                    let dist = (fx * fx + fy * fy).sqrt();
                    let r = dist / rad;
                    if r > 1.0 {
                        continue;
                    }
                    let theta = fy.atan2(fx);
                    let lobe = (2.0 * (theta - std::f32::consts::FRAC_PI_4)).cos().max(0.0).powi(6);
                    let on_grooves = ((r - 0.36) / 0.04).clamp(0.0, 1.0) * ((0.985 - r) / 0.03).clamp(0.0, 1.0);
                    let rim = (1.0 - ((r - 0.994) / 0.006).abs()).max(0.0) * 0.10;
                    let a = (lobe * 0.085 * on_grooves + rim) * 255.0;
                    let i = ((y * side + x) * 4) as usize;
                    px[i] = 255;
                    px[i + 1] = 255;
                    px[i + 2] = 255;
                    px[i + 3] = (a + noise(x, y, 3) * 0.6).round().clamp(0.0, 255.0) as u8;
                }
            }
            Image::from_rgba8(SharedPixelBuffer::clone_from_slice(&px, side, side))
        })
    })
}

/// The output side for something shown `size` logical pixels wide: room for 2x screen scaling, in steps of 32 px.
fn side_for(size: i32, max: u32) -> u32 {
    let want = (size.max(16) as u32 * 2).div_ceil(32) * 32;
    want.min(max)
}

fn fnv(h: &mut u64, bytes: &[u8]) {
    for b in bytes {
        *h ^= *b as u64;
        *h = h.wrapping_mul(0x0100_0000_01b3);
    }
}

fn fingerprint(buf: &SharedPixelBuffer<Rgba8Pixel>) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    let (w, ht) = (buf.width(), buf.height());
    fnv(&mut h, &w.to_le_bytes());
    fnv(&mut h, &ht.to_le_bytes());
    let px = buf.as_slice();
    // a 12x12 grid of samples tells covers apart; identical pictures share their rounded copies anyway
    for gy in 0..12u32 {
        for gx in 0..12u32 {
            let x = (w.saturating_sub(1) * gx / 11) as usize;
            let y = (ht.saturating_sub(1) * gy / 11) as usize;
            if let Some(p) = px.get(y * w as usize + x) {
                fnv(&mut h, &[p.r, p.g, p.b, p.a]);
            }
        }
    }
    h
}

/// A picture with round corners: cropped to a centred square and scaled to the size it is shown at.
/// The rounded copy of a cover. A copy not made yet is made in the background (a resize and the anti-aliased
/// corners of a 400 px picture took milliseconds, right inside the frame: scrolling stuttered on every new row),
/// except for the first few within a short time budget, so a folder that opens shows round corners at once. Until
/// its copy is ready a cover shows as it is (rows are built three rows ahead, so that is off screen).
fn round(img: &Image, radius: i32, corners: i32, size: i32) -> Image {
    let Some(buf) = img.to_rgba8() else { return img.clone() };
    if buf.width() == 0 || buf.height() == 0 {
        return img.clone();
    }
    let src_side = buf.width().min(buf.height());
    let side = side_for(size, 1024).min(src_side.max(32));
    let key = Key { source: fingerprint(&buf), radius, corners, side };
    if let Some(done) = CACHE.with(|c| c.borrow().images.get(&key).cloned()) {
        return done;
    }
    // a little done right now (1.5 ms per frame), the rest by the baker thread; the budget is per frame (a clock
    // window kept refilling inside one long frame: a search page once rounded dozens of covers in a 95 ms frame)
    let now = Instant::now();
    let in_budget = BUDGET.with(|b| b.borrow().1 < Duration::from_micros(1500));
    if in_budget {
        let px = bake(&buf, src_side, side, radius, corners);
        let out = Image::from_rgba8(px);
        CACHE.with(|c| c.borrow_mut().get_or(key, || out.clone()));
        BUDGET.with(|b| b.borrow_mut().1 += now.elapsed());
        return out;
    }
    let fresh = PENDING.with(|p| p.borrow_mut().insert(key));
    if fresh {
        let tx = BAKER.with(|b| b.borrow().clone());
        let _ = tx.send((key, buf, src_side, side, radius, corners));
    }
    img.clone()
}

/// The square crop, resized to `side`, with the corners cut (any thread).
fn bake(buf: &SharedPixelBuffer<Rgba8Pixel>, src_side: u32, side: u32, radius: i32, corners: i32) -> SharedPixelBuffer<Rgba8Pixel> {
    let (w, h) = (buf.width(), buf.height());
    let Some(rgba) = image::RgbaImage::from_raw(w, h, buf.as_bytes().to_vec()) else { return buf.clone() };
    let x0 = (w - src_side) / 2;
    let y0 = (h - src_side) / 2;
    let square = image::imageops::crop_imm(&rgba, x0, y0, src_side, src_side).to_image();
    let mut out = if square.width() == side { square } else { image::imageops::resize(&square, side, side, image::imageops::FilterType::Triangle) };
    cut_corners(out.as_mut(), side, radius, corners);
    SharedPixelBuffer::clone_from_slice(out.as_raw(), side, side)
}

type BakeJob = (Key, SharedPixelBuffer<Rgba8Pixel>, u32, u32, i32, i32);

thread_local! {
    static BUDGET: RefCell<(Instant, Duration)> = RefCell::new((Instant::now(), Duration::ZERO));
    static PENDING: RefCell<HashSet<Key>> = RefCell::new(HashSet::new());
    /// Finished copies waiting to go into the cache; one refresh of the covers per frame at most.
    static DONE: RefCell<Vec<(Key, SharedPixelBuffer<Rgba8Pixel>)>> = const { RefCell::new(Vec::new()) };
    static BAKER: RefCell<std::sync::mpsc::Sender<BakeJob>> = RefCell::new(start_baker());
}

fn start_baker() -> std::sync::mpsc::Sender<BakeJob> {
    let (tx, rx) = std::sync::mpsc::channel::<BakeJob>();
    let _ = std::thread::Builder::new().name("cover-baker".into()).spawn(move || {
        while let Ok((key, buf, src_side, side, radius, corners)) = rx.recv() {
            let px = bake(&buf, src_side, side, radius, corners);
            let _ = slint::invoke_from_event_loop(move || {
                let first = DONE.with(|d| {
                    let mut d = d.borrow_mut();
                    d.push((key, px));
                    d.len() == 1
                });
                if first {
                    // the next frame takes them all and asks the covers once
                    slint::Timer::single_shot(Duration::from_millis(12), flush_baked);
                }
            });
        }
    });
    tx
}

thread_local! {
    /// When the list last scrolled to new rows, and whether all covers still have to ask again.
    static LAST_SCROLL: std::cell::Cell<Option<Instant>> = const { std::cell::Cell::new(None) };
    static GEN_WANTED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// A new frame starts: the in-frame rounding budget refills.
pub fn new_frame() {
    BUDGET.with(|b| *b.borrow_mut() = (Instant::now(), Duration::ZERO));
}

/// The list just showed new rows (called on every row change).
pub fn note_scroll() {
    LAST_SCROLL.with(|l| l.set(Some(Instant::now())));
}

pub fn scrolling() -> bool {
    LAST_SCROLL.with(|l| l.get().is_some_and(|t| t.elapsed() < Duration::from_millis(300)))
}

/// Which picture an image is, for the rounded-copy cache (a fingerprint of its pixels).
pub fn source_id(img: &Image) -> Option<u64> {
    img.to_rgba8().filter(|b| b.width() > 0 && b.height() > 0).map(|b| fingerprint(&b))
}

fn bump_gen() {
    GEN_WANTED.with(|g| g.set(false));
    if let Some(ui) = crate::ui::app().and_then(|a| a.try_borrow().ok().and_then(|a| a.ui.upgrade())) {
        let s = ui.global::<Shapes>();
        s.set_gen(s.get_gen().wrapping_add(1));
    }
}

fn flush_baked() {
    crate::scroll::trace(16);
    flush_baked_inner();
    crate::scroll::trace(17);
}

fn flush_baked_inner() {
    let done = DONE.with(|d| std::mem::take(&mut *d.borrow_mut()));
    if done.is_empty() {
        return;
    }
    let mut sources = HashSet::new();
    CACHE.with(|c| {
        let mut c = c.borrow_mut();
        for (key, px) in done {
            PENDING.with(|p| p.borrow_mut().remove(&key));
            sources.insert(key.source);
            let img = Image::from_rgba8(px);
            c.get_or(key, || img);
        }
    });
    // While the list scrolls, only the rows with these covers ask again: telling every cover (Shapes.gen) threw away
    // the cached pictures of all rows on screen and the next frame drew everything (the stutter). Everything else
    // (folder picture, subfolders, panel) asks once the scrolling has stopped.
    // the rows, cards, chips and queue rows with these covers ask again, one by one
    crate::ui::rebaked(&sources);
    if scrolling() {
        let first = GEN_WANTED.with(|g| !g.replace(true));
        if first {
            wait_for_rest();
        }
    } else {
        bump_gen();
    }
}

fn wait_for_rest() {
    slint::Timer::single_shot(Duration::from_millis(350), || {
        if scrolling() {
            wait_for_rest();
        } else if GEN_WANTED.with(std::cell::Cell::get) {
            bump_gen();
        }
    });
}

/// Multiplies the alpha of the corner areas by the coverage of a rounded square (anti-aliased edge).
fn cut_corners(px: &mut [u8], side: u32, radius: i32, corners: i32) {
    if radius <= 0 || corners == 0 {
        return;
    }
    let s = side as f32;
    let r = (radius as f32 * 0.004 * s).min(s / 2.0);
    let ri = r.ceil() as u32;
    for y in 0..side {
        for x in 0..side {
            let fx = x as f32 + 0.5;
            let fy = y as f32 + 0.5;
            let (left, top) = (x < ri, y < ri);
            let (right, bottom) = (x >= side - ri, y >= side - ri);
            // (circle centre, whether the corner is on the left, whether it is at the top)
            let corner = match (left, right, top, bottom) {
                (true, _, true, _) if corners & 1 != 0 => Some((r, r, true, true)),
                (_, true, true, _) if corners & 2 != 0 => Some((s - r, r, false, true)),
                (true, _, _, true) if corners & 4 != 0 => Some((r, s - r, true, false)),
                (_, true, _, true) if corners & 8 != 0 => Some((s - r, s - r, false, false)),
                _ => None,
            };
            let Some((cx, cy, is_left, is_top)) = corner else { continue };
            let (dx, dy) = (fx - cx, fy - cy);
            // only the part beyond the circle's centre (towards the corner) is curved
            let beyond_x = if is_left { fx < cx } else { fx > cx };
            let beyond_y = if is_top { fy < cy } else { fy > cy };
            if !beyond_x || !beyond_y {
                continue;
            }
            let cover = (r - (dx * dx + dy * dy).sqrt() + 0.5).clamp(0.0, 1.0);
            let i = ((y * side + x) * 4 + 3) as usize;
            px[i] = (px[i] as f32 * cover).round() as u8;
        }
    }
}

/// A tiny hash noise in -1..1 (triangular), the same for the same pixel every time.
fn noise(x: u32, y: u32, salt: u32) -> f32 {
    let mut h = x.wrapping_mul(0x9e37_79b9) ^ y.wrapping_mul(0x85eb_ca6b) ^ salt.wrapping_mul(0xc2b2_ae35);
    h ^= h >> 15;
    h = h.wrapping_mul(0x2c1b_3c6d);
    h ^= h >> 12;
    let a = (h & 0xffff) as f32 / 65535.0;
    let b = (h >> 16) as f32 / 65535.0;
    a + b - 1.0
}

/// The typographic placeholder's background: the tint, a glow from the top-right corner and a slight darkening at the
/// bottom (under the initials), dithered, with round corners.
fn placeholder(art: &Art, radius: i32, corners: i32, size: i32) -> Image {
    let side = side_for(size, 640);
    let (t, g) = (art.tint, art.glow);
    let mut source = 0xcbf2_9ce4_8422_2325u64;
    fnv(&mut source, &[t.red(), t.green(), t.blue(), t.alpha(), g.red(), g.green(), g.blue(), g.alpha(), 1]);
    let key = Key { source, radius, corners, side };
    CACHE.with(|c| {
        c.borrow_mut().get_or(key, || {
            let s = side as f32;
            let tint = [t.red() as f32, t.green() as f32, t.blue() as f32];
            let glow = [g.red() as f32, g.green() as f32, g.blue() as f32];
            let strength = g.alpha() as f32 / 255.0;
            let (cx, cy) = (0.85 * s, 0.10 * s);
            let reach = 0.80 * s;
            let mut px = vec![0u8; (side * side * 4) as usize];
            for y in 0..side {
                for x in 0..side {
                    let fx = x as f32 + 0.5;
                    let fy = y as f32 + 0.5;
                    let d = (((fx - cx).powi(2) + (fy - cy).powi(2)).sqrt() / reach).min(1.0);
                    // smooth falloff (no visible edge where the glow ends)
                    let fall = (1.0 - d * d).powi(2);
                    let a = strength * fall;
                    let shade = 1.0 - 0.22 * ((fy / s - 0.45) / 0.55).clamp(0.0, 1.0);
                    let i = ((y * side + x) * 4) as usize;
                    for ch in 0..3 {
                        let v = (tint[ch] * (1.0 - a) + glow[ch] * a) * shade;
                        let v = v + noise(x, y, ch as u32) * 0.9;
                        px[i + ch] = v.round().clamp(0.0, 255.0) as u8;
                    }
                    px[i + 3] = 255;
                }
            }
            cut_corners(&mut px, side, radius, corners);
            Image::from_rgba8(SharedPixelBuffer::clone_from_slice(&px, side, side))
        })
    })
}
