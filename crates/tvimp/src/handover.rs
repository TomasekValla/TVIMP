//! Files and commands that reach TVIMP from outside (the command line, the file manager, another TVIMP, a drop on the
//! window), and showing, hiding and ending the window. The same on every system; how another TVIMP or the tray talks
//! to this one is in `desktop.rs` (Windows) and `desktop_linux.rs`.

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use slint::ComponentHandle;

use crate::desktop::set_tray;
use crate::MainWindow;

/// TVIMP is ending: closing the window no longer hides it into the tray.
static QUITTING: AtomicBool = AtomicBool::new(false);

/// What a TVIMP started with files asks for: play them, or add them to the queue.
pub struct Request {
    pub queue: bool,
    pub paths: Vec<PathBuf>,
}

/// Files on the command line: `TVIMP <files>` and `TVIMP --play <files>` play them, `TVIMP --queue <files>` adds
/// them to the queue (Explorer's menu uses both). Folders count too.
pub fn request_from_args(args: &[String]) -> Option<Request> {
    let mut queue = false;
    let mut paths = Vec::new();
    for a in args.iter().skip(1) {
        match a.as_str() {
            "--queue" => queue = true,
            "--play" => queue = false,
            s if s.starts_with("--") => {}
            s => {
                // absolute: a running TVIMP that gets it has a working folder of its own
                let p = std::path::absolute(s).unwrap_or_else(|_| PathBuf::from(s));
                if p.exists() {
                    paths.push(p);
                }
            }
        }
    }
    (!paths.is_empty()).then_some(Request { queue, paths })
}

/// The tag of this TVIMP's settings folder: a test copy with its own settings never talks to the real one.
pub fn tag() -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in crate::paths::config_dir().to_string_lossy().to_lowercase().bytes() {
        h = (h ^ b as u64).wrapping_mul(0x0100_0000_01b3);
    }
    format!("{:08x}", h as u32)
}

pub fn encode(req: Option<&Request>) -> Vec<u8> {
    let mut s = String::from(match req {
        None => "show",
        Some(r) if r.queue => "queue",
        Some(_) => "play",
    });
    for p in req.map(|r| r.paths.as_slice()).unwrap_or_default() {
        s.push('\n');
        s.push_str(&p.to_string_lossy());
    }
    s.into_bytes()
}

pub fn decode(bytes: &[u8]) -> Option<(String, Vec<PathBuf>)> {
    let s = std::str::from_utf8(bytes).ok()?;
    let mut lines = s.split('\n');
    let kind = lines.next()?.to_string();
    Some((kind, lines.filter(|l| !l.is_empty()).map(PathBuf::from).collect()))
}

pub fn with_player(f: impl FnOnce(&mut crate::player::Playback)) {
    if let Some(pb) = crate::player::get() {
        f(&mut pb.borrow_mut());
    }
}

/// The window's close button: into the tray when that is on (the music keeps playing), else TVIMP ends.
pub fn close_requested() -> slint::CloseRequestResponse {
    let tray = crate::ui::app().is_some_and(|a| a.try_borrow().map(|a| a.cfg.close_to_tray).unwrap_or(false));
    if tray && crate::desktop::tray_works() && !QUITTING.load(Ordering::Acquire) {
        set_tray(true);
    } else {
        let _ = slint::quit_event_loop();
    }
    slint::CloseRequestResponse::HideWindow
}

/// Ends TVIMP (the tray's Quit).
pub fn quit() {
    QUITTING.store(true, Ordering::Release);
    let _ = slint::quit_event_loop();
}

fn main_window() -> Option<MainWindow> {
    crate::ui::app().and_then(|a| a.try_borrow().ok().and_then(|a| a.ui.upgrade()))
}

/// Brings the window back (from the tray, from behind other windows).
pub fn show_window() {
    let Some(ui) = main_window() else { return };
    // On Linux a hidden window is gone and `show` makes a new one. Slint still believes that it is maximized and
    // would not say so to the new one: it came back larger than a small screen.
    #[cfg(target_os = "linux")]
    if !ui.window().is_visible() && ui.window().is_maximized() {
        ui.window().set_maximized(false);
        ui.window().set_maximized(true);
    }
    let _ = ui.show();
    ui.window().set_minimized(false);
    use slint::winit_030::WinitWindowAccessor;
    ui.window().with_winit_window(|w| w.focus_window());
}

/// The "Always on top" switch.
pub fn set_on_top(ui: &MainWindow, on: bool) {
    use slint::winit_030::winit::window::WindowLevel;
    use slint::winit_030::WinitWindowAccessor;
    ui.window().with_winit_window(|w| w.set_window_level(if on { WindowLevel::AlwaysOnTop } else { WindowLevel::Normal }));
}

thread_local! {
    /// Files handed over in quick succession (Explorer starts one TVIMP per selected file): gathered, then played
    /// together in the order they came.
    static PENDING: RefCell<Option<(bool, Vec<PathBuf>)>> = const { RefCell::new(None) };
}

/// A file or folder dropped on the window: into the queue (plays at once when nothing plays).
pub fn dropped(p: PathBuf) {
    received("queue", vec![p]);
}

pub fn received(kind: &str, paths: Vec<PathBuf>) {
    debug(&format!("received {kind} {paths:?}"));
    if kind == "show" || paths.is_empty() {
        show_window();
        return;
    }
    let queue = kind == "queue";
    let first = PENDING.with(|p| {
        let mut p = p.borrow_mut();
        match p.as_mut() {
            Some((_, v)) => {
                v.extend(paths);
                false
            }
            None => {
                *p = Some((queue, paths));
                true
            }
        }
    });
    if first {
        slint::Timer::single_shot(Duration::from_millis(300), || {
            if let Some((queue, paths)) = PENDING.with(|p| p.borrow_mut().take()) {
                open(Request { queue, paths });
            }
        });
    }
}

/// Every audio file of these paths (a folder: all its files, subfolders included, in name order).
fn expand(paths: &[PathBuf]) -> Vec<PathBuf> {
    fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
        let Ok(rd) = std::fs::read_dir(dir) else { return };
        let mut files = Vec::new();
        let mut dirs = Vec::new();
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                dirs.push(p);
            } else if crate::library::is_audio(&p) {
                files.push(p);
            }
        }
        let key = |p: &PathBuf| p.file_name().map(|n| n.to_string_lossy().to_lowercase()).unwrap_or_default();
        files.sort_by(|a, b| crate::library::natural_cmp(&key(a), &key(b)));
        dirs.sort_by(|a, b| crate::library::natural_cmp(&key(a), &key(b)));
        out.extend(files);
        for d in dirs {
            walk(&d, out);
        }
    }
    let mut out = Vec::new();
    for p in paths {
        if p.is_dir() {
            walk(p, &mut out);
        } else if crate::playlists::is_m3u(p) {
            if let Some(pl) = crate::playlists::read(p) {
                out.extend(pl.entries.iter().map(|e| PathBuf::from(&e.path)).filter(|f| f.is_file() && crate::library::is_audio(f)));
            }
        } else if crate::library::is_audio(p) {
            out.push(p.clone());
        }
    }
    out
}

/// Development: `TVIMP_DESK_LOG=<file>` logs what other TVIMPs hand over.
pub fn debug(line: &str) {
    if let Some(p) = std::env::var_os("TVIMP_DESK_LOG") {
        use std::io::Write;
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(p) {
            let _ = writeln!(f, "{line}");
        }
    }
}

/// Plays the files (or adds them to the queue); files outside the library join it for this session.
/// A table of songs (a CSV from Exportify) becomes a playlist instead.
pub fn open(req: Request) {
    let (tables, paths): (Vec<PathBuf>, Vec<PathBuf>) = req.paths.into_iter().partition(|p| crate::playlists::is_csv(p));
    let Some(app) = crate::ui::app() else { return };
    if !tables.is_empty() {
        show_window();
        app.borrow_mut().import_playlists(&tables);
        if paths.is_empty() {
            return;
        }
    }
    let files = expand(&paths);
    if files.is_empty() {
        app.borrow().toast("Nothing TVIMP can play there");
        return;
    }
    let tracks = app.borrow().scanner.add_files(&files);
    debug(&format!("open queue={} files={files:?} tracks={tracks:?}", req.queue));
    if tracks.is_empty() {
        return;
    }
    if req.queue {
        with_player(|p| p.enqueue(&tracks, false));
        let n = tracks.len();
        app.borrow().toast(&if n == 1 { "Added 1 track to the queue".to_string() } else { format!("Added {n} tracks to the queue") });
    } else {
        with_player(|p| p.play_list(tracks, 0, Some(false)));
        show_window();
    }
}
