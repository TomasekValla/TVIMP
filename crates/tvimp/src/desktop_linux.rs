//! TVIMP on the Linux desktop: one TVIMP at a time (a socket in the user's runtime folder hands files over), the tray
//! icon (StatusNotifierItem over D-Bus: KDE, and GNOME with its AppIndicator extension), and the user's own entries
//! for the app menu, the default player and Dolphin's menu. Nothing outside the home folder, no root.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use zbus::blocking::{connection, Connection};
use zbus::object_server::SignalEmitter;
use zbus::zvariant::{ObjectPath, OwnedValue, Structure, Value};

use crate::handover::{decode, encode, quit, received, show_window, tag, with_player, Request};

// ---- one TVIMP at a time ----

static LISTENER: Mutex<Option<UnixListener>> = Mutex::new(None);

fn runtime_dir() -> PathBuf {
    std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from).filter(|p| p.is_dir()).unwrap_or_else(crate::paths::cache_dir)
}

/// Another TVIMP with the same settings already runs: it gets the files (or is brought up) and this one ends
/// (returns true). Otherwise this TVIMP becomes the one (the lock stays held until it exits, also after a crash).
pub fn hand_off(req: Option<&Request>) -> bool {
    static LOCK: OnceLock<std::fs::File> = OnceLock::new();
    let base = runtime_dir().join(format!("tvimp-{}", tag()));
    let socket = base.with_extension("sock");
    let Ok(lock) = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(base.with_extension("lock")) else { return false };
    if lock.try_lock().is_ok() {
        let _ = LOCK.set(lock);
        // left over from a TVIMP that did not end cleanly
        let _ = std::fs::remove_file(&socket);
        if let (Ok(l), Ok(mut slot)) = (UnixListener::bind(&socket), LISTENER.lock()) {
            *slot = Some(l);
        }
        return false;
    }
    // the running TVIMP may still be starting: its socket comes a moment after the lock
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        if let Ok(mut s) = UnixStream::connect(&socket) {
            return s.write_all(&encode(req)).is_ok();
        }
        if Instant::now() > deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Listens to other TVIMPs and shows the tray icon when it is wanted. Call once the UI exists.
pub fn start(tray: bool) {
    if let Some(l) = LISTENER.lock().ok().and_then(|mut s| s.take()) {
        let _ = std::thread::Builder::new().name("desktop".into()).spawn(move || {
            for mut s in l.incoming().flatten() {
                let mut bytes = Vec::new();
                let _ = s.set_read_timeout(Some(Duration::from_secs(5)));
                let _ = Read::by_ref(&mut s).take(16 << 20).read_to_end(&mut bytes);
                if let Some((kind, paths)) = decode(&bytes) {
                    let _ = slint::invoke_from_event_loop(move || received(&kind, paths));
                }
            }
        });
    }
    if tray {
        set_tray(true);
    }
}

// ---- the tray icon ----

static TRAY_WANT: AtomicBool = AtomicBool::new(false);
/// A panel shows the icon now.
static TRAY_SHOWN: AtomicBool = AtomicBool::new(false);
static PLAYING: AtomicBool = AtomicBool::new(false);
static TIP: Mutex<String> = Mutex::new(String::new());
static REVISION: AtomicU32 = AtomicU32::new(1);
static CONN: Mutex<Option<Connection>> = Mutex::new(None);

const ITEM: &str = "/StatusNotifierItem";
const MENU: &str = "/MenuBar";

type Pixmap = (i32, i32, Vec<u8>);

/// The icon as the spec wants it: ARGB, big endian.
fn pixmap() -> Vec<Pixmap> {
    static P: OnceLock<Vec<Pixmap>> = OnceLock::new();
    P.get_or_init(|| {
        [include_bytes!("../../../assets/app-32.png").as_slice(), include_bytes!("../../../assets/app-64.png")]
            .iter()
            .filter_map(|b| image::load_from_memory(b).ok())
            .map(|i| {
                let i = i.to_rgba8();
                let argb = i.pixels().flat_map(|p| [p[3], p[0], p[1], p[2]]).collect();
                (i.width() as i32, i.height() as i32, argb)
            })
            .collect()
    })
    .clone()
}

fn on_ui(f: impl FnOnce() + Send + 'static) {
    let _ = slint::invoke_from_event_loop(f);
}

struct Item;

#[zbus::interface(name = "org.kde.StatusNotifierItem")]
impl Item {
    #[zbus(property)]
    fn category(&self) -> &str {
        "ApplicationStatus"
    }
    #[zbus(property)]
    fn id(&self) -> &str {
        "tvimp"
    }
    #[zbus(property)]
    fn title(&self) -> &str {
        "TVIMP"
    }
    #[zbus(property)]
    fn status(&self) -> &str {
        "Active"
    }
    #[zbus(property)]
    fn window_id(&self) -> i32 {
        0
    }
    #[zbus(property)]
    fn icon_name(&self) -> &str {
        ""
    }
    #[zbus(property)]
    fn icon_pixmap(&self) -> Vec<Pixmap> {
        pixmap()
    }
    #[zbus(property)]
    fn tool_tip(&self) -> (String, Vec<Pixmap>, String, String) {
        (String::new(), Vec::new(), "TVIMP".into(), TIP.lock().map(|t| t.clone()).unwrap_or_default())
    }
    #[zbus(property)]
    fn item_is_menu(&self) -> bool {
        false
    }
    #[zbus(property)]
    fn menu(&self) -> ObjectPath<'_> {
        ObjectPath::from_static_str_unchecked(MENU)
    }
    fn activate(&self, _x: i32, _y: i32) {
        on_ui(show_window);
    }
    /// The middle button.
    fn secondary_activate(&self, _x: i32, _y: i32) {
        on_ui(|| with_player(|p| p.toggle()));
    }
    fn context_menu(&self, _x: i32, _y: i32) {}
    fn scroll(&self, _delta: i32, _orientation: &str) {}
    #[zbus(signal)]
    async fn new_tool_tip(e: &SignalEmitter<'_>) -> zbus::Result<()>;
}

struct Menu;

type Props = HashMap<String, OwnedValue>;

fn own(v: impl Into<Value<'static>>) -> Option<OwnedValue> {
    OwnedValue::try_from(v.into()).ok()
}

/// id -> what it says (an empty text: a separator)
fn entries() -> Vec<(i32, &'static str)> {
    vec![(1, if PLAYING.load(Ordering::Acquire) { "Pause" } else { "Play" }), (2, "Next"), (3, "Previous"), (6, ""), (4, "Open TVIMP"), (5, "Quit")]
}

fn props(id: i32) -> Props {
    let mut m = Props::new();
    let mut put = |k: &str, v: Option<OwnedValue>| {
        if let Some(v) = v {
            m.insert(k.into(), v);
        }
    };
    match entries().into_iter().find(|e| e.0 == id) {
        Some((_, "")) => put("type", own("separator")),
        Some((_, t)) => put("label", own(t)),
        None => put("children-display", own("submenu")),
    }
    m
}

fn chosen(id: i32) {
    on_ui(move || match id {
        1 => with_player(|p| p.toggle()),
        2 => with_player(|p| p.next(true)),
        3 => with_player(|p| p.prev()),
        4 => show_window(),
        5 => quit(),
        _ => {}
    });
}

#[zbus::interface(name = "com.canonical.dbusmenu")]
impl Menu {
    #[zbus(property)]
    fn version(&self) -> u32 {
        3
    }
    #[zbus(property)]
    fn status(&self) -> &str {
        "normal"
    }
    #[zbus(property)]
    fn text_direction(&self) -> &str {
        "ltr"
    }
    #[zbus(property)]
    fn icon_theme_path(&self) -> Vec<String> {
        Vec::new()
    }
    fn get_layout(&self, parent: i32, _depth: i32, _names: Vec<String>) -> (u32, (i32, Props, Vec<OwnedValue>)) {
        let children = if parent == 0 {
            entries().iter().filter_map(|(id, _)| own(Structure::from((*id, props(*id), Vec::<Value<'static>>::new())))).collect()
        } else {
            Vec::new()
        };
        (REVISION.load(Ordering::Acquire), (parent, props(parent), children))
    }
    fn get_group_properties(&self, ids: Vec<i32>, _names: Vec<String>) -> Vec<(i32, Props)> {
        let ids = if ids.is_empty() { entries().iter().map(|e| e.0).collect() } else { ids };
        ids.into_iter().map(|i| (i, props(i))).collect()
    }
    fn get_property(&self, id: i32, name: &str) -> zbus::fdo::Result<OwnedValue> {
        props(id).remove(name).ok_or_else(|| zbus::fdo::Error::InvalidArgs(name.into()))
    }
    fn event(&self, id: i32, event_id: &str, _data: Value<'_>, _time: u32) {
        if event_id == "clicked" {
            chosen(id);
        }
    }
    fn event_group(&self, events: Vec<(i32, String, OwnedValue, u32)>) -> Vec<i32> {
        for (id, e, _, _) in events {
            if e == "clicked" {
                chosen(id);
            }
        }
        Vec::new()
    }
    fn about_to_show(&self, _id: i32) -> bool {
        false
    }
    fn about_to_show_group(&self, _ids: Vec<i32>) -> (Vec<i32>, Vec<i32>) {
        (Vec::new(), Vec::new())
    }
    #[zbus(signal)]
    async fn layout_updated(e: &SignalEmitter<'_>, revision: u32, parent: i32) -> zbus::Result<()>;
}

fn register(c: &Connection) -> bool {
    let Some(name) = c.unique_name() else { return false };
    c.call_method(Some("org.kde.StatusNotifierWatcher"), "/StatusNotifierWatcher", Some("org.kde.StatusNotifierWatcher"), "RegisterStatusNotifierItem", &(name.as_str(),))
        .is_ok()
}

/// The icon lives as long as its D-Bus connection. A panel that restarts gets it again.
fn tray_thread() {
    let conn = connection::Builder::session().and_then(|b| b.serve_at(ITEM, Item)).and_then(|b| b.serve_at(MENU, Menu)).and_then(|b| b.build());
    let Ok(conn) = conn else { return };
    if let Ok(mut c) = CONN.lock() {
        *c = Some(conn.clone());
    }
    let Ok(dbus) = zbus::blocking::fdo::DBusProxy::new(&conn) else { return };
    let changes = dbus.receive_name_owner_changed_with_args(&[(0, "org.kde.StatusNotifierWatcher")]);
    TRAY_SHOWN.store(register(&conn), Ordering::Release);
    let Ok(changes) = changes else { return };
    for c in changes {
        if !TRAY_WANT.load(Ordering::Acquire) {
            return;
        }
        let there = c.args().is_ok_and(|a| a.new_owner().is_some());
        TRAY_SHOWN.store(there && register(&conn), Ordering::Release);
    }
}

/// The "Close to the tray" switch: the icon shows while it is on.
pub fn set_tray(on: bool) {
    if TRAY_WANT.swap(on, Ordering::AcqRel) == on {
        return;
    }
    if on {
        let _ = std::thread::Builder::new().name("tray".into()).spawn(tray_thread);
    } else {
        TRAY_SHOWN.store(false, Ordering::Release);
        if let Some(c) = CONN.lock().ok().and_then(|mut c| c.take()) {
            let _ = c.close();
        }
    }
}

/// Is there a tray to close into? (GNOME has none without an extension: the window must not vanish for good.)
pub fn tray_works() -> bool {
    TRAY_SHOWN.load(Ordering::Acquire)
}

/// Playback changed: the tray menu's Play / Pause and the tooltip follow.
pub fn now_playing(text: Option<String>, playing: bool) {
    let flipped = PLAYING.swap(playing, Ordering::AcqRel) != playing;
    let renamed = text.is_some_and(|t| {
        let Ok(mut tip) = TIP.lock() else { return false };
        let new = *tip != t;
        *tip = t;
        new
    });
    if !(flipped || renamed) || !tray_works() {
        return;
    }
    let Some(c) = CONN.lock().ok().and_then(|c| c.clone()) else { return };
    // off the UI thread: the bus may be slow
    std::thread::spawn(move || {
        if renamed {
            if let Ok(e) = SignalEmitter::new(c.inner(), ITEM) {
                let _ = zbus::block_on(Item::new_tool_tip(&e));
            }
        }
        if flipped {
            let r = REVISION.fetch_add(1, Ordering::AcqRel) + 1;
            if let Ok(e) = SignalEmitter::new(c.inner(), MENU) {
                let _ = zbus::block_on(Menu::layout_updated(&e, r, 0));
            }
        }
    });
}

pub fn shutdown() {
    let _ = std::fs::remove_file(runtime_dir().join(format!("tvimp-{}.sock", tag())));
}

// ---- the app menu, the default player, Dolphin's menu ----

const DESKTOP: &str = "tvimp.desktop";
const MIME: [&str; 22] = [
    "audio/flac", "audio/x-flac", "audio/mpeg", "audio/mp3", "audio/mp4", "audio/x-m4a", "audio/aac", "audio/ogg", "audio/x-vorbis+ogg", "audio/x-opus+ogg", "audio/opus",
    "audio/wav", "audio/x-wav", "audio/vnd.wave", "audio/aiff", "audio/x-aiff", "audio/x-ape", "audio/x-wavpack", "audio/x-ms-wma", "audio/x-matroska", "audio/x-mpegurl", "audio/mpegurl",
];

fn data_home() -> PathBuf {
    std::env::var_os("XDG_DATA_HOME").map(PathBuf::from).filter(|p| p.is_absolute()).unwrap_or_else(|| home().join(".local/share"))
}

fn home() -> PathBuf {
    std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| "/".into())
}

/// A path as an Exec value: quoted, with the characters the desktop entry format reserves escaped.
fn exec_path(p: &Path) -> String {
    let mut out = String::from("\"");
    for c in p.to_string_lossy().chars() {
        match c {
            '"' | '`' | '$' => {
                out.push_str("\\\\");
                out.push(c);
            }
            '\\' => out.push_str("\\\\\\\\"),
            '%' => out.push_str("%%"),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn desktop_entry(exe: &Path) -> String {
    let exe = exec_path(exe);
    format!(
        "[Desktop Entry]\nType=Application\nName=TVIMP\nGenericName=Music Player\nComment=Local music player with a quality-aware library\nExec={exe} %F\nIcon=tvimp\nTerminal=false\nCategories=AudioVideo;Audio;Player;\nMimeType={};inode/directory;\nStartupWMClass=tvimp\nStartupNotify=true\nActions=queue;\n\n[Desktop Action queue]\nName=Add to the queue\nExec={exe} --queue %F\n",
        MIME.join(";")
    )
}

fn write(path: &Path, text: &[u8], exec: bool) -> bool {
    let Some(dir) = path.parent() else { return false };
    if std::fs::create_dir_all(dir).is_err() || crate::paths::write_atomic(path, text).is_err() {
        return false;
    }
    !exec || std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).is_ok()
}

/// The app menu entry and the icon for this user (Wayland windows take their icon from it too).
fn install_entry() -> bool {
    let Ok(exe) = std::env::current_exe() else { return false };
    let icons = data_home().join("icons/hicolor");
    for (size, png) in [(64, include_bytes!("../../../assets/app-64.png").as_slice()), (128, include_bytes!("../../../assets/app-128.png")), (256, include_bytes!("../../../assets/app-256.png"))] {
        write(&icons.join(format!("{size}x{size}/apps/tvimp.png")), png, false);
    }
    let ok = write(&data_home().join("applications").join(DESKTOP), desktop_entry(&exe).as_bytes(), false);
    let mut c = std::process::Command::new("update-desktop-database");
    let _ = c.arg(data_home().join("applications")).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).status();
    ok
}

/// `TVIMP --install-desktop`: the app menu entry (the install script calls it).
pub fn install_desktop() -> bool {
    let ok = install_entry();
    if explorer_menu_on() {
        set_explorer_menu(true);
    }
    ok
}

/// "Make default": the entry, then the desktop's own list of defaults.
pub fn make_default() -> bool {
    install_entry() && std::process::Command::new("xdg-mime").args(["default", DESKTOP]).args(MIME).status().is_ok_and(|s| s.success())
}

pub fn is_default_player() -> bool {
    std::process::Command::new("xdg-mime")
        .args(["query", "default", "audio/flac"])
        .output()
        .is_ok_and(|o| String::from_utf8_lossy(&o.stdout).trim() == DESKTOP)
}

fn service_menu() -> PathBuf {
    data_home().join("kio/servicemenus").join(DESKTOP)
}

/// Dolphin's menu: "Play with TVIMP" and "Add to TVIMP queue".
pub fn set_explorer_menu(on: bool) -> bool {
    let path = service_menu();
    if !on {
        return !path.exists() || std::fs::remove_file(&path).is_ok();
    }
    let Ok(exe) = std::env::current_exe() else { return false };
    let exe = exec_path(&exe);
    let text = format!(
        "[Desktop Entry]\nType=Service\nMimeType={};inode/directory;\nActions=play;queue;\nX-KDE-Priority=TopLevel\n\n[Desktop Action play]\nName=Play with TVIMP\nIcon=tvimp\nExec={exe} --play %F\n\n[Desktop Action queue]\nName=Add to TVIMP queue\nIcon=tvimp\nExec={exe} --queue %F\n",
        MIME.join(";")
    );
    // Plasma runs only service menus that are marked executable
    write(&path, text.as_bytes(), true)
}

pub fn explorer_menu_on() -> bool {
    service_menu().is_file()
}

/// An entry that points to a TVIMP that is gone follows this one (moved or renamed).
pub fn refresh_registration() {
    let path = data_home().join("applications").join(DESKTOP);
    let Ok(text) = std::fs::read_to_string(&path) else { return };
    let old = text.lines().find_map(|l| l.strip_prefix("Exec=\"")).and_then(|l| l.split('"').next()).unwrap_or("");
    if !old.is_empty() && !Path::new(old).is_file() {
        install_desktop();
    }
}

// ---- the trash ----

/// Moves a file to the trash as the freedesktop.org specification says, so every file manager can restore it.
pub fn trash(path: &Path) -> Result<(), String> {
    use std::os::unix::fs::MetadataExt;
    let path = std::path::absolute(path).map_err(|e| e.to_string())?;
    let dev = std::fs::symlink_metadata(&path).map_err(|e| e.to_string())?.dev();
    let own = data_home().join("Trash");
    let _ = std::fs::create_dir_all(&own);
    let me = std::fs::metadata(&own).map_err(|e| e.to_string())?;
    if me.dev() == dev {
        return trash_into(&own, &path, &path);
    }
    // another drive: its own trash folder at the top of it
    let mut top = path.parent().unwrap_or(Path::new("/"));
    while let Some(up) = top.parent() {
        if std::fs::metadata(up).map(|m| m.dev()).ok() != Some(dev) {
            break;
        }
        top = up;
    }
    let dir = top.join(format!(".Trash-{}", me.uid()));
    let shown = path.strip_prefix(top).unwrap_or(&path);
    trash_into(&dir, &path, shown)
}

fn trash_into(dir: &Path, path: &Path, shown: &Path) -> Result<(), String> {
    use std::os::unix::ffi::OsStrExt;
    let (files, info) = (dir.join("files"), dir.join("info"));
    for d in [&files, &info] {
        std::fs::create_dir_all(d).map_err(|e| format!("no trash on this drive: {e}"))?;
    }
    let name = path.file_name().ok_or("not a file")?.to_string_lossy().into_owned();
    let mut encoded = String::new();
    for b in shown.as_os_str().as_bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'/' | b'-' | b'_' | b'.' | b'~' => encoded.push(*b as char),
            b => encoded.push_str(&format!("%{b:02X}")),
        }
    }
    let text = format!("[Trash Info]\nPath={encoded}\nDeletionDate={}\n", crate::sys::local_stamp());
    for n in 1..10_000 {
        let as_name = if n == 1 { name.clone() } else { format!("{n} {name}") };
        // the info file first and only when it is new: that reserves the name
        let info_file = info.join(format!("{as_name}.trashinfo"));
        match std::fs::OpenOptions::new().write(true).create_new(true).open(&info_file) {
            Ok(mut f) => {
                let moved = f.write_all(text.as_bytes()).and_then(|()| std::fs::rename(path, files.join(&as_name)));
                return moved.map_err(|e| {
                    let _ = std::fs::remove_file(&info_file);
                    e.to_string()
                });
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e.to_string()),
        }
    }
    Err("the trash is full of files with this name".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trash_keeps_what_restores_it() {
        let dir = std::env::temp_dir().join(format!("tvimp-trash-{}", std::process::id()));
        let song = dir.join("50 % \u{010d}aj.flac");
        for n in 0..2 {
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(&song, format!("{n}")).unwrap();
            trash_into(&dir.join("Trash"), &song, &song).unwrap();
            assert!(!song.exists());
        }
        let read = |p: &str| std::fs::read_to_string(dir.join("Trash").join(p)).unwrap();
        assert_eq!(read("files/50 % \u{010d}aj.flac"), "0");
        assert_eq!(read("files/2 50 % \u{010d}aj.flac"), "1");
        let info = read("info/50 % \u{010d}aj.flac.trashinfo");
        assert!(info.contains("50%20%25%20%C4%8Daj.flac"), "{info}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn exec_lines_survive_odd_folders() {
        assert_eq!(exec_path(Path::new("/opt/my apps/TVIMP")), "\"/opt/my apps/TVIMP\"");
        assert_eq!(exec_path(Path::new("/a%b/$x")), "\"/a%%b/\\\\$x\"");
    }
}
