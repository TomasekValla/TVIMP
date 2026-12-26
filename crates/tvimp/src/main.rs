//! TVIMP: a local music player with a quality-aware library.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod actions;
mod browse;
mod audio_controls;
mod audio_eq;
mod audio_rack;
mod config;
mod covers;
#[cfg_attr(target_os = "linux", path = "desktop_linux.rs")]
mod desktop;
mod dialogs;
mod dyn_graph;
mod fileops;
mod fullscreen;
mod integrations;
mod library;
mod lyrics;
mod mini;
#[cfg_attr(target_os = "linux", path = "media_linux.rs")]
mod media;
mod output;
mod paths;
mod perf;
mod player;
mod playlists;
mod scroll;
mod handover;
mod history;
mod search;
mod settings;
mod shapes;
mod shortcuts;
mod snapshot;
mod stats;
mod sound;
mod sound_file;
mod sys;
mod tags;
mod tone;
mod tone_ui;
mod ui;
mod update;
mod visual;
mod window;

use std::sync::Arc;
use std::time::{Duration, Instant};

slint::include_modules!();

fn main() {
    // a crash leaves its message in crash.log (the release build has no console to print it to)
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let thread = std::thread::current().name().unwrap_or("?").to_string();
        let line = format!(
            "{} [{thread}] {info}
{}

",
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs()),
            std::backtrace::Backtrace::force_capture()
        );
        let path = paths::cache_dir().join("crash.log");
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
            use std::io::Write;
            let _ = f.write_all(line.as_bytes());
        }
        default_hook(info);
    }));
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(String::as_str) == Some("--sound") {
        std::process::exit(sound_file::cli(&args[2..]));
    }
    // the install script: the app menu entry for this user
    #[cfg(target_os = "linux")]
    if args.get(1).map(String::as_str) == Some("--install-desktop") {
        std::process::exit(if desktop::install_desktop() { 0 } else { 1 });
    }
    if args.get(1).map(String::as_str) == Some("--scan-test") {
        scan_test(&args[2..]);
        return;
    }
    // development: an update from local files (`--update-test <exe> <minisig> <version>`), exe swap included
    if args.get(1).map(String::as_str) == Some("--update-test") && args.len() >= 5 {
        let url = |p: &str| format!("file:///{}", p.replace('\\', "/"));
        let r = update::Release { version: update::parse_tag(&args[4]).unwrap_or(update::current()), page: String::new(), exe_url: url(&args[2]), sig_url: url(&args[3]) };
        let res = update::install(&r);
        let _ = std::fs::write(std::env::current_exe().map(|e| e.with_extension("result.txt")).unwrap_or_default(), format!("{res:?}"));
        return;
    }
    // development: what a radio from this track would play (reads the library cache only)
    if args.get(1).map(String::as_str) == Some("--radio-test") {
        let mut lib = library::Library::default();
        let mut tracks: Vec<library::Track> = library::load_cache().into_values().collect();
        tracks.sort_by(|a, b| a.path.cmp(&b.path));
        lib.set_tracks(tracks);
        for want in &args[2..] {
            let want = want.to_lowercase();
            let Some(seed) = lib.tracks.iter().position(|t| t.display_title().to_lowercase().contains(&want)) else { continue };
            let s = &lib.tracks[seed];
            // written, not println!: a closed pipe (| head) must not panic
            use std::io::Write;
            let mut out = std::io::stdout();
            let _ = writeln!(out, "== {} / {} [{}] {:?} bpm {:?} lufs", s.display_title(), s.display_artist(), s.display_genre().unwrap_or_default(), s.bpm, s.lufs);
            for i in browse::radio(&lib, seed, 20, &Default::default()) {
                let t = &lib.tracks[i];
                let _ = writeln!(out, "   {} / {} [{}] {:?} bpm {:?} lufs", t.display_title(), t.display_artist(), t.display_genre().unwrap_or_default(), t.bpm, t.lufs);
            }
        }
        return;
    }
    if args.get(1).map(String::as_str) == Some("--live-snapshots") {
        cjk_fallback();
        snapshot::run_live(std::path::Path::new(args.get(2).map(String::as_str).unwrap_or("snapshots")));
        return;
    }
    if args.get(1).map(String::as_str) == Some("--snapshots") {
        cjk_fallback();
        snapshot::run(std::path::Path::new(args.get(2).map(String::as_str).unwrap_or("snapshots")));
        return;
    }
    // started by an update: the old TVIMP ends first, then its leftover exe goes
    update::wait_for_previous(&args);
    update::clean_old();
    // one TVIMP at a time: files opened from Explorer go to the running one
    let open_request = handover::request_from_args(&args);
    if desktop::hand_off(open_request.as_ref()) {
        return;
    }
    cjk_fallback();
    // development: TVIMP_WINDOW_POS="x,y" (physical px) opens the window there without taking the focus, so a test
    // window can go to another monitor and then fills it ("last": where it was, also without the focus)
    if let Ok(v) = std::env::var("TVIMP_WINDOW_POS") {
        let at = v.split_once(',').and_then(|(a, b)| Some((a.trim().parse::<i32>().ok()?, b.trim().parse::<i32>().ok()?)));
        let selector = slint::BackendSelector::new().with_winit_window_attributes_hook(move |a| match at {
            Some((x, y)) => a.with_active(false).with_position(slint::winit_030::winit::dpi::PhysicalPosition::new(x, y)),
            None => a.with_active(false),
        });
        let _ = selector.select();
    }
    let ui = MainWindow::new().expect("create the main window");
    // the window belongs to tvimp.desktop (Wayland takes its name and icon from there). Slint knows its platform only
    // once a component exists, and the window itself is made later, when it is shown.
    #[cfg(target_os = "linux")]
    if let Err(e) = slint::set_xdg_app_id("tvimp") {
        eprintln!("app id: {e}");
    }
    let app = ui::start(&ui);
    player::init(&ui);
    sound::init(&ui);
    fullscreen::wire(&ui);
    dialogs::wire(&ui);
    tags::wire(&ui);
    settings::wire(&ui);
    scroll::install(&ui);
    sound_file::start();
    ui.set_on_linux(cfg!(target_os = "linux"));
    ui.set_app_version(env!("CARGO_PKG_VERSION").into());
    {
        desktop::start(app.borrow().cfg.close_to_tray);
        if std::env::var_os("TVIMP_CONFIG_DIR").is_none() {
            desktop::refresh_registration();
        }
        ui.window().on_close_requested(handover::close_requested);
    }
    window::restore(&ui, &app.borrow().cfg);
    ui.show().expect("show the main window");
    // development: TVIMP_PERF=1 measures how smoothly it runs, prints the numbers and ends
    if std::env::var_os("TVIMP_PERF").is_some() {
        slint::Timer::single_shot(std::time::Duration::from_secs(3), || perf::start(true));
    }
    {
        // the real window exists once the event loop runs: on top and the media controls wait for it
        let weak = ui.as_weak();
        let on_top = app.borrow().cfg.on_top;
        let tries = std::rc::Rc::new(std::cell::Cell::new(0u32));
        let timer = std::rc::Rc::new(slint::Timer::default());
        let t2 = timer.clone();
        timer.start(slint::TimerMode::Repeated, std::time::Duration::from_millis(50), move || {
            tries.set(tries.get() + 1);
            let Some(ui) = weak.upgrade() else { return t2.stop() };
            if let Some(h) = media::window_handle(&ui) {
                window::bring_on_screen(&ui);
                window::reveal();
                if on_top {
                    handover::set_on_top(&ui, true);
                }
                media::start(h);
                // development: TVIMP_MINI=1 opens the mini player at start
                if std::env::var_os("TVIMP_MINI").is_some() {
                    mini::toggle();
                }
                t2.stop();
            } else if tries.get() > 200 {
                window::reveal();
                t2.stop();
            }
        });
        std::mem::forget(timer);
        if let Some(req) = open_request {
            slint::Timer::single_shot(std::time::Duration::from_millis(50), move || handover::open(req));
        }
    }
    // a look for updates a little after the start (Settings > About can turn it off)
    if app.borrow().cfg.update_check && std::env::var_os("TVIMP_CONFIG_DIR").is_none() {
        slint::Timer::single_shot(std::time::Duration::from_secs(20), || update::check_now(true));
    }
    // the window's close button ends the loop (or hides the window into the tray)
    slint::run_event_loop_until_quit().expect("run the UI");
    desktop::shutdown();
    window::remember();
    let _ = ui.hide();
    player::shutdown();
    stats::save();
    let a = app.borrow();
    a.cfg.save();
    a.scanner.shutdown();
}

/// Characters our fonts lack (Chinese, Japanese, symbols) fall back to Slint's generic sans-serif family. The
/// bundled Noto Sans SC (SIL OFL) becomes that family: Windows' own CJK fonts carry embedded bitmaps for small
/// sizes, which Slint drew as nothing (titles vanished at some sizes). Slint reads it from a folder, so the
/// embedded files are written to the cache once.
fn cjk_fallback() {
    if std::env::var_os("SLINT_DEFAULT_FONT").is_some() {
        return;
    }
    const FONTS: [(&str, &[u8]); 2] = [
        ("NotoSansSC-Regular.ttf", include_bytes!("../../../assets/fonts/cjk/NotoSansSC-Regular.ttf")),
        ("NotoSansSC-Bold.ttf", include_bytes!("../../../assets/fonts/cjk/NotoSansSC-Bold.ttf")),
    ];
    let dir = paths::cache_dir().join("fonts");
    let _ = std::fs::create_dir_all(&dir);
    let mut ok = true;
    for (name, bytes) in FONTS {
        let p = dir.join(name);
        if std::fs::metadata(&p).map(|m| m.len()).ok() != Some(bytes.len() as u64) && paths::write_atomic(&p, bytes).is_err() {
            ok = false;
        }
    }
    if ok {
        std::env::set_var("SLINT_DEFAULT_FONT", &dir);
    }
}

/// Headless: scans the given folders and prints timings (development aid; set TVIMP_CACHE_DIR for a throw-away cache).
fn scan_test(dirs: &[String]) {
    let roots: Vec<_> = dirs.iter().map(std::path::PathBuf::from).collect();
    let t0 = Instant::now();
    let scanner = library::scanner::Scanner::start(roots, Arc::new(|| {}));
    println!("workers: {}", scanner.workers);
    let mut last = (0, 0, 0);
    let mut probed_at = None;
    loop {
        std::thread::sleep(Duration::from_millis(500));
        let c = scanner.shared.lib.read().unwrap().counts();
        if c != last {
            println!("{:>7.1}s  tracks {}  probed {}  analyzed {}", t0.elapsed().as_secs_f64(), c.0, c.1, c.2);
            last = c;
        }
        if c.0 > 0 && c.1 == c.0 && probed_at.is_none() {
            probed_at = Some(t0.elapsed());
        }
        let listing = scanner.shared.listing_active.load(std::sync::atomic::Ordering::Acquire);
        if !listing && c.0 > 0 && c.2 == c.0 && scanner.shared.busy.load(std::sync::atomic::Ordering::Acquire) == 0 {
            break;
        }
    }
    println!("all probed after {:?}, all analyzed after {:?}", probed_at, t0.elapsed());
    scanner.shutdown();
}
