//! UI test harness: `TVIMP.exe --snapshots <dir>` renders the main window off screen with Slint's software renderer,
//! drives it through its states (views, search, playing, hover, menus, dialogs, window sizes) with synthetic pointer
//! events and a controlled clock, and saves a PNG per state. No window opens and no real input is touched.
//! Use with TVIMP_CONFIG_DIR / TVIMP_CACHE_DIR pointing at a test library.

use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use slint::platform::software_renderer::{MinimalSoftwareWindow, RepaintBufferType};
use slint::platform::{Platform, PointerEventButton, WindowAdapter, WindowEvent};
use slint::{ComponentHandle, Model, LogicalPosition, PhysicalSize};

type Job = Box<dyn FnOnce() + Send>;

struct Proxy(Arc<Mutex<Vec<Job>>>);

impl slint::platform::EventLoopProxy for Proxy {
    fn quit_event_loop(&self) -> Result<(), slint::EventLoopError> {
        Ok(())
    }
    fn invoke_from_event_loop(&self, event: Job) -> Result<(), slint::EventLoopError> {
        self.0.lock().unwrap().push(event);
        Ok(())
    }
}

struct SnapPlatform {
    window: Rc<MinimalSoftwareWindow>,
    time: Rc<Cell<Duration>>,
    jobs: Arc<Mutex<Vec<Job>>>,
}

impl Platform for SnapPlatform {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, slint::PlatformError> {
        Ok(self.window.clone())
    }
    fn duration_since_start(&self) -> Duration {
        self.time.get()
    }
    fn new_event_loop_proxy(&self) -> Option<Box<dyn slint::platform::EventLoopProxy>> {
        Some(Box::new(Proxy(self.jobs.clone())))
    }
}

struct Harness {
    window: Rc<MinimalSoftwareWindow>,
    time: Rc<Cell<Duration>>,
    jobs: Arc<Mutex<Vec<Job>>>,
    out: PathBuf,
    size: (u32, u32),
}

impl Harness {
    /// Advances the clock in 16 ms frames, running queued jobs, timers and animations.
    fn advance(&self, ms: u64) {
        // the scroll springs move with the harness clock (no frame callbacks here)
        crate::scroll::harness_step(ms);
        // draw once, like a real window would: elements that just appeared get created and start their animations
        // now, not only when the next snapshot is taken
        {
            let (w, h) = self.size;
            let mut buf = vec![slint::Rgb8Pixel { r: 0, g: 0, b: 0 }; (w * h) as usize];
            self.window.draw_if_needed(|r| {
                r.render(&mut buf, w as usize);
            });
        }
        let mut left = ms as i64;
        loop {
            let jobs: Vec<Job> = std::mem::take(&mut *self.jobs.lock().unwrap());
            for j in jobs {
                j();
            }
            slint::platform::update_timers_and_animations();
            if left <= 0 {
                break;
            }
            self.time.set(self.time.get() + Duration::from_millis(16));
            left -= 16;
        }
    }

    /// Waits (in real time) for background work such as the library scan, pumping jobs meanwhile.
    /// Waits in real time; the UI clock moves by the real time that passed, so timers keep pace with the audio.
    fn settle(&self, real_ms: u64) {
        let t0 = std::time::Instant::now();
        let mut last = t0;
        while t0.elapsed() < Duration::from_millis(real_ms) {
            let now = std::time::Instant::now();
            let step = (now - last).as_millis().max(16) as u64;
            last = now;
            self.advance(step);
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn resize(&mut self, w: u32, h: u32) {
        self.size = (w, h);
        self.window.set_size(PhysicalSize::new(w, h));
        self.advance(50);
    }

    fn mouse(&self, x: f32, y: f32) {
        self.window.dispatch_event(WindowEvent::PointerMoved { position: LogicalPosition::new(x, y) });
        self.advance(16);
    }

    fn key(&self, text: &str) {
        self.window.dispatch_event(WindowEvent::KeyPressed { text: text.into() });
        self.window.dispatch_event(WindowEvent::KeyReleased { text: text.into() });
        self.advance(16);
    }

    fn click(&self, x: f32, y: f32, button: PointerEventButton) {
        self.mouse(x, y);
        let position = LogicalPosition::new(x, y);
        self.window.dispatch_event(WindowEvent::PointerPressed { position, button });
        self.advance(16);
        self.window.dispatch_event(WindowEvent::PointerReleased { position, button });
        self.advance(30);
    }

    fn shot(&self, name: &str) {
        self.advance(16);
        let (w, h) = self.size;
        // full 8 bits per channel (16-bit colour showed bands in every gradient that the real window does not have)
        let mut buf = vec![slint::Rgb8Pixel { r: 0, g: 0, b: 0 }; (w * h) as usize];
        self.window.request_redraw();
        self.window.draw_if_needed(|r| {
            r.render(&mut buf, w as usize);
        });
        let mut rgb = Vec::with_capacity((w * h * 3) as usize);
        for p in &buf {
            rgb.extend_from_slice(&[p.r, p.g, p.b]);
        }
        if let Some(img) = image::RgbImage::from_raw(w, h, rgb) {
            let _ = img.save(self.out.join(format!("{name}.png")));
        }
        println!("shot {name}");
    }
}

/// Where the player bar's volume slider sits: its left and right end and its line (logical px).
fn volume_slider(size: (u32, u32)) -> (f32, f32, f32) {
    let (w, h) = (size.0 as f32, size.1 as f32);
    let bar = 470f32.min(w * 0.27).min(250.0);
    (w - 22.0 - bar + 38.0, w - 22.0 - 48.0, h - 18.0)
}

/// The player bar at every window width, with the longest output text: the volume must be whole and work.
fn bar_set(h: &mut Harness, ui: &crate::MainWindow, app: &Rc<RefCell<crate::ui::App>>) {
    let start = app.borrow().cfg.volume;
    // a full sidebar, as after months of use: pinned folders and playlists
    let row = ui.get_tree().row_data(0).unwrap_or_default();
    let many = |n: usize| slint::ModelRc::new(slint::VecModel::from(vec![row.clone(); n]));
    ui.set_pinned(many(4));
    ui.set_playlists(many(12));
    for (w, hh) in [(1100, 680), (1280, 720), (1366, 768), (1600, 900), (1920, 1080), (2560, 1440)] {
        h.resize(w, hh);
        for chip in ["Normal", "Not bit-perfect"] {
            ui.set_chip_text(chip.into());
            h.advance(100);
            let (x0, x1, y) = volume_slider(h.size);
            let mut got = Vec::new();
            for x in [x0 + 1.0, (x0 + x1) / 2.0, x1 - 1.0] {
                h.click(x, y, PointerEventButton::Left);
                got.push((app.borrow().cfg.volume * 100.0).round() as i32);
            }
            h.window.dispatch_event(WindowEvent::PointerScrolled { position: LogicalPosition::new(x1 + 30.0, y), delta_x: 0.0, delta_y: -120.0 });
            h.advance(30);
            got.push((app.borrow().cfg.volume * 100.0).round() as i32);
            let ok = got[0] <= 2 && (48..=52).contains(&got[1]) && got[2] >= 98 && got[3] == got[2] - 2;
            println!("volume {w}x{hh} [{chip}]: left, middle, right, wheel on the number = {got:?} {}", if ok { "OK" } else { "MISMATCH" });
            if let Some(pb) = crate::player::get() {
                pb.borrow_mut().set_volume(0.62);
            }
            h.mouse(w as f32 / 2.0, 200.0);
            h.advance(200);
            ui.set_chip_text(chip.into());
            h.shot(&format!("bar-{w}-{}", if chip == "Normal" { "normal" } else { "long" }));
        }
    }
    h.resize(1920, 1080);
    let (x0, x1, y) = volume_slider(h.size);
    h.mouse((x0 + x1) / 2.0, y);
    h.advance(250);
    h.shot("bar-hover");
    if let Some(pb) = crate::player::get() {
        pb.borrow_mut().set_volume(start);
    }
}

/// Light mode: the settings page, the switches it holds off, the full screen and the result of a measurement.
fn light_set(h: &mut Harness, ui: &crate::MainWindow) {
    let check = |what: &str, ok: bool| println!("light {what}: {}", if ok { "OK" } else { "MISMATCH" });
    let was_bg = ui.get_bg_vis();
    if !was_bg {
        crate::visual::toggle_bg();
    }
    let page = |h: &mut Harness, p: i32, name: &str| {
        ui.set_settings_page(p);
        ui.set_settings_open(true);
        h.advance(600);
        h.shot(name);
    };
    page(h, 2, "light-settings-off");
    ui.invoke_out_light(true);
    h.advance(300);
    check("background off", !ui.get_bg_vis());
    page(h, 2, "light-settings-on");
    page(h, 0, "light-playback");
    ui.set_settings_open(false);
    h.advance(300);
    h.shot("light-library");
    crate::visual::toggle_bg();
    h.advance(100);
    check("the visualizer stays off", !ui.get_bg_vis());
    crate::fullscreen::toggle(false);
    h.advance(600);
    let angle = ui.global::<crate::Deck>().get_disc_angle();
    h.settle(300);
    check("the disc stands still", ui.global::<crate::Deck>().get_disc_angle() == angle);
    h.shot("light-full-screen");
    crate::fullscreen::toggle(false);
    ui.invoke_out_light(false);
    h.advance(300);
    check("off gives the background back", ui.get_bg_vis());
    if !was_bg {
        crate::visual::toggle_bg();
    }
    crate::fullscreen::toggle(false);
    for _ in 0..30 {
        h.settle(40);
    }
    h.shot("light-off-full-screen");
    crate::fullscreen::toggle(false);
    crate::dialogs::confirm(
        "How smoothly TVIMP runs",
        "The full screen visualizer is what this computer has trouble with.\n\nScrolling the list: 59 of 60 frames a second\nFull screen, visualizer: 24 of 60 frames a second, not smooth\nFull screen, disc only: 57 of 60 frames a second",
        "Turn on light mode",
        false,
        || {},
    );
    h.advance(500);
    h.shot("light-result");
    ui.invoke_dlg_cancel();
    h.advance(300);
}

/// The graph of the Dynamics card: a track with quiet and loud parts (the quietest one of the folder), as it is and
/// with the dynamics on.
fn graph_set(h: &mut Harness, ui: &crate::MainWindow, app: &Rc<RefCell<crate::ui::App>>) {
    let base = crate::sound::state();
    let quiet = {
        let a = app.borrow();
        let lib = a.scanner.shared.lib.read().unwrap();
        let mut v: Vec<usize> = a.view_tracks.iter().copied().filter(|t| lib.tracks.get(*t).is_some_and(|t| t.lufs.is_some() && t.duration.unwrap_or(0.0) > 60.0)).collect();
        v.sort_by(|a, b| lib.tracks[*a].lufs.partial_cmp(&lib.tracks[*b].lufs).unwrap());
        v
    };
    let u = ui.global::<crate::ToneUi>();
    crate::fullscreen::toggle(true);
    h.advance(300);
    println!("graph waits for the card: {}", if u.get_dyn_before().is_empty() && u.get_dyn_state().is_empty() { "OK" } else { "MISMATCH" });
    ui.set_fs_scroll_target(1300.0);
    ui.set_fs_scroll_pos(1300.0);
    h.advance(300);
    h.shot("graph-first");
    if let Some(pb) = crate::player::get() {
        pb.borrow_mut().preview(quiet, 0);
    }
    crate::tone_ui::show();
    h.advance(50);
    h.shot("graph-reading");
    for _ in 0..200 {
        h.advance(50);
        if !u.get_dyn_before().is_empty() {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    ui.set_position(0.42);
    h.shot("graph-off");
    let plain = u.get_dyn_after().is_empty() && !u.get_dyn_before().is_empty();
    println!("graph of the track: {}", if plain { "OK" } else { "MISMATCH" });
    for (name, v) in [
        ("graph-leveler", serde_json::json!({ "leveler": { "on": true, "strength": 90, "range": 14 } })),
        ("graph-both", serde_json::json!({ "leveler": { "on": true }, "compressor": { "on": true } })),
        ("graph-compressor", serde_json::json!({ "leveler": { "on": false }, "compressor": { "on": true } })),
    ] {
        let old = u.get_dyn_after();
        if let Some(st) = crate::sound::state().and_then(|s| s.patched(&v, &crate::sound::profiles().0).ok()) {
            crate::sound::apply_state(&st);
        }
        for _ in 0..100 {
            h.advance(20);
            if u.get_dyn_after() != old {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        println!("{name}: {}  {}", u.get_dyn_note(), if u.get_dyn_after() != old { "OK" } else { "MISMATCH" });
        for w in [1920, 1100] {
            h.resize(w, 1080);
            h.advance(300);
            h.shot(&format!("{name}-{w}"));
        }
        h.resize(1920, 1080);
        h.advance(100);
    }
    // under the mouse: the time and both values; a click plays from there
    h.mouse(1500.0, 290.0);
    h.advance(100);
    h.shot("graph-hover");
    crate::fullscreen::toggle(false);
    if let Some(b) = base {
        crate::sound::apply_state(&b);
    }
    h.advance(1000);
}

/// Bit-perfect output says over the sound column that nothing there is heard, and offers Normal.
fn mode_set(h: &mut Harness, ui: &crate::MainWindow) {
    let check = |what: &str, ok: bool| println!("mode {what}: {}", if ok { "OK" } else { "MISMATCH" });
    let deck = ui.global::<crate::Deck>();
    // as at a real start: a sound.json left from before is taken now, not later over the test's settings
    crate::sound_file::start();
    let base = crate::sound::state();
    ui.invoke_set_bit_perfect(false);
    crate::fullscreen::toggle(true);
    check("no notice with Normal output", !deck.get_bit_perfect_mode());
    let v = serde_json::json!({ "leveler": { "on": true, "strength": 60, "range": 14 } });
    if let Some(st) = crate::sound::state().and_then(|s| s.patched(&v, &crate::sound::profiles().0).ok()) {
        crate::sound::apply_state(&st);
    }
    ui.invoke_set_bit_perfect(true);
    h.advance(300);
    check("the column knows Bit-perfect", deck.get_bit_perfect_mode() && ui.get_bit_perfect());
    h.shot("mode-top");
    ui.set_fs_scroll_target(1400.0);
    ui.set_fs_scroll_pos(1400.0);
    let u = ui.global::<crate::ToneUi>();
    for _ in 0..200 {
        h.advance(50);
        if !u.get_dyn_after().is_empty() {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    check("the graph shows what it would do", !u.get_dyn_after().is_empty());
    for (w, hh) in [(1920, 1080), (1366, 768), (1100, 680)] {
        h.resize(w, hh);
        h.advance(300);
        h.shot(&format!("mode-{w}"));
    }
    h.resize(1920, 1080);
    h.advance(300);
    h.click(1790.0, 118.0, PointerEventButton::Left);
    h.advance(300);
    check("the button switches to Normal", !deck.get_bit_perfect_mode() && !crate::output::bit_perfect());
    h.shot("mode-normal");
    check("the leveler stays on", crate::sound::tone_now().lev_on && u.get_lev_on());
    crate::fullscreen::toggle(false);
    if let Some(b) = base {
        crate::sound::apply_state(&b);
    }
    h.advance(500);
}

/// Playlists: a CSV export (TVIMP_SNAP_CSV) imported, its page and what is missing, imported again, files that got other
/// names. Set TVIMP_CONFIG_DIR: the playlist is written there.
fn playlists_set(h: &mut Harness, ui: &crate::MainWindow, app: &Rc<RefCell<crate::ui::App>>) {
    let check = |what: &str, ok: bool| println!("playlists {what}: {}", if ok { "OK" } else { "MISMATCH" });
    let Some(csv) = std::env::var_os("TVIMP_SNAP_CSV").map(PathBuf::from) else {
        println!("playlists: TVIMP_SNAP_CSV is not set");
        return;
    };
    let shared = app.borrow().scanner.shared.clone();
    h.shot("playlists-before");
    let n0 = app.borrow().playlists.len();
    let t0 = std::time::Instant::now();
    app.borrow_mut().import_playlists(std::slice::from_ref(&csv));
    println!("playlists import: {:.1} ms, {}", t0.elapsed().as_secs_f64() * 1000.0, ui.get_toast());
    h.settle(700);
    h.shot("playlists-imported");
    check("one more", app.borrow().playlists.len() == n0 + 1);
    let at = app.borrow().playlists.len() - 1;
    let shown = app.borrow().view_tracks.clone();
    check("in its own order", app.borrow().playlists[at].tracks(&shared.lib.read().unwrap()) == shown && !shown.is_empty());
    h.advance(3000);
    for (w, hh) in [(1920, 1080), (1366, 768), (1100, 680)] {
        h.resize(w, hh);
        h.settle(400);
        h.shot(&format!("playlists-{w}"));
    }
    h.resize(1920, 1080);
    let missing = ui.get_hero_missing();
    println!("playlists: {} shown, {missing} missing", shown.len());
    if missing > 0 {
        ui.invoke_hero_action("missing".into());
        h.advance(400);
        h.shot("playlists-missing");
        ui.invoke_dlg_cancel();
        h.advance(300);
    }
    // imported again: the same playlist, nothing doubled
    let before = app.borrow().playlists[at].entries.clone();
    // this time dropped on the window
    crate::handover::dropped(csv);
    h.advance(600);
    println!("playlists again: {}", ui.get_toast());
    check("a dropped table is a playlist, not music", ui.get_toast().starts_with("Playlist updated"));
    check("updated, not doubled", app.borrow().playlists.len() == n0 + 1 && app.borrow().playlists[at].entries == before);
    // what the file says is what the app has
    let file = app.borrow().playlists[at].file.clone();
    check("the file holds it all", crate::playlists::read(&file).is_some_and(|p| p.entries == before));
    // every file has another name since: found again
    let mut p = app.borrow().playlists[at].clone();
    for e in p.entries.iter_mut().filter(|e| !e.path.is_empty()) {
        e.path.push_str(".old");
    }
    let t0 = std::time::Instant::now();
    let changed = crate::playlists::settle_one(&mut p, &shared.lib.read().unwrap(), &mut None);
    println!("playlists found again in {:.1} ms", t0.elapsed().as_secs_f64() * 1000.0);
    check("renamed files", changed && p.tracks(&shared.lib.read().unwrap()) == shown);
    // elsewhere: the sidebar no longer marks it
    let root = app.borrow().cfg.roots.first().cloned().unwrap_or_default();
    app.borrow_mut().show_folder(&root, true);
    h.settle(400);
    check("the mark moves on", ui.get_playlists().iter().all(|r| !r.selected) && ui.get_hero_missing() == 0);
    h.shot("playlists-left");
}

/// A folder's cover image comes, is overwritten, replaced and deleted while the window is open: the chip, the player and
/// the queue follow (the cards: see the pictures). TVIMP_SNAP_FOLDER: a throw-away folder in the library's root with a few
/// songs without a cover; its cover.jpg is written and deleted.
fn covers_set(h: &mut Harness, ui: &crate::MainWindow, app: &Rc<RefCell<crate::ui::App>>) {
    let crate::ui::Mode::Folder(dir) = app.borrow().mode.clone() else { return };
    let file = dir.join("cover.jpg");
    let root = app.borrow().cfg.roots.first().cloned().unwrap_or_default();
    let write = |rgb: [u8; 3]| image::RgbImage::from_pixel(600, 600, image::Rgb(rgb)).save(&file).expect("write the cover");
    // red, green or blue: what the middle of a picture is
    let colour = |i: slint::Image| {
        let b = i.to_rgba8()?;
        let p = b.as_slice().get(b.as_slice().len() / 2)?;
        [("red", p.r), ("green", p.g), ("blue", p.b)].into_iter().max_by_key(|c| c.1).map(|c| c.0)
    };
    let check = |h: &mut Harness, step: &str, wanted: Option<&str>, rescan: bool| {
        if rescan {
            app.borrow().scanner.rescan(vec![root.clone()]);
        }
        app.borrow_mut().show_folder(&root, true);
        let chip = || ui.get_subs().iter().find(|s| dir.ends_with(s.name.as_str())).and_then(|s| s.has_cover.then(|| colour(s.cover)).flatten());
        // without a rescan the live watch has to notice it
        let t0 = std::time::Instant::now();
        while chip() != wanted && t0.elapsed() < Duration::from_secs(20) {
            h.settle(200);
        }
        h.settle(600);
        let player = ui.get_np_has_cover().then(|| colour(ui.get_np_cover())).flatten();
        let queue: Vec<_> = ui.get_queue_slots().iter().filter(|s| !s.q.title.is_empty()).map(|s| s.q.has_cover.then(|| colour(s.q.cover)).flatten()).collect();
        let ok = chip() == wanted && player == wanted && !queue.is_empty() && queue.iter().all(|c| *c == wanted);
        println!("covers {step}: {} (chip {:?}, player {player:?}, queue {queue:?})", if ok { "OK" } else { "MISMATCH" }, chip());
        h.shot(&format!("covers-{step}-root"));
        app.borrow_mut().show_folder(&dir, true);
        h.settle(600);
        h.shot(&format!("covers-{step}-cards"));
    };
    let _ = std::fs::remove_file(&file);
    check(h, "0-none", None, true);
    write([200, 30, 30]);
    check(h, "1-added", Some("red"), true);
    write([30, 30, 200]);
    check(h, "2-overwritten-live", Some("blue"), false);
    write([30, 200, 30]);
    check(h, "3-replaced", Some("green"), true);
    let _ = std::fs::remove_file(&file);
    check(h, "4-deleted-live", None, false);
}

/// The full screen's sound column: preamp, headphone profiles and dynamics, empty and in use.
fn tone_set(h: &mut Harness, ui: &crate::MainWindow) {
    crate::sound_file::start();
    let dir = crate::tone::profiles_dir();
    let base = crate::sound::state();
    crate::fullscreen::toggle(true);
    let shot = |h: &mut Harness, name: &str, scroll: f32| {
        ui.set_fs_scroll_target(scroll);
        ui.set_fs_scroll_pos(scroll);
        h.advance(500);
        h.shot(name);
    };
    shot(h, "tone-empty", 520.0);
    for (id, text) in [
        ("softer-treble", r#"{"name":"Softer treble","filters":[{"type":"peak","freq":7500,"gain":-4,"q":3}]}"#),
        ("studio-set", r#"{"name":"Studio set","note":"A made-up profile for the pictures.","filters":[{"type":"low_shelf","freq":105,"gain":4.5,"q":0.7},{"freq":1900,"gain":2,"q":1.5},{"freq":3200,"gain":-1.5,"q":3},{"freq":7500,"gain":-6,"q":3},{"type":"high_shelf","freq":10000,"gain":2.5,"q":0.7,"on":false},{"type":"low_cut","freq":18,"q":0.71}]}"#),
        ("long", r#"{"name":"A profile with quite a long name from a database","preamp":-6.2,"filters":[{"freq":100,"gain":3}]}"#),
        ("in-ears", r#"{"name":"In-ears","filters":[]}"#),
    ] {
        let _ = std::fs::write(dir.join(format!("{id}.json")), text);
    }
    crate::sound::reload_profiles();
    let v = serde_json::json!({ "headphones": { "on": true, "profile": "Studio set" }, "leveler": { "on": true }, "compressor": { "on": true },
        "eq": { "bands": [{ "type": "low_shelf", "freq": 90, "gain": 3 }] } });
    let st = crate::sound::state().and_then(|s| s.patched(&v, &crate::sound::profiles().0).ok());
    if let Some(st) = &st {
        crate::sound::apply_state(st);
    }
    ui.global::<crate::ToneUi>().set_hp_edit(true);
    for (w, hh) in [(1920, 1080), (1366, 768), (1100, 680)] {
        h.resize(w, hh);
        for (i, s) in [330.0, 900.0, 1500.0].into_iter().enumerate() {
            shot(h, &format!("tone-{w}-{i}"), s);
        }
    }
    h.resize(1920, 1080);
    // the table under the mouse and the keyboard: type a frequency, wheel a gain, switch a filter, pick a shape
    shot(h, "tone-before-edit", 900.0);
    let row = |i: usize| crate::sound::profiles().0.iter().find(|p| p.id == "studio-set").map(|p| p.filters[i]).unwrap();
    let check = |what: &str, ok: bool| println!("tone {what}: {}", if ok { "OK" } else { "MISMATCH" });
    let y = |i: f32| 628.0 + 36.0 * i;
    h.click(1345.0, y(3.0), PointerEventButton::Left);
    h.advance(50);
    h.key("7");
    h.key(",");
    h.key("8");
    h.key("k");
    h.shot("tone-typing");
    h.key("\n");
    h.advance(100);
    check("typed 7,8k", row(3).freq == 7800.0);
    h.window.dispatch_event(WindowEvent::PointerScrolled { position: LogicalPosition::new(1535.0, y(3.0)), delta_x: 0.0, delta_y: 120.0 });
    h.advance(50);
    check("wheel on the gain", row(3).gain == -5.5);
    h.click(1090.0, y(4.0), PointerEventButton::Left);
    h.advance(50);
    check("filter switched on", row(4).on);
    h.click(1180.0, y(1.0), PointerEventButton::Left);
    h.advance(300);
    h.shot("tone-shape-menu");
    h.key("\u{1b}");
    h.advance(200);
    check("Escape closes only the menu", ui.get_fs_open() && !ui.global::<crate::Deck>().get_eq_menu_open());
    ui.global::<crate::Deck>().invoke_eq_menu_pick(5);
    h.advance(100);
    check("shape from the menu", row(1).kind == tvimp_audio::dsp::EqKind::Notch);
    h.advance(1000);
    let on_disk = std::fs::read_to_string(dir.join("studio-set.json")).unwrap_or_default();
    check("the file has the edits", on_disk.contains("7800") && on_disk.contains("notch"));
    // the preamp slider and Auto
    h.click(1833.0, 291.0, PointerEventButton::Left);
    h.advance(100);
    check("auto preamp", crate::sound::tone_now().preamp_auto);
    h.shot("tone-auto");
    h.click(1310.0, 330.0, PointerEventButton::Left);
    h.advance(100);
    let t = crate::sound::tone_now();
    check("preamp by the slider", !t.preamp_auto && (t.preamp_db + 14.0).abs() < 0.5);
    crate::fullscreen::toggle(false);
    if let Some(b) = base {
        crate::sound::apply_state(&b);
    }
    h.advance(1000);
}

pub fn run(out: &Path) {
    let _ = std::fs::create_dir_all(out);
    let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    let time = Rc::new(Cell::new(Duration::ZERO));
    let jobs: Arc<Mutex<Vec<Job>>> = Arc::new(Mutex::new(Vec::new()));
    slint::platform::set_platform(Box::new(SnapPlatform { window: window.clone(), time: time.clone(), jobs: jobs.clone() })).expect("set the snapshot platform");
    let mut h = Harness { window: window.clone(), time, jobs, out: out.to_path_buf(), size: (1920, 1080) };
    window.dispatch_event(WindowEvent::ScaleFactorChanged { scale_factor: 1.0 });

    let ui = crate::MainWindow::new().expect("create the main window");
    let app = crate::ui::start(&ui);
    crate::player::init(&ui);
    crate::sound::init(&ui);
    crate::fullscreen::wire(&ui);
    crate::dialogs::wire(&ui);
    crate::tags::wire(&ui);
    crate::settings::wire(&ui);
    ui.show().expect("show");
    h.resize(1920, 1080);
    // let the scan finish (the test library is small and usually cached)
    h.settle(4000);
    let folder = std::env::var_os("TVIMP_SNAP_FOLDER").map(PathBuf::from);
    // the test library has no genre tags: give every other track one for the first view, so the grey genre text
    // shows; taken back right after, so they never reach the saved library cache
    let faked: Vec<usize> = {
        let shared = app.borrow().scanner.shared.clone();
        let mut lib = shared.lib.write().unwrap();
        let mut v = Vec::new();
        for (i, t) in lib.tracks.iter_mut().enumerate() {
            if t.genre.is_none() && i % 2 == 0 {
                t.genre = Some(if i % 4 == 0 { "Soundtrack".into() } else { "Electronic".into() });
                v.push(i);
            }
        }
        v
    };
    if let Some(dir) = &folder {
        app.borrow_mut().show_folder(dir, true);
    }
    {
        let shared = app.borrow().scanner.shared.clone();
        let mut lib = shared.lib.write().unwrap();
        for i in &faked {
            if let Some(t) = lib.tracks.get_mut(*i) {
                t.genre = None;
            }
        }
    }
    if folder.is_some() {
        h.settle(800);
    }

    // only one set of shots (a quick look at what changed): TVIMP_SNAP_SET=bar
    if let Ok(set) = std::env::var("TVIMP_SNAP_SET") {
        if let Some(pb) = crate::player::get() {
            let tracks = app.borrow().view_tracks.clone();
            pb.borrow_mut().preview(tracks, 3);
        }
        h.settle(600);
        for name in set.split(',') {
            match name {
                "bar" => bar_set(&mut h, &ui, &app),
                "tone" => tone_set(&mut h, &ui),
                "mode" => mode_set(&mut h, &ui),
                "light" => light_set(&mut h, &ui),
                "graph" => graph_set(&mut h, &ui, &app),
                "covers" => covers_set(&mut h, &ui, &app),
                "playlists" => playlists_set(&mut h, &ui, &app),
                other => println!("no such set: {other}"),
            }
        }
        drop(app);
        crate::player::shutdown();
        return;
    }

    h.shot("01-folder-cards");
    h.mouse(430.0, 430.0);
    h.advance(700);
    h.shot("02-card-hover");
    h.advance(2600);
    h.shot("03-card-hover-marquee");
    h.advance(1500);
    h.shot("03b-card-hover-marquee-later");
    // the card's buttons: glide from the cover onto its play button and click; that card's track must play
    // (silently: volume 0 for this check)
    if let Some(pb) = crate::player::get() {
        let volume = app.borrow().cfg.volume;
        pb.borrow_mut().set_volume(0.0);
        let first = app.borrow().view_tracks.first().copied();
        for (x, y) in [(430.0, 430.0), (460.0, 460.0), (490.0, 490.0), (500.0, 505.0), (506.0, 510.0)] {
            h.mouse(x, y);
            h.advance(60);
        }
        h.shot("03c-card-play-hover");
        h.click(506.0, 510.0, PointerEventButton::Left);
        h.advance(300);
        let now = pb.borrow().current;
        println!("card play check: first card {first:?}, now playing {now:?} {}", if first == now { "OK" } else { "MISMATCH" });
        // and the full-screen button opens the full-screen player
        h.click(368.0, 510.0, PointerEventButton::Left);
        h.advance(300);
        println!("card full-screen check: open {}", ui.get_fs_open());
        if ui.get_fs_open() {
            crate::fullscreen::toggle(false);
            h.advance(200);
        }
        pb.borrow_mut().toggle();
        h.advance(100);
        pb.borrow_mut().set_volume(volume);
    }
    h.mouse(1000.0, 30.0);
    h.advance(600);

    // playing state without sound: queue + now playing filled, no audio device opened
    let tracks = app.borrow().view_tracks.clone();
    if let Some(pb) = crate::player::get() {
        pb.borrow_mut().preview(tracks.clone(), 3);
    }
    h.settle(1500);
    h.shot("04-playing");
    ui.invoke_open_output();
    h.advance(300);
    h.shot("04c-output-picker");
    ui.set_output_open(false);
    h.advance(100);
    // scrub the seek bar: press, drag, look, release
    h.mouse(900.0, 1059.0);
    h.advance(200);
    h.shot("04d-seek-hover");
    h.window.dispatch_event(WindowEvent::PointerPressed { position: LogicalPosition::new(900.0, 1059.0), button: PointerEventButton::Left });
    h.advance(50);
    h.mouse(1050.0, 1059.0);
    h.advance(100);
    h.shot("04e-seek-drag");
    h.window.dispatch_event(WindowEvent::PointerReleased { position: LogicalPosition::new(1050.0, 1059.0), button: PointerEventButton::Left });
    h.mouse(1000.0, 600.0);
    h.advance(200);
    // the volume: knob on hover
    let (vol_x0, vol_x1, vol_y) = volume_slider(h.size);
    h.mouse((vol_x0 + vol_x1) / 2.0, vol_y);
    h.advance(250);
    h.shot("04g-volume-hover");
    // the volume: a click near the right end of the slider must raise it, the wheel must move it
    {
        let before = app.borrow().cfg.volume;
        h.click(vol_x1 - 5.0, vol_y, PointerEventButton::Left);
        h.advance(100);
        let after_click = app.borrow().cfg.volume;
        h.window.dispatch_event(WindowEvent::PointerScrolled { position: LogicalPosition::new((vol_x0 + vol_x1) / 2.0, vol_y), delta_x: 0.0, delta_y: -120.0 });
        h.advance(100);
        let after_wheel = app.borrow().cfg.volume;
        let eff = crate::player::get().map(|p| p.borrow().effective_params().volume).unwrap_or(-1.0);
        println!("volume check: before {before:.2} click {after_click:.2} wheel-down {after_wheel:.2} effective {eff:.1} muted {}", ui.get_muted());
        // the deck's Volume knob (index 1): half way = 100 %, three quarters = 150 %
        let deck = ui.global::<crate::Deck>();
        deck.invoke_knob_drag(1, 0.75);
        h.advance(100);
        let eff_knob = crate::player::get().map(|p| p.borrow().effective_params().volume).unwrap_or(-1.0);
        deck.invoke_knob_reset(1);
        h.advance(100);
        let eff_reset = crate::player::get().map(|p| p.borrow().effective_params().volume).unwrap_or(-1.0);
        println!("deck volume knob: at 0.75 effective {eff_knob:.1}, after reset {eff_reset:.1}");
        if let Some(pb) = crate::player::get() {
            pb.borrow_mut().set_volume(before);
        }
    }
    h.mouse(1000.0, 600.0);
    h.advance(200);
    // the sleep timer: 30 minutes, then its menu
    if let Some(pb) = crate::player::get() {
        pb.borrow_mut().set_sleep(30);
    }
    ui.invoke_sleep_menu(1490.0, 688.0);
    h.advance(250);
    h.shot("04h-sleep-menu");
    ui.set_menu_open(false);
    if let Some(pb) = crate::player::get() {
        pb.borrow_mut().set_sleep(0);
    }
    h.advance(100);
    // lyrics (timed, from a string), the right panel's lyrics tab
    crate::lyrics::preview(
        "[00:01.00]Neon rain on an empty street
[00:05.00]I keep the radio low
[00:09.00]Every light a little slower than the last one that I saw tonight
[00:13.00]
[00:15.00]Turn it up, turn it up
[00:19.00]Till the city starts to glow
[00:23.00]And the morning finds us here
[00:27.00]Still singing, soft and slow",
        16.0,
    );
    ui.set_right_tab(1);
    h.advance(600);
    h.shot("04i-lyrics");
    ui.set_right_tab(0);
    h.advance(100);
    // resume: remember the queue, forget it, read it back; the same track and place must come back
    if let Some(pb) = crate::player::get() {
        let before = { let p = pb.borrow(); (p.pos, p.current, p.queue.len()) };
        pb.borrow().save_resume();
        { let mut p = pb.borrow_mut(); p.pos = None; p.queue.clear(); p.queue_paths.clear(); p.order.clear(); }
        pb.borrow_mut().restore();
        let after = { let p = pb.borrow(); (p.pos, p.current, p.queue.len()) };
        println!("resume check: before {before:?} after {after:?} {}", if before == after { "OK" } else { "MISMATCH" });
        // then press play the way the button does, silently (volume 0, shared output only)
        if std::env::var_os("TVIMP_PLAY_TEST").is_some() && !crate::output::bit_perfect() {
            let volume = app.borrow().cfg.volume;
            pb.borrow_mut().set_volume(0.0);
            println!("play test: before toggle {}", pb.borrow().xf_debug());
            pb.borrow_mut().toggle();
            h.settle(1500);
            println!("play test: playing {} / {} / toast {:?}", pb.borrow().is_playing(), pb.borrow().xf_debug(), ui.get_toast());
            // next track with the full-screen player open (it reads the player while it loads)
            crate::fullscreen::toggle(false);
            h.advance(300);
            pb.borrow_mut().next(true);
            h.settle(1200);
            println!("play test: next with full screen, playing {}", pb.borrow().is_playing());
            // a real 4 s crossfade (silent), seen in the full-screen player: start, middle, after
            let xf_before = app.borrow().cfg.crossfade_secs;
            app.borrow_mut().cfg.crossfade_secs = 4.0;
            // the test tracks share an album, where "smart" crossfade plays gaplessly instead
            let smart_before = app.borrow().cfg.crossfade_smart;
            app.borrow_mut().cfg.crossfade_smart = false;
            // the first two tracks share a sample rate (the engine crossfades only those)
            pb.borrow_mut().jump(0);
            h.settle(600);
            pb.borrow_mut().queue_upcoming();
            let d = pb.borrow().duration_secs();
            pb.borrow_mut().seek_secs((d - 5.0).max(0.0));
            // wait (real time) until the crossfade starts, then step the UI clock to fixed points of the 4 s swap
            for _ in 0..40 {
                if ui.get_xf_active() {
                    break;
                }
                h.settle(100);
            }
            h.advance(1600);
            h.shot("26-xf-start");
            println!("xf check: start active {} swap {:.2} label {}", ui.get_xf_active(), ui.get_swap(), ui.get_xf_label());
            h.advance(1200);
            h.shot("26b-xf-middle");
            println!("xf check: middle swap {:.2} pos {:.2} zone {:.2}..{:.2}", ui.get_swap(), ui.get_xf_pos(), ui.get_xf_a(), ui.get_xf_b());
            h.settle(2600);
            h.shot("26c-xf-after");
            println!("xf check: after active {} position {:.3} going {} swap {:.2}", ui.get_xf_active(), ui.get_position(), ui.get_xf_going(), ui.get_swap());
            // once more, then a click in the old track's part of the bar goes back to it
            let before = pb.borrow().pos;
            let d2 = pb.borrow().duration_secs();
            pb.borrow_mut().seek_secs((d2 - 4.5).max(0.0));
            h.settle(2000);
            let in_xf = ui.get_xf_active();
            pb.borrow_mut().seek_frac(0.1);
            h.settle(600);
            println!("xf check: click back (in view {in_xf}): pos {:?} -> {:?}, active {}", before, pb.borrow().pos, ui.get_xf_active());
            app.borrow_mut().cfg.crossfade_secs = xf_before;
            app.borrow_mut().cfg.crossfade_smart = smart_before;
            crate::fullscreen::toggle(false);
            h.advance(200);
            pb.borrow_mut().toggle();
            h.advance(200);
            pb.borrow_mut().set_volume(volume);
        }
    }
    // the queue view (Ctrl 2), then back to the folder
    app.borrow_mut().show_queue(true);
    h.settle(600);
    h.shot("22-queue-view");
    // a queue row under the pointer: drag grip and remove button
    h.mouse(800.0, 523.0);
    h.advance(300);
    h.shot("22b-queue-row-hover");
    // albums, one album opened, artists, smart lists
    h.mouse(1000.0, 200.0);
    ui.invoke_nav(3);
    h.settle(500);
    h.shot("23-albums");
    app.borrow_mut().select_row(0, false, false);
    h.settle(500);
    h.shot("23b-album-open");
    ui.invoke_nav(4);
    h.settle(500);
    h.shot("24-artists");
    ui.invoke_nav(5);
    h.settle(500);
    h.shot("25-smart-lists");
    ui.invoke_nav(7);
    h.settle(800);
    h.shot("26-home");
    // back to the library for the next shots (the test folder, or the last folder)
    match &folder {
        Some(dir) => app.borrow_mut().show_folder(dir, true),
        None => ui.invoke_nav(1),
    }
    h.settle(400);
    // full-screen player: deck, EQ, output; then scrolled down; then closed
    crate::fullscreen::toggle(false);
    h.settle(1200);
    h.shot("20-fullscreen");
    for _ in 0..6 {
        h.window.dispatch_event(WindowEvent::PointerScrolled { position: LogicalPosition::new(1500.0, 600.0), delta_x: 0.0, delta_y: -120.0 });
    }
    h.advance(600);
    h.shot("21-fullscreen-scrolled");
    crate::fullscreen::toggle(false);
    h.advance(300);
    // sort dropdown
    h.click(1455.0, 305.0, PointerEventButton::Left);
    h.advance(200);
    h.shot("04f-sort-menu");
    ui.set_menu_open(false);
    h.advance(100);
    // a long CJK title (ellipsis in the right panel and the bar): TVIMP_SNAP_LONG names a folder next to the test one
    if let Some(bw) = folder.as_ref().and_then(|f| f.parent()).and_then(|p| std::env::var_os("TVIMP_SNAP_LONG").map(|n| p.join(n))).filter(|p| p.is_dir()) {
        app.borrow_mut().show_folder(&bw, true);
        h.settle(600);
        let t = app.borrow().view_tracks.clone();
        if let Some(pb) = crate::player::get() {
            pb.borrow_mut().preview(t, 1);
        }
        h.settle(1500);
        h.shot("04b-long-title");
        if let Some(f) = &folder {
            app.borrow_mut().show_folder(f, true);
        }
        let t = app.borrow().view_tracks.clone();
        if let Some(pb) = crate::player::get() {
            pb.borrow_mut().preview(t, 3);
        }
        h.settle(800);
    }

    app.borrow_mut().set_view(1);
    h.advance(300);
    h.shot("05-list");
    // wheel: three notches down, mid-glide and settled
    for _ in 0..3 {
        h.window.dispatch_event(WindowEvent::PointerScrolled { position: LogicalPosition::new(900.0, 600.0), delta_x: 0.0, delta_y: -120.0 });
    }
    h.advance(80);
    h.shot("05b-scroll-gliding");
    h.advance(600);
    h.shot("05c-scrolled");
    for _ in 0..3 {
        h.window.dispatch_event(WindowEvent::PointerScrolled { position: LogicalPosition::new(900.0, 600.0), delta_x: 0.0, delta_y: 120.0 });
    }
    h.advance(600);
    h.mouse(700.0, 420.0);
    h.advance(3500);
    h.shot("06-list-hover");
    app.borrow_mut().set_view(2);
    h.advance(300);
    h.shot("07-compact");
    // a selection: one click, then Ctrl-click two more
    app.borrow_mut().select_row(1, false, false);
    app.borrow_mut().select_row(3, true, false);
    app.borrow_mut().select_row(4, true, false);
    h.advance(200);
    h.shot("07b-selection");

    ui.set_query("new".into());
    app.borrow_mut().show_search("new", false);
    h.advance(300);
    h.shot("08-search-compact");
    app.borrow_mut().set_view(1);
    h.advance(300);
    h.shot("09-search-list");
    app.borrow_mut().set_view(0);
    h.settle(800);
    h.shot("10-search-cards");

    ui.set_query("".into());
    app.borrow_mut().show_search("", false);
    h.settle(800);
    h.click(430.0, 430.0, PointerEventButton::Right);
    h.advance(200);
    h.shot("11-track-menu");
    ui.set_menu_open(false);
    h.advance(100);
    crate::dialogs::prompt("Rename file", "The new file name. The extension stays.", "Bgm-名侦探的试炼", "Rename", false, |_| {});
    crate::dialogs::suffix(".mp3");
    h.advance(200);
    h.shot("12-rename-dialog");
    ui.invoke_dlg_cancel();
    h.advance(100);
    // properties and tags of the first track in view
    let first = app.borrow().view_tracks.first().copied();
    if let Some(t) = first {
        crate::tags::open(&app, t);
        h.advance(300);
        h.shot("12b-properties");
        ui.invoke_props_close();
        h.advance(100);
        // tags of several tracks at once
        let some: Vec<usize> = app.borrow().view_tracks.iter().take(6).copied().collect();
        crate::tags::open_many(&app, &some);
        h.advance(300);
        h.shot("12c-properties-many");
        ui.invoke_props_close();
        h.advance(100);
    }
    // tooltip over the background-visualizer button (top right of the centre)
    h.mouse(1418.0, 38.0);
    h.advance(300);
    h.shot("13-tooltip");
    h.mouse(1000.0, 600.0);

    // root folder (subfolders only), then small and big windows
    let root = app.borrow().cfg.roots.first().cloned();
    if let Some(r) = root {
        app.borrow_mut().show_folder(&r, true);
    }
    h.settle(800);
    h.shot("14-root-folder");
    let back = app.borrow().cfg.last_folder.clone();
    h.resize(1280, 720);
    h.settle(600);
    h.shot("15-small-window-root");
    if let Some(dir) = &folder {
        app.borrow_mut().show_folder(dir, true);
    } else if let Some(b) = back {
        app.borrow_mut().show_folder(&b, true);
    }
    h.settle(800);
    h.shot("16-small-window-cards");
    h.resize(1600, 900);
    h.settle(800);
    h.shot("17-1600-cards");
    app.borrow_mut().set_view(1);
    h.advance(300);
    h.shot("18-1600-list");
    app.borrow_mut().set_view(0);
    h.resize(2560, 1440);
    h.settle(800);
    h.shot("19-qhd-cards");
    // the settings pages, and the shortcut editor waiting for a key
    h.resize(1920, 1080);
    h.advance(300);
    // the gear in the top bar opens them (clicked like a user)
    h.mouse(1471.0, 37.0);
    h.advance(100);
    h.click(1471.0, 37.0, PointerEventButton::Left);
    h.advance(200);
    println!("settings gear check: open {}", ui.get_settings_open());
    h.shot("27-settings-from-gear");
    for (i, name) in ["27a-settings-playback", "27b-settings-library", "27c-settings-system", "27d-settings-shortcuts", "27e-settings-about"].iter().enumerate() {
        crate::settings::open(i as i32);
        h.advance(300);
        h.shot(name);
    }
    crate::settings::open(3);
    ui.invoke_shortcut_change("search".into());
    h.advance(200);
    h.shot("27f-shortcut-capture");
    // the System page with Discord and Last.fm switched on (their fields show)
    ui.set_discord_on(true);
    ui.set_lastfm_on(true);
    crate::settings::open(2);
    ui.set_discord_on(true);
    ui.set_lastfm_on(true);
    h.advance(300);
    h.shot("27g-settings-online");
    ui.set_settings_open(false);
    ui.set_norm_open(true);
    h.advance(300);
    h.shot("28-loudness-box");
    ui.set_norm_open(false);
    ui.set_rack_open(true);
    h.advance(300);
    h.shot("29-compact-rack");
    ui.set_rack_open(false);
    ui.invoke_settings_close();
    h.advance(200);
    drop(app);
    crate::player::shutdown();
}

thread_local! {
    // the scroll benchmark: frame start, the drawing times, frame ends, running
    static BENCH: RefCell<(Option<std::time::Instant>, Vec<f64>, Vec<std::time::Instant>, bool)> = const { RefCell::new((None, Vec::new(), Vec::new(), false)) };
    static BENCH_TIMER: slint::Timer = slint::Timer::default();
}

thread_local! {
    // the page switch benchmark: which page, when the switch started, its time in Rust
    static NAV: RefCell<Option<(String, std::time::Instant, f64)>> = const { RefCell::new(None) };
}

/// Switches to a page and remembers when (the next drawn frame reports how long it took).
fn nav_measure(name: &str, ui: &crate::MainWindow, f: impl FnOnce()) {
    crate::ui::ROWS_TIME.with(|r| r.set((0.0, 0, 0.0)));
    crate::ui::SETS.with(|c| c.set([0; 4]));
    crate::shapes::PAINT_TIME.with(|p| *p.borrow_mut() = [(0.0, 0, 0.0); 2]);
    let t = std::time::Instant::now();
    f();
    let rust = t.elapsed().as_secs_f64() * 1000.0;
    NAV.with(|n| *n.borrow_mut() = Some((name.to_string(), t, rust)));
    ui.window().request_redraw();
}

/// The frame starts (called by `scroll::install`'s hook).
pub fn bench_before() {
    BENCH.with(|b| b.borrow_mut().0 = Some(std::time::Instant::now()));
}

/// The frame is drawn: its time counts while a benchmark runs.
pub fn bench_after() {
    if let Some((name, t, rust)) = NAV.with(|n| n.borrow_mut().take()) {
        let draw = BENCH.with(|b| b.borrow().0.map_or(0.0, |s| s.elapsed().as_secs_f64() * 1000.0));
        let rows = crate::ui::ROWS_TIME.with(|r| r.get());
        let p = crate::shapes::PAINT_TIME.with(|p| *p.borrow());
        println!(
            "nav {name}: Rust {rust:.1} ms, on screen after {:.1} ms (that frame drew {draw:.1} ms; sets {:?}; rows_needed {:.1} ms x{}, covers rounded {:.1} ms x{}, art {:.1} ms x{})",
            t.elapsed().as_secs_f64() * 1000.0,
            crate::ui::SETS.with(|c| c.get()),
            rows.0,
            rows.1,
            p[0].0,
            p[0].1,
            p[1].0,
            p[1].1
        );
    }
    BENCH.with(|b| {
        let mut b = b.borrow_mut();
        if b.3 {
            if let Some(t) = b.0 {
                b.1.push(t.elapsed().as_secs_f64() * 1000.0);
                b.2.push(std::time::Instant::now());
            }
        }
    });
}

fn bench_start(ui: &crate::MainWindow) {
    crate::ui::ROWS_TIME.with(|r| r.set((0.0, 0, 0.0)));
    crate::shapes::PAINT_TIME.with(|p| *p.borrow_mut() = [(0.0, 0, 0.0); 2]);
    BENCH.with(|b| {
        let mut b = b.borrow_mut();
        b.1.clear();
        b.2.clear();
        b.3 = true;
    });
    let weak = ui.as_weak();
    BENCH_TIMER.with(|t| {
        t.start(slint::TimerMode::Repeated, Duration::from_millis(30), move || {
            if let Some(ui) = weak.upgrade() {
                // like a notch of the wheel every 30 ms
                ui.set_scroll_target(ui.get_scroll_target() + 40.0);
            }
        })
    });
}

fn bench_stop(what: &str) {
    BENCH_TIMER.with(slint::Timer::stop);
    BENCH.with(|b| {
        let mut b = b.borrow_mut();
        b.3 = false;
        let mut t = b.1.clone();
        if t.is_empty() {
            println!("bench {what}: no frames");
            return;
        }
        let span = b.2.last().zip(b.2.first()).map_or(1.0, |(l, f)| l.duration_since(*f).as_secs_f64().max(0.001));
        // the gaps between frames: what the eye sees (240 Hz = one every 4.17 ms)
        let gaps: Vec<f64> = b.2.windows(2).map(|w| w[1].duration_since(w[0]).as_secs_f64() * 1000.0).collect();
        let late = gaps.iter().filter(|g| **g > 5.0).count();
        let worst_gap = gaps.iter().copied().fold(0.0, f64::max);
        let (rt, rn, rw) = crate::ui::ROWS_TIME.with(|r| r.get());
        println!("bench {what}: rows_needed {rn} calls, {rt:.1} ms in all, worst {rw:.2} ms");
        let p = crate::shapes::PAINT_TIME.with(|p| *p.borrow());
        println!("bench {what}: round {} calls {:.1} ms worst {:.2} ms; art {} calls {:.1} ms worst {:.2} ms", p[0].1, p[0].0, p[0].2, p[1].1, p[1].0, p[1].2);
        t.sort_by(f64::total_cmp);
        let avg = t.iter().sum::<f64>() / t.len() as f64;
        let p95 = t[(t.len() as f64 * 0.95) as usize - usize::from(t.len() > 1).min(1)];
        println!(
            "bench {what}: {:.0} fps, {} of {} frame gaps over 5 ms (worst {:.1} ms); drawing avg {:.2} ms, p95 {:.2} ms, max {:.2} ms",
            (t.len() - 1) as f64 / span,
            late,
            gaps.len(),
            worst_gap,
            avg,
            p95,
            t[t.len() - 1]
        );
    });
}

thread_local! {
    // the wheel benchmark: when each notch arrived
    static WHEELS: RefCell<Vec<std::time::Instant>> = const { RefCell::new(Vec::new()) };
}

/// The wheel pattern of the benchmark (ms from the start, notches; + is down): slow reading notches, a fast flick
/// down, a flick back up.
fn wheel_pattern() -> Vec<(u64, f32)> {
    let mut p = Vec::new();
    for i in 0..8 {
        p.push((i * 90, 1.0));
    }
    for i in 0..10 {
        p.push((1100 + i * 15, 1.0));
    }
    for i in 0..6 {
        p.push((1900 + i * 20, -1.0));
    }
    p
}

/// Starts the wheel benchmark: real wheel events (through the window's own event path, from another thread at the
/// pattern's times, as a mouse would send them) while every frame is recorded.
fn wheel_start(ui: &crate::MainWindow, mode: crate::scroll::Mode) {
    crate::scroll::set_mode(mode);
    crate::shapes::PAINT_TIME.with(|p| *p.borrow_mut() = [(0.0, 0, 0.0); 2]);
    if let Some(off) = std::env::var("TVIMP_SNAP_WHEEL_OFF").ok().and_then(|v| v.parse::<i32>().ok()) {
        ui.global::<crate::Bench>().set_off(off);
    }
    WHEELS.with(|w| w.borrow_mut().clear());
    crate::scroll::record_start();
    *crate::scroll::TRACE.lock().unwrap() = Some(Vec::new());
    let size = ui.window().size().to_logical(ui.window().scale_factor());
    let at = LogicalPosition::new(size.width * 0.42, size.height * 0.62);
    ui.window().dispatch_event(WindowEvent::PointerMoved { position: at });
    let weak = ui.as_weak();
    std::thread::spawn(move || {
        let t0 = std::time::Instant::now();
        for (ms, notches) in wheel_pattern() {
            let when = t0 + Duration::from_millis(ms);
            if let Some(d) = when.checked_duration_since(std::time::Instant::now()) {
                std::thread::sleep(d);
            }
            let sent = std::time::Instant::now();
            let weak = weak.clone();
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = weak.upgrade() {
                    WHEELS.with(|w| w.borrow_mut().push(sent));
                    // Slint reports one notch as 60 px (negative = down)
                    ui.window().dispatch_event(WindowEvent::PointerScrolled { position: at, delta_x: 0.0, delta_y: -60.0 * notches });
                }
            });
        }
    });
}

/// Ends the wheel benchmark and reports what reached the screen: for every vertical blank of the monitor, the frame
/// shown then (the last one finished before it). Even motion moves by smoothly changing steps; a hitch is a step that
/// breaks from its neighbours (a frame shown twice, or a skipped one).
fn wheel_stop(name: &str) {
    let frames = crate::scroll::record_stop();
    let wheels = WHEELS.with(|w| w.borrow().clone());
    let Some((vb0, period)) = crate::scroll::vblank_grid() else {
        println!("wheel {name}: no monitor timing");
        return;
    };
    let per = period.as_secs_f64();
    // the vertical blank index of an instant (the first blank at or after it)
    let idx = |t: std::time::Instant| -> i64 {
        let d = if t >= vb0 { t.duration_since(vb0).as_secs_f64() } else { -vb0.duration_since(t).as_secs_f64() };
        (d / per).ceil() as i64
    };
    // raw frames for a closer look (TVIMP_SNAP_CSV=dir): ms from a vertical blank
    if let Some(dir) = std::env::var_os("TVIMP_SNAP_CSV") {
        let ms = |t: std::time::Instant| if t >= vb0 { t.duration_since(vb0).as_secs_f64() * 1000.0 } else { -vb0.duration_since(t).as_secs_f64() * 1000.0 };
        let mut out = format!("period_ms,{:.4}
start,seen,pos,end
", per * 1000.0);
        for f in &frames {
            out += &format!("{:.3},{:.3},{:.2},{:.3}
", ms(f.0), ms(f.1), f.2, f.3.map_or(-1.0, ms));
        }
        out += "trace
";
        for (w, t) in crate::scroll::TRACE.lock().unwrap().take().unwrap_or_default() {
            out += &format!("{w},{:.3}
", ms(t));
        }
        out += "wheels
";
        for w in &wheels {
            out += &format!("{:.3}
", ms(*w));
        }
        let _ = std::fs::write(PathBuf::from(dir).join(format!("{}.csv", name.replace(' ', "-"))), out);
    }
    let shown: Vec<(i64, f64)> = frames.iter().filter_map(|f| f.3.map(|end| (idx(end), f.2))).collect();
    if shown.len() < 10 {
        println!("wheel {name}: too few frames ({})", shown.len());
        return;
    }
    let (k0, k1) = (shown[0].0, shown[shown.len() - 1].0);
    let mut disp = Vec::with_capacity((k1 - k0 + 1) as usize);
    let mut fresh = Vec::with_capacity(disp.capacity());
    let mut j = 0;
    let mut cur = shown[0].1;
    let mut wasted = 0;
    for k in k0..=k1 {
        let mut n = 0;
        while j < shown.len() && shown[j].0 <= k {
            cur = shown[j].1;
            j += 1;
            n += 1;
        }
        if n > 1 {
            wasted += n - 1;
        }
        disp.push(cur);
        fresh.push(n > 0);
    }
    let wk: Vec<i64> = wheels.iter().map(|w| idx(*w)).collect();
    let near_wheel = |k: i64| wk.iter().any(|w| k >= *w - 1 && k <= *w + 2);
    let (mut moving, mut hitches, mut repeats, mut jerk2, mut jn) = (0usize, 0usize, 0usize, 0.0f64, 0usize);
    let d: Vec<f64> = disp.windows(2).map(|w| w[1] - w[0]).collect();
    for i in 1..d.len().saturating_sub(1) {
        let (a, b, c) = (d[i - 1], d[i], d[i + 1]);
        if a == 0.0 && b == 0.0 && c == 0.0 {
            continue;
        }
        moving += 1;
        if b == 0.0 && a != 0.0 && c != 0.0 {
            repeats += 1;
        }
        let k = k0 + i as i64 + 1;
        if near_wheel(k) {
            continue;
        }
        let jerk = b - (a + c) / 2.0;
        jerk2 += jerk * jerk;
        jn += 1;
        if jerk.abs() > 1.0f64.max(0.25 * a.abs().max(c.abs())) {
            hitches += 1;
        }
    }
    // response: from a notch after a rest to the first blank that shows the list moving
    let mut lat = Vec::new();
    let mut first_px = Vec::new();
    let mut prev: Option<std::time::Instant> = None;
    for w in &wheels {
        let rested = prev.is_none_or(|p| w.duration_since(p).as_millis() > 300);
        prev = Some(*w);
        if !rested {
            continue;
        }
        let kw = idx(*w);
        let i0 = (kw - k0).max(0) as usize;
        if i0 >= disp.len() {
            continue;
        }
        let base = disp[i0.saturating_sub(1)];
        if let Some(i) = (i0..disp.len()).find(|i| (disp[*i] - base).abs() > 0.5) {
            lat.push((i - i0) as f64 * per * 1000.0 + per * 500.0);
            first_px.push((disp[i] - base).abs());
        }
    }
    let avg = |v: &[f64]| if v.is_empty() { 0.0 } else { v.iter().sum::<f64>() / v.len() as f64 };
    let mut draws: Vec<f64> = frames.iter().filter_map(|f| f.3.map(|e| e.duration_since(f.0).as_secs_f64() * 1000.0)).collect();
    draws.sort_by(f64::total_cmp);
    let p = crate::shapes::PAINT_TIME.with(|p| *p.borrow());
    println!(
        "wheel {name}: drawing p50 {:.2} p99 {:.2} max {:.2} ms, {} over 4 ms; covers rounded in frames {} ({:.1} ms, worst {:.2})",
        draws[draws.len() / 2],
        draws[draws.len() * 99 / 100],
        draws[draws.len() - 1],
        draws.iter().filter(|d| **d > 4.0).count(),
        p[0].1,
        p[0].0,
        p[0].2
    );
    let missing = fresh.iter().filter(|f| !**f).count();
    println!(
        "wheel {name}: {} blanks, {} frames ({} never seen), {} blanks without a new frame; moving {} blanks: {} hitches, {} repeats, jerk RMS {:.2} px; response {:.1} ms (first step {:.1} px); end at {:.0} px",
        disp.len(),
        shown.len(),
        wasted,
        missing,
        moving,
        hitches,
        repeats,
        if jn > 0 { (jerk2 / jn as f64).sqrt() } else { 0.0 },
        avg(&lat),
        avg(&first_px),
        disp.last().copied().unwrap_or(0.0)
    );
}

/// The same idea in a real window (the GPU renderer the app uses): `TVIMP.exe --live-snapshots <dir>`. The window opens
/// without taking focus at `TVIMP_SNAP_POS` (physical "x,y", default 40,40), steps through
/// a few states, saves each with `Window::take_snapshot` and quits.
/// Pause, seek and a change of the output inside and after a crossfade, in the real app on a real device
/// (TVIMP_SNAP_PAUSE=1; the folder needs three tracks of 15 s or more, the second one at another sample rate, the settings
/// a crossfade of 4 s without "smart").
fn pause_script(step: usize, since: f64, ui: &crate::MainWindow, seen: &Cell<f64>) -> Option<bool> {
    let pb = crate::player::get()?;
    let (pos, at, fading, rate, exact) = pb.borrow().probe();
    let playing = pb.borrow().is_playing();
    let near_end = || {
        let d = pb.borrow().duration_secs();
        pb.borrow_mut().seek_secs(d - 6.0);
    };
    let check = |what: &str, ok: bool| {
        println!("pause live: {what}: {} (track {pos:?} at {at:.2} s, fading {fading}, {rate} Hz, bit-perfect {exact}, playing {playing})", if ok { "OK" } else { "FAILED" });
    };
    let went_on = |by: f64| (at - seen.get() - by).abs() < 0.5;
    match step {
        0 => crate::player::play_from_view(0),
        1 if since < 1.0 => return None,
        1 => near_end(),
        // 1.5 s into the fade: pause
        2 if !(fading && at > 1.5) => return (since > 9.0).then(|| check("a crossfade began", false)).map(|_| false),
        2 => {
            seen.set(at);
            pb.borrow_mut().toggle();
        }
        3 if since < 1.0 => return None,
        3 => {
            check("paused in the crossfade", !playing && pos == Some(1) && went_on(0.0));
            pb.borrow_mut().toggle();
        }
        4 if since < 1.0 => return None,
        4 => check("goes on in the new track, still fading", playing && pos == Some(1) && fading && went_on(1.0)),
        5 if since < 3.0 => return None,
        // the second track plays converted to the first one's rate; bit-perfect must use its own
        5 => {
            check("the fade is over", playing && pos == Some(1) && !fading && went_on(4.0));
            seen.set(at);
            ui.invoke_set_bit_perfect(true);
        }
        6 if since < 1.5 => return None,
        6 => {
            check("bit-perfect at the track's own rate", playing && pos == Some(1) && rate == 48_000 && exact && went_on(1.5));
            ui.invoke_set_bit_perfect(false);
        }
        7 if since < 1.0 => return None,
        7 => near_end(),
        // a seek inside the next fade
        8 if !(fading && at > 1.5) => return (since > 9.0).then(|| check("the next crossfade began", false)).map(|_| false),
        8 => {
            seen.set(at);
            pb.borrow_mut().seek_by(5.0);
        }
        9 if since < 1.0 => return None,
        9 => check("a seek stays in the new track and ends the fade", playing && pos == Some(2) && !fading && went_on(6.0)),
        _ => return Some(false),
    }
    Some(true)
}

pub fn run_live(out: &Path) {
    let _ = std::fs::create_dir_all(out);
    let (px, py) = std::env::var("TVIMP_SNAP_POS")
        .ok()
        .and_then(|v| v.split_once(',').and_then(|(a, b)| Some((a.trim().parse::<i32>().ok()?, b.trim().parse::<i32>().ok()?))))
        .unwrap_or((40, 40));
    let selector = slint::BackendSelector::new().with_winit_window_attributes_hook(move |a| {
        // TVIMP_SNAP_MAX: maximized on the monitor at TVIMP_SNAP_POS (benchmarks run maximized on a high refresh rate screen)
        let max = std::env::var_os("TVIMP_SNAP_MAX").is_some();
        a.with_active(false)
            .with_position(slint::winit_030::winit::dpi::PhysicalPosition::new(px, py))
            .with_inner_size(slint::winit_030::winit::dpi::PhysicalSize::new(1880u32, 1000u32))
            .with_maximized(max)
    });
    selector.select().expect("select the winit backend");
    let ui = crate::MainWindow::new().expect("create the main window");
    let app = crate::ui::start(&ui);
    crate::player::init(&ui);
    crate::sound::init(&ui);
    crate::fullscreen::wire(&ui);
    crate::dialogs::wire(&ui);
    crate::tags::wire(&ui);
    crate::settings::wire(&ui);
    ui.show().expect("show");
    crate::scroll::install(&ui);
    // the background visualizer on, without music (TVIMP_SNAP_BGVIS=1)
    if std::env::var_os("TVIMP_SNAP_BGVIS").is_some() {
        crate::fullscreen::FORCE.store(true, std::sync::atomic::Ordering::Release);
        if !ui.get_bg_vis() {
            crate::visual::toggle_bg();
        }
        crate::fullscreen::schedule();
    }
    // parts switched off for the whole run (TVIMP_SNAP_OFF, the Bench flags)
    if let Some(off) = std::env::var("TVIMP_SNAP_OFF").ok().and_then(|v| v.parse::<i32>().ok()) {
        ui.global::<crate::Bench>().set_off(off);
    }
    let weak = ui.as_weak();
    let out = out.to_path_buf();
    let folder = std::env::var_os("TVIMP_SNAP_FOLDER").map(PathBuf::from);
    // the steps: an action, or a shot of what it left on screen
    enum Step {
        Do(Box<dyn Fn(&crate::MainWindow, &Rc<RefCell<crate::ui::App>>)>),
        Shot(String),
    }
    let mut steps: Vec<Step> = Vec::new();
    if let Some(dir) = folder.clone() {
        steps.push(Step::Do(Box::new(move |_, a| a.borrow_mut().show_folder(&dir, true))));
    }
    // what the output says about every file of the folder, played for real but muted (TVIMP_SNAP_OUTPUT=1), and its settings
    let output = std::env::var_os("TVIMP_SNAP_OUTPUT").is_some();
    if output {
        steps.push(Step::Do(Box::new(|_, _| {
            if let Some(pb) = crate::player::get() {
                pb.borrow_mut().toggle_mute();
            }
        })));
        let files = folder.as_ref().and_then(|d| std::fs::read_dir(d).ok()).map_or(0, |d| d.count());
        for i in 0..files {
            steps.push(Step::Do(Box::new(move |_, a| {
                let tracks = a.borrow().view_tracks.clone();
                if let (Some(pb), true) = (crate::player::get(), i < tracks.len()) {
                    pb.borrow_mut().play_list(tracks, i, Some(false));
                }
            })));
            steps.push(Step::Do(Box::new(|ui, _| {
                println!("output: {} | {} | {} | {} | level {}", ui.get_np().title, ui.get_chip_text(), ui.get_output_text(), ui.get_output_detail(), ui.get_fidelity());
            })));
            steps.push(Step::Shot(format!("output-{i}")));
        }
        steps.push(Step::Do(Box::new(|ui, _| {
            ui.invoke_out_settle(1.0, true);
            ui.set_settings_page(0);
            ui.set_settings_open(true);
            ui.set_set_scroll_target(420.0);
            ui.set_set_scroll(420.0);
        })));
        steps.push(Step::Shot("output-settings".into()));
    }
    let output_steps = output.then_some(steps.len());
    steps.push(Step::Do(Box::new(|_, a| {
        let tracks = a.borrow().view_tracks.clone();
        if let Some(pb) = crate::player::get() {
            pb.borrow_mut().preview(tracks, 3);
        }
    })));
    steps.push(Step::Shot("live-01-cards-playing".into()));
    steps.push(Step::Do(Box::new(|_, a| a.borrow_mut().set_view(1))));
    steps.push(Step::Shot("live-02-list".into()));
    // scroll benchmark (TVIMP_SNAP_BENCH=1): the list glides on like fast wheel turns while every frame's drawing
    // time is measured (240 Hz leaves 4.2 ms per frame)
    // page switch benchmark (TVIMP_SNAP_NAV=1): each page switch timed until it is on screen
    if std::env::var_os("TVIMP_SNAP_NAV").is_some() {
        let folder2 = folder.clone();
        let pages: Vec<(&str, Box<dyn Fn(&crate::MainWindow, &Rc<RefCell<crate::ui::App>>)>)> = vec![
            ("folder, cards", Box::new(move |_, a| {
                a.borrow_mut().set_view(0);
                if let Some(d) = &folder2 {
                    a.borrow_mut().show_folder(d, true);
                }
            })),
            ("albums", Box::new(|_, a| a.borrow_mut().show_browse(crate::browse::ALBUMS, true))),
            ("artists", Box::new(|_, a| a.borrow_mut().show_browse(crate::browse::ARTISTS, true))),
            ("an artist", Box::new(|_, a| a.borrow_mut().open_entry(crate::browse::ARTISTS, 1, true))),
            ("wrapped all time", Box::new(|_, a| a.borrow_mut().show_wrapped(2, true))),
            ("home", Box::new(|_, a| a.borrow_mut().show_home(true))),
            ("wrapped this month", Box::new(|_, a| a.borrow_mut().wrapped_set(0))),
            ("artist albums tab", Box::new(|_, a| a.borrow_mut().artist_tab(1))),
            ("an album of the artist", Box::new(|_, a| {
                let id = a.borrow().first_row_id();
                if let Some(id) = id {
                    a.borrow_mut().open_entry(crate::browse::ALBUMS, id as usize, true);
                }
            })),
            ("back to the artist albums", Box::new(|_, a| a.borrow_mut().go_back())),
            ("artist tracks tab", Box::new(|_, a| a.borrow_mut().artist_tab(0))),
            ("smart lists", Box::new(|_, a| a.borrow_mut().show_browse(crate::browse::SMART, true))),
            ("queue", Box::new(|_, a| a.borrow_mut().show_queue(true))),
            ("search", Box::new(|ui, a| {
                ui.set_query("love".into());
                a.borrow_mut().show_search("love", false);
            })),
            ("back to the folder", Box::new(|_, a| a.borrow_mut().go_back())),
            ("albums again", Box::new(|_, a| a.borrow_mut().show_browse(crate::browse::ALBUMS, true))),
            ("full screen", Box::new(|_, _| crate::fullscreen::toggle(false))),
            ("full screen open a while", Box::new(|_, _| {})),
            ("full screen still open", Box::new(|_, _| {})),
            ("full screen closed", Box::new(|_, _| crate::fullscreen::toggle(false))),
            ("smart lists again", Box::new(|_, a| a.borrow_mut().show_browse(crate::browse::SMART, true))),
            ("artists again", Box::new(|_, a| a.borrow_mut().show_browse(crate::browse::ARTISTS, true))),
            ("queue again", Box::new(|_, a| a.borrow_mut().show_queue(true))),
            ("folder again", Box::new(|_, a| {
                let d = a.borrow().cfg.last_folder.clone();
                if let Some(d) = d {
                    a.borrow_mut().show_folder(&d, true);
                }
            })),
            ("albums third time", Box::new(|_, a| a.borrow_mut().show_browse(crate::browse::ALBUMS, true))),
            ("albums by most tracks", Box::new(|_, a| a.borrow_mut().set_card_sort(crate::browse::ALBUMS, crate::ui::CardSort::Tracks))),
            ("albums hi-res only", Box::new(|_, a| {
                let mut a = a.borrow_mut();
                a.cfg.quality = crate::config::QualityFilter { on: true, formats: Vec::new(), lossless_only: false, min_bits: 24, min_rate: 88_200 };
                a.quality_changed();
            })),
            ("albums back to all, by name", Box::new(|_, a| {
                let mut a = a.borrow_mut();
                a.cfg.quality = crate::config::QualityFilter::default();
                a.quality_changed();
                a.set_card_sort(crate::browse::ALBUMS, crate::ui::CardSort::Name);
            })),
            ("list view", Box::new(|_, a| a.borrow_mut().set_view(1))),
            ("cards view", Box::new(|_, a| a.borrow_mut().set_view(0))),
        ];
        // TVIMP_SNAP_NAV_ONLY="albums;search": only these pages (separated by ';', some names hold a comma)
        let only = std::env::var("TVIMP_SNAP_NAV_ONLY").ok();
        for (name, f) in pages {
            if only.as_ref().is_some_and(|o| !o.split(';').any(|p| p.trim() == name)) {
                continue;
            }
            steps.push(Step::Do(Box::new(move |ui, a| nav_measure(name, ui, || f(ui, a)))));
            if std::env::var_os("TVIMP_SNAP_NAV_SHOTS").is_some() {
                steps.push(Step::Do(Box::new(move |_, a| println!("slots after {name}: {}", a.borrow().slots_debug()))));
            }
            // TVIMP_SNAP_NAV_SHOTS=1: a picture of every page as well
            if std::env::var_os("TVIMP_SNAP_NAV_SHOTS").is_some() {
                steps.push(Step::Shot(format!("nav-{}", name.replace([' ', ','], "-"))));
            }
        }
    }
    // a crossfade in the real window (TVIMP_SNAP_XF=1): a track of the folder plays muted, 15 s before its end, and
    // the window is photographed while the next one fades in (the settings' own crossfade length and rules)
    if std::env::var_os("TVIMP_SNAP_XF").is_some() {
        steps.push(Step::Do(Box::new(|_, a| {
            if let Some(pb) = crate::player::get() {
                pb.borrow_mut().muted = true;
            }
            a.borrow_mut().set_view(1);
            crate::player::play_from_view(0);
            if let Some(pb) = crate::player::get() {
                pb.borrow_mut().apply_dsp();
            }
        })));
        steps.push(Step::Do(Box::new(|_, _| {
            if let Some(pb) = crate::player::get() {
                let d = pb.borrow().duration_secs();
                pb.borrow_mut().seek_secs((d - 15.0).max(0.0));
                println!("xf live: seek to end - 15 s, {}", pb.borrow().xf_debug());
                if std::env::var_os("TVIMP_SNAP_XF_FS").is_some() {
                    crate::fullscreen::toggle(false);
                }
            }
        })));
        for k in 0..8 {
            steps.push(Step::Do(Box::new(move |ui, _| {
                if let Some(pb) = crate::player::get() {
                    println!("xf live {k}: active {} going {} swap {:.2} label {:?} / {}", ui.get_xf_active(), ui.get_xf_going(), ui.get_swap(), ui.get_xf_label(), pb.borrow().xf_debug());
                }
            })));
            if k == 3 || k == 5 {
                steps.push(Step::Shot(format!("xf-live-{k}")));
            }
        }
    }
    // full screen opening (TVIMP_SNAP_FS=1): a track plays muted (silence to the device), the full screen opens and is
    // photographed at a few moments after, its field's drawing time reported (TVIMP_PROF)
    if std::env::var_os("TVIMP_SNAP_FS").is_some() {
        steps.push(Step::Do(Box::new(|_, a| {
            if let Some(pb) = crate::player::get() {
                pb.borrow_mut().muted = true;
            }
            a.borrow_mut().set_view(1);
            crate::player::play_from_view(0);
            if let Some(pb) = crate::player::get() {
                pb.borrow_mut().apply_dsp();
            }
        })));
        steps.push(Step::Do(Box::new(|_, _| {})));
        let out_fs = out.to_path_buf();
        steps.push(Step::Do(Box::new(move |ui, _| {
            if std::env::var_os("TVIMP_SNAP_FS_NOVIS").is_some() {
                ui.global::<crate::Deck>().set_vis_on(false);
            }
            let t0 = std::time::Instant::now();
            nav_measure("full screen, playing", ui, || crate::fullscreen::toggle(false));
            for ms in [16u64, 100, 300, 600, 1000, 2000] {
                let weak = ui.as_weak();
                let dir = out_fs.clone();
                slint::Timer::single_shot(Duration::from_millis(ms), move || {
                    let Some(ui) = weak.upgrade() else { return };
                    if let Ok(buf) = ui.window().take_snapshot() {
                        if let Some(img) = image::RgbaImage::from_raw(buf.width(), buf.height(), buf.as_bytes().to_vec()) {
                            let _ = img.save(dir.join(format!("fs-{ms:04}.png")));
                        }
                    }
                    println!("fs shot at {ms} ms (taken {:.0} ms after opening)", t0.elapsed().as_secs_f64() * 1000.0);
                });
            }
        })));
        steps.push(Step::Do(Box::new(|_, _| {})));
        steps.push(Step::Do(Box::new(|ui, _| nav_measure("full screen closed, playing", ui, || crate::fullscreen::toggle(false)))));
        steps.push(Step::Do(Box::new(|ui, _| nav_measure("full screen again, playing", ui, || crate::fullscreen::toggle(false)))));
        steps.push(Step::Do(Box::new(|ui, _| nav_measure("full screen closed again", ui, || crate::fullscreen::toggle(false)))));

        steps.push(Step::Do(Box::new(|ui, _| ui.invoke_stop())));
    }
    // wheel benchmark (TVIMP_SNAP_WHEEL=1): real wheel notches, what reaches the screen at each vertical blank,
    // for each way of following the wheel (TVIMP_SNAP_WHEEL_MODES="spring,curve,vsync,flush"), list and cards
    if std::env::var_os("TVIMP_SNAP_WHEEL").is_some() {
        let modes = std::env::var("TVIMP_SNAP_WHEEL_MODES").unwrap_or_else(|_| "curve,vsync,paced".into());
        let views = std::env::var("TVIMP_SNAP_WHEEL_VIEWS").unwrap_or_else(|_| "1,0".into());
        for view in views.split(',').filter_map(|v| v.trim().parse::<i32>().ok()) {
            for m in modes.split(',') {
                let mode = match m.trim() {
                    "spring" => crate::scroll::Mode::Spring,
                    "curve" => crate::scroll::Mode::Curve,
                    "vsync" => crate::scroll::Mode::Vsync,
                    _ => crate::scroll::Mode::Paced,
                };
                let name = format!("{} {:?}", if view == 0 { "cards" } else if view == 1 { "list" } else { "compact" }, mode);
                steps.push(Step::Do(Box::new(move |ui, a| {
                    a.borrow_mut().set_view(view);
                    ui.invoke_reset_scroll();
                })));
                steps.push(Step::Do(Box::new(move |ui, _| wheel_start(ui, mode))));
                steps.push(Step::Do(Box::new(|_, _| {})));
                steps.push(Step::Do(Box::new(move |_, _| wheel_stop(&name))));
            }
        }
        steps.push(Step::Do(Box::new(|_, _| crate::scroll::set_mode(crate::scroll::Mode::Paced))));
    }
    if std::env::var_os("TVIMP_SNAP_BENCH").is_some() {
        // cards, then the list whole and with one part switched off at a time (what each part costs)
        let runs: [(i32, i32, &str); 5] = [
            (1, 0, "list"),
            (2, 0, "compact"),
            (0, 0, "cards"),
            (1, 0, "list again"),
            (1, 4096, "list, no cover loading (reference)"),
        ];
        for (view, off, name) in runs {
            steps.push(Step::Do(Box::new(move |ui, a| {
                ui.global::<crate::Bench>().set_off(off);
                a.borrow_mut().set_view(view);
                ui.invoke_reset_scroll();
            })));
            steps.push(Step::Do(Box::new(|ui, _| bench_start(ui))));
            steps.push(Step::Do(Box::new(move |_, _| bench_stop(name))));
        }
    }
    // searches: `TVIMP_SNAP_SEARCH="radiohed;love"` (default: one word)
    let queries = std::env::var("TVIMP_SNAP_SEARCH").unwrap_or_else(|_| "new".into());
    for (k, q) in queries.split(';').filter(|q| !q.trim().is_empty()).enumerate() {
        let q = q.trim().to_string();
        steps.push(Step::Do(Box::new(move |ui, a| {
            ui.set_query(q.as_str().into());
            a.borrow_mut().set_view(0);
            a.borrow_mut().show_search(&q, false);
        })));
        steps.push(Step::Shot(format!("live-03-search-{k}")));
    }
    steps.push(Step::Do(Box::new(|ui, a| {
        ui.set_query("".into());
        a.borrow_mut().show_search("", false);
        a.borrow_mut().show_browse(crate::browse::ALBUMS, true);
    })));
    steps.push(Step::Shot("live-04-albums".into()));
    steps.push(Step::Do(Box::new(|_, a| a.borrow_mut().show_browse(crate::browse::SMART, true))));
    steps.push(Step::Shot("live-04b-smart-lists".into()));
    steps.push(Step::Do(Box::new(|ui, _| {
        if !ui.get_bg_vis() {
            crate::visual::toggle_bg();
        }
    })));
    steps.push(Step::Shot("live-04c-background".into()));
    steps.push(Step::Do(Box::new(|ui, a| {
        if ui.get_bg_vis() {
            crate::visual::toggle_bg();
        }
        a.borrow_mut().show_browse(crate::browse::ALBUMS, true);
    })));
    steps.push(Step::Do(Box::new(|_, a| a.borrow_mut().open_entry(crate::browse::ALBUMS, 0, true))));
    steps.push(Step::Shot("live-05-album-open".into()));
    steps.push(Step::Do(Box::new(|ui, a| {
        a.borrow().show_quality();
        ui.set_qf_open(true);
    })));
    steps.push(Step::Shot("live-06-quality-box".into()));
    steps.push(Step::Do(Box::new(|_, a| {
        let mut a = a.borrow_mut();
        a.cfg.quality = crate::config::QualityFilter { on: true, formats: vec!["FLAC".into()], lossless_only: false, min_bits: 0, min_rate: 96_000 };
        a.quality_changed();
    })));
    steps.push(Step::Shot("live-07-quality-on".into()));
    steps.push(Step::Do(Box::new(|ui, a| {
        ui.set_qf_open(false);
        let mut a = a.borrow_mut();
        a.cfg.quality = crate::config::QualityFilter::default();
        a.quality_changed();
    })));
    steps.push(Step::Do(Box::new(|ui, a| {
        ui.set_repeat(1);
        a.borrow_mut().show_queue(true);
    })));
    steps.push(Step::Shot("live-08-queue-repeat".into()));
    if let Some(n) = output_steps {
        steps.truncate(n);
    }
    let steps: Vec<Step> = steps
        .into_iter()
        .flat_map(|s| match s {
            Step::Shot(n) => vec![Step::Do(Box::new(|ui: &crate::MainWindow, _: &Rc<RefCell<crate::ui::App>>| ui.window().request_redraw())), Step::Shot(n)],
            d => vec![d],
        })
        .collect();
    let steps = Rc::new(steps);
    let step = Rc::new(Cell::new(0usize));
    let timer = slint::Timer::default();
    let app2 = app.clone();
    if std::env::var_os("TVIMP_SNAP_PAUSE").is_some() {
        if let Some(dir) = &folder {
            app.borrow_mut().show_folder(dir, true);
        }
        let (weak, seen) = (ui.as_weak(), Cell::new(0.0));
        let began = Cell::new(std::time::Instant::now());
        timer.start(slint::TimerMode::Repeated, Duration::from_millis(50), move || {
            let Some(ui) = weak.upgrade() else { return };
            match pause_script(step.get(), began.get().elapsed().as_secs_f64(), &ui, &seen) {
                Some(true) => {
                    step.set(step.get() + 1);
                    began.set(std::time::Instant::now());
                }
                Some(false) => drop(slint::quit_event_loop()),
                None => {}
            }
        });
        slint::run_event_loop().expect("run");
        let _ = ui.hide();
        crate::player::shutdown();
        app.borrow().scanner.shutdown();
        return;
    }
    timer.start(slint::TimerMode::Repeated, Duration::from_millis(1500), move || {
        let Some(ui) = weak.upgrade() else { return };
        let n = step.get();
        step.set(n + 1);
        match steps.get(n) {
            Some(Step::Do(f)) => f(&ui, &app2),
            Some(Step::Shot(name)) => {
                if std::env::var_os("TVIMP_SNAP_NAV_SHOTS").is_some() {
                    println!("slots at shot {name}: {}", app2.borrow().slots_debug());
                }
                ui.window().request_redraw();
                if let Ok(buf) = ui.window().take_snapshot() {
                    if let Some(img) = image::RgbaImage::from_raw(buf.width(), buf.height(), buf.as_bytes().to_vec()) {
                        let _ = img.save(out.join(format!("{name}.png")));
                    }
                }
                println!("live shot {name}");
            }
            None => {
                let _ = slint::quit_event_loop();
            }
        }
    });
    slint::run_event_loop().expect("run");
    let _ = ui.hide();
    drop(timer);
    crate::player::shutdown();
    app.borrow().scanner.shutdown();
}
