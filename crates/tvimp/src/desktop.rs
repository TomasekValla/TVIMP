//! TVIMP on the Windows desktop: one TVIMP at a time (files opened from Explorer go to the running one), the tray
//! icon (close to the tray), always on top, and the current user's registry entries for "Make default" and
//! Explorer's menu (HKCU only: nothing machine-wide, no admin rights).
//!
//! A hidden window on its own thread receives the files other TVIMP processes hand over (WM_COPYDATA) and the tray
//! icon's clicks; whatever touches the player or the window is sent to the UI thread.

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU32, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use windows::core::{w, HSTRING, PCWSTR};
use windows::Win32::Foundation::{CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::System::DataExchange::COPYDATASTRUCT;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Registry::{
    RegCloseKey, RegCreateKeyExW, RegDeleteTreeW, RegGetValueW, RegSetValueExW, HKEY, HKEY_CURRENT_USER, KEY_READ, KEY_WRITE,
    REG_OPTION_NON_VOLATILE, REG_SZ, RRF_RT_REG_SZ,
};
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::Shell::{
    SHChangeNotify, Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY, NOTIFYICONDATAW,
    NOTIFY_ICON_MESSAGE, SHCNE_ASSOCCHANGED, SHCNF_IDLIST,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu, DispatchMessageW, FindWindowW, GetCursorPos,
    GetMessageW, GetSystemMetrics, GetWindowThreadProcessId, LoadImageW, PostMessageW, RegisterClassW, RegisterWindowMessageW,
    SendMessageW, SetForegroundWindow, TrackPopupMenu, TranslateMessage, AllowSetForegroundWindow, HICON, IMAGE_ICON,
    LR_DEFAULTCOLOR, MF_SEPARATOR, MF_STRING, MSG, SM_CXSMICON, SM_CYSMICON, TPM_NONOTIFY, TPM_RETURNCMD, TPM_RIGHTBUTTON,
    WINDOW_EX_STYLE, WM_APP, WM_CONTEXTMENU, WM_COPYDATA, WM_LBUTTONUP, WM_NULL, WM_RBUTTONUP, WNDCLASSW, WS_OVERLAPPED,
};

use slint::ComponentHandle;

use crate::MainWindow;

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
                let p = PathBuf::from(s);
                if p.exists() {
                    paths.push(p);
                }
            }
        }
    }
    (!paths.is_empty()).then_some(Request { queue, paths })
}

/// The tag of this TVIMP's settings folder: a test copy with its own settings never talks to the real one.
fn tag() -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in crate::paths::config_dir().to_string_lossy().to_lowercase().bytes() {
        h = (h ^ b as u64).wrapping_mul(0x0100_0000_01b3);
    }
    format!("{:08x}", h as u32)
}

fn class_name() -> HSTRING {
    HSTRING::from(format!("TVIMP-desktop-{}", tag()))
}

/// Marks WM_COPYDATA messages as ours ("TVMP").
const COPY_ID: usize = 0x5456_4d50;

fn encode(req: Option<&Request>) -> Vec<u8> {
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

fn decode(bytes: &[u8]) -> Option<(String, Vec<PathBuf>)> {
    let s = std::str::from_utf8(bytes).ok()?;
    let mut lines = s.split('\n');
    let kind = lines.next()?.to_string();
    Some((kind, lines.filter(|l| !l.is_empty()).map(PathBuf::from).collect()))
}

/// Another TVIMP with the same settings already runs: it gets the files (or is brought up) and this one ends
/// (returns true). Otherwise this TVIMP becomes the one (the named mutex stays held until it exits).
pub fn hand_off(req: Option<&Request>) -> bool {
    let name = HSTRING::from(format!("Local\\TVIMP-{}", tag()));
    unsafe {
        let Ok(h) = CreateMutexW(None, false, &name) else { return false };
        if GetLastError() != ERROR_ALREADY_EXISTS {
            // kept open for the life of the process
            return false;
        }
        let _ = CloseHandle(h);
        let class = class_name();
        // the running TVIMP may still be starting: its window comes a moment after the mutex
        let deadline = Instant::now() + Duration::from_secs(8);
        loop {
            if let Ok(hwnd) = FindWindowW(&class, PCWSTR::null()) {
                if !hwnd.is_invalid() {
                    let mut pid = 0u32;
                    GetWindowThreadProcessId(hwnd, Some(&mut pid));
                    // Explorer started us in the foreground: the running TVIMP may come to the front
                    let _ = AllowSetForegroundWindow(pid);
                    let bytes = encode(req);
                    let cds = COPYDATASTRUCT { dwData: COPY_ID, cbData: bytes.len() as u32, lpData: bytes.as_ptr() as *mut _ };
                    SendMessageW(hwnd, WM_COPYDATA, Some(WPARAM(0)), Some(LPARAM(&cds as *const _ as isize)));
                    return true;
                }
            }
            if Instant::now() > deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

const WM_TRAY: u32 = WM_APP + 1;
const WM_TRAY_SET: u32 = WM_APP + 2;
const WM_TRAY_TIP: u32 = WM_APP + 3;

static HWND_MSG: AtomicIsize = AtomicIsize::new(0);
static TASKBAR_CREATED: AtomicU32 = AtomicU32::new(0);
/// The tray icon is wanted (the "Close to the tray" switch) / shown now.
static TRAY_WANT: AtomicBool = AtomicBool::new(false);
static TRAY_SHOWN: AtomicBool = AtomicBool::new(false);
/// What the tray menu and tooltip say.
static PLAYING: AtomicBool = AtomicBool::new(false);
static TIP: Mutex<String> = Mutex::new(String::new());
/// The window was closed into the tray (the event loop keeps running).
static QUITTING: AtomicBool = AtomicBool::new(false);

fn hwnd() -> Option<HWND> {
    let h = HWND_MSG.load(Ordering::Acquire);
    (h != 0).then_some(HWND(h as *mut _))
}

/// Starts the hidden window (other TVIMPs and the tray talk to it). Call once the UI exists.
pub fn start(tray: bool) {
    TRAY_WANT.store(tray, Ordering::Release);
    let _ = std::thread::Builder::new().name("desktop".into()).spawn(|| unsafe { run() });
}

unsafe fn run() {
    let class = class_name();
    let inst = GetModuleHandleW(None).unwrap_or_default();
    let wc = WNDCLASSW { lpfnWndProc: Some(wndproc), hInstance: inst.into(), lpszClassName: PCWSTR(class.as_ptr()), ..Default::default() };
    RegisterClassW(&wc);
    // a plain top-level window that is never shown (other TVIMPs find it by its class)
    let Ok(hwnd) = CreateWindowExW(WINDOW_EX_STYLE(0), &class, w!("TVIMP"), WS_OVERLAPPED, 0, 0, 0, 0, None, None, Some(inst.into()), None) else {
        return;
    };
    HWND_MSG.store(hwnd.0 as isize, Ordering::Release);
    TASKBAR_CREATED.store(RegisterWindowMessageW(w!("TaskbarCreated")), Ordering::Release);
    if TRAY_WANT.load(Ordering::Acquire) {
        tray_icon(hwnd, true);
    }
    let mut msg = MSG::default();
    while GetMessageW(&mut msg, None, 0, 0).as_bool() {
        let _ = TranslateMessage(&msg);
        DispatchMessageW(&msg);
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_COPYDATA => {
            let cds = &*(lp.0 as *const COPYDATASTRUCT);
            if cds.dwData == COPY_ID && !cds.lpData.is_null() {
                let bytes = std::slice::from_raw_parts(cds.lpData as *const u8, cds.cbData as usize);
                if let Some((kind, paths)) = decode(bytes) {
                    let _ = slint::invoke_from_event_loop(move || received(&kind, paths));
                }
                return LRESULT(1);
            }
        }
        WM_TRAY => {
            match (lp.0 as u32) & 0xffff {
                WM_LBUTTONUP => {
                    let _ = slint::invoke_from_event_loop(show_window);
                }
                WM_RBUTTONUP | WM_CONTEXTMENU => tray_menu(hwnd),
                _ => {}
            }
            return LRESULT(0);
        }
        WM_TRAY_SET => {
            tray_icon(hwnd, wp.0 != 0);
            return LRESULT(0);
        }
        WM_TRAY_TIP => {
            if TRAY_SHOWN.load(Ordering::Acquire) {
                notify(hwnd, NIM_MODIFY);
            }
            return LRESULT(0);
        }
        m if m != 0 && m == TASKBAR_CREATED.load(Ordering::Acquire) => {
            // Explorer restarted: the icon is gone, add it again
            if TRAY_SHOWN.load(Ordering::Acquire) {
                notify(hwnd, NIM_ADD);
            }
        }
        _ => {}
    }
    DefWindowProcW(hwnd, msg, wp, lp)
}

fn app_icon() -> HICON {
    static ICON: AtomicIsize = AtomicIsize::new(0);
    let h = ICON.load(Ordering::Acquire);
    if h != 0 {
        return HICON(h as *mut _);
    }
    unsafe {
        let inst = GetModuleHandleW(None).unwrap_or_default();
        // the exe's own icon (resource 1), at the size the tray wants
        let icon = LoadImageW(
            Some(inst.into()),
            PCWSTR(1 as *const u16),
            IMAGE_ICON,
            GetSystemMetrics(SM_CXSMICON),
            GetSystemMetrics(SM_CYSMICON),
            LR_DEFAULTCOLOR,
        )
        .map(|h| h.0 as isize)
        .unwrap_or(0);
        ICON.store(icon, Ordering::Release);
        HICON(icon as *mut _)
    }
}

unsafe fn notify(hwnd: HWND, op: NOTIFY_ICON_MESSAGE) {
    let mut d = NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: 1,
        uFlags: NIF_ICON | NIF_MESSAGE | NIF_TIP,
        uCallbackMessage: WM_TRAY,
        hIcon: app_icon(),
        ..Default::default()
    };
    let tip = TIP.lock().map(|t| t.clone()).unwrap_or_default();
    let tip = if tip.is_empty() { "TVIMP".to_string() } else { format!("TVIMP\n{tip}") };
    for (i, c) in tip.encode_utf16().take(d.szTip.len() - 1).enumerate() {
        d.szTip[i] = c;
    }
    let _ = Shell_NotifyIconW(op, &d);
}

unsafe fn tray_icon(hwnd: HWND, on: bool) {
    let shown = TRAY_SHOWN.load(Ordering::Acquire);
    if on && !shown {
        notify(hwnd, NIM_ADD);
    } else if !on && shown {
        notify(hwnd, NIM_DELETE);
    }
    TRAY_SHOWN.store(on, Ordering::Release);
}

unsafe fn tray_menu(hwnd: HWND) {
    let Ok(m) = CreatePopupMenu() else { return };
    let _ = AppendMenuW(m, MF_STRING, 1, if PLAYING.load(Ordering::Acquire) { w!("Pause") } else { w!("Play") });
    let _ = AppendMenuW(m, MF_STRING, 2, w!("Next track"));
    let _ = AppendMenuW(m, MF_STRING, 3, w!("Previous track"));
    let _ = AppendMenuW(m, MF_SEPARATOR, 0, PCWSTR::null());
    let _ = AppendMenuW(m, MF_STRING, 4, w!("Show TVIMP"));
    let _ = AppendMenuW(m, MF_STRING, 5, w!("Quit TVIMP"));
    let mut pt = POINT::default();
    let _ = GetCursorPos(&mut pt);
    // without this the menu stays open when clicking elsewhere
    let _ = SetForegroundWindow(hwnd);
    let cmd = TrackPopupMenu(m, TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON, pt.x, pt.y, None, hwnd, None);
    let _ = PostMessageW(Some(hwnd), WM_NULL, WPARAM(0), LPARAM(0));
    let _ = DestroyMenu(m);
    let _ = slint::invoke_from_event_loop(move || match cmd.0 {
        1 => with_player(|p| p.toggle()),
        2 => with_player(|p| p.next(true)),
        3 => with_player(|p| p.prev()),
        4 => show_window(),
        5 => quit(),
        _ => {}
    });
}

fn with_player(f: impl FnOnce(&mut crate::player::Playback)) {
    if let Some(pb) = crate::player::get() {
        f(&mut pb.borrow_mut());
    }
}

/// The "Close to the tray" switch: the icon shows while it is on.
pub fn set_tray(on: bool) {
    TRAY_WANT.store(on, Ordering::Release);
    if let Some(h) = hwnd() {
        unsafe {
            let _ = PostMessageW(Some(h), WM_TRAY_SET, WPARAM(on as usize), LPARAM(0));
        }
    }
}

/// Playback changed: the tray menu's Play / Pause and the tooltip follow.
pub fn now_playing(text: Option<String>, playing: bool) {
    PLAYING.store(playing, Ordering::Release);
    if let Some(t) = text {
        if let Ok(mut tip) = TIP.lock() {
            if *tip == t {
                return;
            }
            *tip = t;
        }
        if let Some(h) = hwnd() {
            unsafe {
                let _ = PostMessageW(Some(h), WM_TRAY_TIP, WPARAM(0), LPARAM(0));
            }
        }
    }
}

/// The window's close button: into the tray when that is on (the music keeps playing), else TVIMP ends.
pub fn close_requested() -> slint::CloseRequestResponse {
    let tray = crate::ui::app().is_some_and(|a| a.try_borrow().map(|a| a.cfg.close_to_tray).unwrap_or(false));
    if tray && !QUITTING.load(Ordering::Acquire) {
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

/// Ends the tray icon when TVIMP ends (a dead icon would stay by the clock until the mouse passes over it).
pub fn shutdown() {
    if let Some(h) = hwnd() {
        if TRAY_SHOWN.load(Ordering::Acquire) {
            unsafe { notify(h, NIM_DELETE) };
        }
    }
}

fn main_window() -> Option<MainWindow> {
    crate::ui::app().and_then(|a| a.try_borrow().ok().and_then(|a| a.ui.upgrade()))
}

/// Brings the window back (from the tray, from behind other windows).
pub fn show_window() {
    let Some(ui) = main_window() else { return };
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

fn received(kind: &str, paths: Vec<PathBuf>) {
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
    let is_playlist = |p: &Path| p.extension().and_then(|e| e.to_str()).is_some_and(|e| e.eq_ignore_ascii_case("m3u8") || e.eq_ignore_ascii_case("m3u"));
    let mut out = Vec::new();
    for p in paths {
        if p.is_dir() {
            walk(p, &mut out);
        } else if is_playlist(p) {
            if let Some(pl) = crate::playlists::read(p) {
                out.extend(pl.paths.iter().map(PathBuf::from).filter(|f| f.is_file() && crate::library::is_audio(f)));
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
pub fn open(req: Request) {
    let files = expand(&req.paths);
    let Some(app) = crate::ui::app() else { return };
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

// ---- registry: default player and Explorer's menu (HKCU) ----

struct Key(HKEY);

impl Drop for Key {
    fn drop(&mut self) {
        unsafe {
            let _ = RegCloseKey(self.0);
        }
    }
}

fn create(base: HKEY, path: &str) -> Option<Key> {
    let mut k = HKEY::default();
    let r = unsafe { RegCreateKeyExW(base, &HSTRING::from(path), None, PCWSTR::null(), REG_OPTION_NON_VOLATILE, KEY_WRITE | KEY_READ, None, &mut k, None) };
    r.is_ok().then_some(Key(k))
}

/// Sets a text value (`name` None: the key's default value).
fn set(base: HKEY, path: &str, name: Option<&str>, value: &str) -> bool {
    let Some(k) = create(base, path) else { return false };
    let wide: Vec<u16> = value.encode_utf16().chain(std::iter::once(0)).collect();
    let bytes = unsafe { std::slice::from_raw_parts(wide.as_ptr() as *const u8, wide.len() * 2) };
    let name = name.map(HSTRING::from);
    let r = unsafe {
        match &name {
            Some(n) => RegSetValueExW(k.0, n, None, REG_SZ, Some(bytes)),
            None => RegSetValueExW(k.0, PCWSTR::null(), None, REG_SZ, Some(bytes)),
        }
    };
    r.is_ok()
}

fn get(base: HKEY, path: &str, name: Option<&str>) -> Option<String> {
    let path = HSTRING::from(path);
    let name = name.map(HSTRING::from);
    let name_ptr = name.as_ref().map_or(PCWSTR::null(), |n| PCWSTR(n.as_ptr()));
    let mut size = 0u32;
    unsafe {
        if RegGetValueW(base, &path, name_ptr, RRF_RT_REG_SZ, None, None, Some(&mut size)).is_err() || size < 2 {
            return None;
        }
        let mut buf = vec![0u16; size as usize / 2];
        if RegGetValueW(base, &path, name_ptr, RRF_RT_REG_SZ, None, Some(buf.as_mut_ptr() as *mut _), Some(&mut size)).is_err() {
            return None;
        }
        let end = buf.iter().position(|c| *c == 0).unwrap_or(buf.len());
        Some(String::from_utf16_lossy(&buf[..end]))
    }
}

fn delete(base: HKEY, path: &str) {
    unsafe {
        let _ = RegDeleteTreeW(base, &HSTRING::from(path));
    }
}

/// The file types TVIMP offers to open (the ones Windows users meet; the rest of the library's types too).
fn exts() -> &'static [&'static str] {
    crate::library::AUDIO_EXT
}

fn exe_path() -> String {
    std::env::current_exe().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default()
}

fn exe_name(exe: &str) -> String {
    Path::new(exe).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "TVIMP.exe".into())
}

const CLASSES: &str = r"Software\Classes";
const CAPS: &str = r"Software\TVIMP\Capabilities";

/// Registers TVIMP as a player of every audio type (its own file types, "Open with", the Default apps entry).
/// Windows keeps the choice itself: the user confirms TVIMP in Windows' Default apps page.
fn register_player_in(base: HKEY, exe: &str) -> bool {
    let open = format!("\"{exe}\" \"%1\"");
    let icon = format!("\"{exe}\",0");
    let app = format!(r"{CLASSES}\Applications\{}", exe_name(exe));
    let mut ok = true;
    ok &= set(base, CAPS, Some("ApplicationName"), "TVIMP");
    ok &= set(base, CAPS, Some("ApplicationDescription"), "A music player for your own files.");
    ok &= set(base, CAPS, Some("ApplicationIcon"), &icon);
    ok &= set(base, &format!(r"{app}\shell\open\command"), None, &open);
    ok &= set(base, &app, Some("FriendlyAppName"), "TVIMP");
    for e in exts() {
        let prog = format!("TVIMP.{e}");
        ok &= set(base, &format!(r"{CLASSES}\{prog}"), None, &format!("{} audio", e.to_uppercase()));
        ok &= set(base, &format!(r"{CLASSES}\{prog}\DefaultIcon"), None, &icon);
        ok &= set(base, &format!(r"{CLASSES}\{prog}\shell\open\command"), None, &open);
        ok &= set(base, &format!(r"{CLASSES}\.{e}\OpenWithProgids"), Some(&prog), "");
        ok &= set(base, &format!(r"{app}\SupportedTypes"), Some(&format!(".{e}")), "");
        ok &= set(base, &format!(r"{CAPS}\FileAssociations"), Some(&format!(".{e}")), &prog);
    }
    ok &= set(base, r"Software\RegisteredApplications", Some("TVIMP"), CAPS);
    ok
}

/// "Make default": registers TVIMP, then opens Windows' Default apps page for it (Windows asks the user there).
pub fn make_default() -> bool {
    let ok = register_player_in(HKEY_CURRENT_USER, &exe_path());
    unsafe { SHChangeNotify(SHCNE_ASSOCCHANGED, SHCNF_IDLIST, None, None) };
    let _ = opener::open("ms-settings:defaultapps?registeredAppUser=TVIMP");
    ok
}

/// TVIMP opens FLAC or MP3 files now (the user's choice in Windows).
pub fn is_default_player() -> bool {
    ["flac", "mp3"].iter().any(|e| {
        ["UserChoice", "UserChoiceLatest"].iter().any(|k| {
            let p = format!(r"Software\Microsoft\Windows\CurrentVersion\Explorer\FileExts\.{e}\{k}");
            get(HKEY_CURRENT_USER, &p, Some("ProgId")).is_some_and(|id| id.starts_with("TVIMP.") || id.to_lowercase().contains("tvimp"))
        })
    })
}

fn menu_places() -> Vec<String> {
    let mut v: Vec<String> = exts().iter().map(|e| format!(r"{CLASSES}\SystemFileAssociations\.{e}\shell")).collect();
    v.push(format!(r"{CLASSES}\Directory\shell"));
    v
}

/// Explorer's "Play with TVIMP" and "Add to TVIMP queue" on audio files and folders (on Windows 11 under
/// "Show more options").
fn set_explorer_menu_in(base: HKEY, exe: &str, on: bool) -> bool {
    let icon = format!("\"{exe}\",0");
    let mut ok = true;
    for place in menu_places() {
        for (verb, label, flag) in [("TVIMP.play", "Play with TVIMP", "--play"), ("TVIMP.queue", "Add to TVIMP queue", "--queue")] {
            let k = format!(r"{place}\{verb}");
            if on {
                ok &= set(base, &k, Some("MUIVerb"), label);
                ok &= set(base, &k, Some("Icon"), &icon);
                ok &= set(base, &format!(r"{k}\command"), None, &format!("\"{exe}\" {flag} \"%1\""));
            } else {
                delete(base, &k);
            }
        }
    }
    ok
}

fn explorer_menu_on_in(base: HKEY) -> bool {
    get(base, &format!(r"{CLASSES}\Directory\shell\TVIMP.play\command"), None).is_some()
}

pub fn set_explorer_menu(on: bool) -> bool {
    let ok = set_explorer_menu_in(HKEY_CURRENT_USER, &exe_path(), on);
    unsafe { SHChangeNotify(SHCNE_ASSOCCHANGED, SHCNF_IDLIST, None, None) };
    ok
}

pub fn explorer_menu_on() -> bool {
    explorer_menu_on_in(HKEY_CURRENT_USER)
}

/// The exe a registered command starts (`"C:\...\TVIMP.exe" --play "%1"` -> `C:\...\TVIMP.exe`).
fn command_exe(cmd: &str) -> Option<String> {
    let rest = cmd.trim().strip_prefix('"')?;
    Some(rest[..rest.find('"')?].to_string())
}

/// Whether this exe takes over a registration that names `registered`: the installed TVIMP always does, any other
/// copy only when the registered file is gone (a development copy never takes the installed one's place).
fn should_take_over(registered: &str, exe: &str) -> bool {
    if registered.eq_ignore_ascii_case(exe) {
        return false;
    }
    let installed = std::env::var_os("LOCALAPPDATA")
        .map(|d| Path::new(&d).join("Programs").join("TVIMP"))
        .is_some_and(|d| Path::new(exe).parent().is_some_and(|p| p.to_string_lossy().eq_ignore_ascii_case(&d.to_string_lossy())));
    installed || !Path::new(registered).is_file()
}

/// At start: the Explorer menu and the "Open with" registration follow TVIMP when its exe moved (installed, updated,
/// or the registered copy deleted), so they never point at a file that is gone or at an old copy.
fn refresh_registration_in(base: HKEY, exe: &str) -> bool {
    let mut changed = false;
    if let Some(old) = get(base, &format!(r"{CLASSES}\Directory\shell\TVIMP.play\command"), None).as_deref().and_then(command_exe) {
        if should_take_over(&old, exe) {
            changed |= set_explorer_menu_in(base, exe, true);
        }
    }
    if let Some(old) = get(base, &format!(r"{CLASSES}\TVIMP.flac\shell\open\command"), None).as_deref().and_then(command_exe) {
        if should_take_over(&old, exe) {
            if exe_name(&old) != exe_name(exe) {
                delete(base, &format!(r"{CLASSES}\Applications\{}", exe_name(&old)));
            }
            changed |= register_player_in(base, exe);
        }
    }
    changed
}

pub fn refresh_registration() {
    if refresh_registration_in(HKEY_CURRENT_USER, &exe_path()) {
        unsafe { SHChangeNotify(SHCNE_ASSOCCHANGED, SHCNF_IDLIST, None, None) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::System::Registry::RegLoadAppKeyW;

    /// The registry writes go into a private hive file (RegLoadAppKey), never into the real registry.
    fn private_hive(name: &str) -> (Key, PathBuf) {
        let dir = std::env::temp_dir().join(format!("tvimp-hive-{name}-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let file = dir.join("hive.dat");
        let mut k = HKEY::default();
        let r = unsafe { RegLoadAppKeyW(&HSTRING::from(file.to_string_lossy().as_ref()), &mut k, (KEY_READ | KEY_WRITE).0, 0, None) };
        assert!(r.is_ok(), "RegLoadAppKey: {r:?}");
        (Key(k), dir)
    }

    #[test]
    fn player_and_menu_entries() {
        let (hive, dir) = private_hive("reg");
        let exe = r"C:\Apps\TVIMP\TVIMP.exe";
        assert!(register_player_in(hive.0, exe));
        assert_eq!(get(hive.0, r"Software\Classes\TVIMP.flac\shell\open\command", None).as_deref(), Some("\"C:\\Apps\\TVIMP\\TVIMP.exe\" \"%1\""));
        assert_eq!(get(hive.0, r"Software\TVIMP\Capabilities\FileAssociations", Some(".mp3")).as_deref(), Some("TVIMP.mp3"));
        assert_eq!(get(hive.0, r"Software\RegisteredApplications", Some("TVIMP")).as_deref(), Some(CAPS));
        assert!(!explorer_menu_on_in(hive.0));
        assert!(set_explorer_menu_in(hive.0, exe, true));
        assert!(explorer_menu_on_in(hive.0));
        assert_eq!(
            get(hive.0, r"Software\Classes\SystemFileAssociations\.flac\shell\TVIMP.queue\command", None).as_deref(),
            Some("\"C:\\Apps\\TVIMP\\TVIMP.exe\" --queue \"%1\"")
        );
        assert!(set_explorer_menu_in(hive.0, exe, false));
        assert!(!explorer_menu_on_in(hive.0));
        assert!(get(hive.0, r"Software\Classes\SystemFileAssociations\.flac\shell\TVIMP.play", Some("MUIVerb")).is_none());
        drop(hive);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn registration_follows_a_moved_exe() {
        let (hive, dir) = private_hive("move");
        let gone = r"C:\nowhere\old\TVIMP-dev.exe";
        assert!(register_player_in(hive.0, gone));
        assert!(set_explorer_menu_in(hive.0, gone, true));
        let exe = std::env::current_exe().unwrap().to_string_lossy().into_owned();
        assert!(refresh_registration_in(hive.0, &exe));
        let menu = get(hive.0, r"Software\Classes\Directory\shell\TVIMP.play\command", None).unwrap();
        assert_eq!(command_exe(&menu).as_deref(), Some(exe.as_str()));
        let open = get(hive.0, r"Software\Classes\TVIMP.flac\shell\open\command", None).unwrap();
        assert_eq!(command_exe(&open).as_deref(), Some(exe.as_str()));
        assert!(get(hive.0, r"Software\Classes\Applications\TVIMP-dev.exe", Some("FriendlyAppName")).is_none());
        // already right: nothing to do
        assert!(!refresh_registration_in(hive.0, &exe));
        drop(hive);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn args_and_messages() {
        let tmp = std::env::temp_dir();
        let t = tmp.to_string_lossy().into_owned();
        let r = request_from_args(&["TVIMP.exe".into(), "--queue".into(), t.clone(), r"C:\does\not\exist.flac".into()]).unwrap();
        assert!(r.queue);
        assert_eq!(r.paths, vec![tmp.clone()]);
        assert!(request_from_args(&["TVIMP.exe".into()]).is_none());
        let (kind, paths) = decode(&encode(Some(&r))).unwrap();
        assert_eq!(kind, "queue");
        assert_eq!(paths, vec![tmp]);
        assert_eq!(decode(&encode(None)).unwrap().0, "show");
    }
}
