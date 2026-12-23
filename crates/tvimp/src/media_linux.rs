//! MPRIS: the media keys, headphone buttons, the panel's player widget, the lock screen and `playerctl` control TVIMP
//! and show its track with the cover. The counterpart of `media.rs` (Windows) with the same functions; it runs on its
//! own thread, the buttons come back to the UI thread through the event loop.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;

use zbus::blocking::connection;
use zbus::object_server::SignalEmitter;
use zbus::zvariant::{ObjectPath, Value};

use crate::handover::{quit, show_window, with_player};
use crate::MainWindow;

enum Msg {
    Track { title: String, artist: String, album: String, cover: Option<PathBuf>, duration: f64 },
    State { playing: bool, pos: f64, duration: f64 },
    Volume(f64),
}

static TX: OnceLock<Mutex<Sender<Msg>>> = OnceLock::new();

const PATH: &str = "/org/mpris/MediaPlayer2";

fn send(m: Msg) {
    if let Some(tx) = TX.get() {
        if let Ok(tx) = tx.lock() {
            let _ = tx.send(m);
        }
    }
}

/// The real window exists (there is no handle to pass on here).
pub fn window_handle(ui: &MainWindow) -> Option<isize> {
    use slint::winit_030::WinitWindowAccessor;
    use slint::ComponentHandle;
    ui.window().with_winit_window(|_| 0)
}

pub fn start(_window: isize) {
    let (tx, rx) = mpsc::channel();
    if TX.set(Mutex::new(tx)).is_err() {
        return;
    }
    if let Some(v) = crate::ui::app().and_then(|a| a.try_borrow().ok().map(|a| a.cfg.volume)) {
        volume(v);
    }
    let _ = std::thread::Builder::new().name("media-controls".into()).spawn(move || {
        if let Err(e) = run(rx) {
            eprintln!("media controls: {e}");
        }
    });
}

/// A new track plays (its cover thumbnail, when there is one).
pub fn track(title: String, artist: String, album: String, cover: Option<PathBuf>, duration: f64) {
    send(Msg::Track { title, artist, album, cover, duration });
}

/// Every player tick: play / pause and the position.
pub fn state(playing: bool, pos: f64, duration: f64) {
    send(Msg::State { playing, pos, duration });
}

/// The volume slider moved (paused or with nothing playing too, when no tick comes).
pub fn volume(v: f64) {
    send(Msg::Volume(v));
}

#[derive(Default)]
struct Now {
    any: bool,
    playing: bool,
    title: String,
    artist: String,
    album: String,
    cover: String,
    duration: f64,
    pos: f64,
    volume: f64,
    at: Option<Instant>,
    /// Counts the tracks: every one needs its own id.
    n: u32,
}

impl Now {
    fn position(&self) -> f64 {
        let run = if self.playing { self.at.map_or(0.0, |t| t.elapsed().as_secs_f64()) } else { 0.0 };
        (self.pos + run).clamp(0.0, if self.duration > 0.0 { self.duration } else { f64::MAX })
    }

    fn track_id(&self) -> ObjectPath<'static> {
        ObjectPath::try_from(format!("/cz/tomasekvalla/tvimp/track/{}", self.n)).unwrap_or(ObjectPath::from_static_str_unchecked("/"))
    }
}

type Shared = Arc<Mutex<Now>>;

fn micros(secs: f64) -> i64 {
    (secs * 1e6) as i64
}

fn player(f: impl FnOnce(&mut crate::player::Playback) + Send + 'static) {
    let _ = slint::invoke_from_event_loop(move || with_player(f));
}

struct Root;

#[zbus::interface(name = "org.mpris.MediaPlayer2")]
impl Root {
    fn raise(&self) {
        let _ = slint::invoke_from_event_loop(show_window);
    }
    fn quit(&self) {
        let _ = slint::invoke_from_event_loop(quit);
    }
    #[zbus(property)]
    fn can_quit(&self) -> bool {
        true
    }
    #[zbus(property)]
    fn can_raise(&self) -> bool {
        true
    }
    #[zbus(property)]
    fn has_track_list(&self) -> bool {
        false
    }
    #[zbus(property)]
    fn identity(&self) -> &str {
        "TVIMP"
    }
    #[zbus(property)]
    fn desktop_entry(&self) -> &str {
        "tvimp"
    }
    #[zbus(property)]
    fn supported_uri_schemes(&self) -> Vec<String> {
        vec!["file".into()]
    }
    #[zbus(property)]
    fn supported_mime_types(&self) -> Vec<String> {
        ["audio/flac", "audio/mpeg", "audio/mp4", "audio/ogg", "audio/wav"].map(String::from).to_vec()
    }
}

struct Controls(Shared);

impl Controls {
    fn now<R>(&self, f: impl FnOnce(&Now) -> R) -> R {
        f(&self.0.lock().unwrap_or_else(|e| e.into_inner()))
    }
}

#[zbus::interface(name = "org.mpris.MediaPlayer2.Player")]
impl Controls {
    fn next(&self) {
        player(|p| p.next(true));
    }
    fn previous(&self) {
        player(|p| p.prev());
    }
    fn play_pause(&self) {
        player(|p| p.toggle());
    }
    fn play(&self) {
        player(|p| {
            if !p.is_playing() {
                p.toggle();
            }
        });
    }
    fn pause(&self) {
        player(|p| {
            if p.is_playing() {
                p.toggle();
            }
        });
    }
    fn stop(&self) {
        self.pause();
    }
    fn seek(&self, offset: i64) {
        let to = self.now(Now::position) + offset as f64 / 1e6;
        let end = self.now(|n| n.duration);
        // past the end means the next track (the specification)
        player(move |p| if end > 0.0 && to > end { p.next(true) } else { p.seek_secs(to.max(0.0)) });
    }
    fn set_position(&self, track: ObjectPath<'_>, position: i64) {
        // a position for a track that is already over is ignored
        if position >= 0 && self.now(|n| n.track_id() == track && micros(n.duration) >= position) {
            player(move |p| p.seek_secs(position as f64 / 1e6));
        }
    }
    fn open_uri(&self, uri: &str) {
        let Some(path) = uri.strip_prefix("file://") else { return };
        let mut bytes = Vec::new();
        let mut it = path.bytes();
        while let Some(b) = it.next() {
            if b == b'%' {
                let hex = [it.next().unwrap_or(b'0'), it.next().unwrap_or(b'0')];
                bytes.push(std::str::from_utf8(&hex).ok().and_then(|h| u8::from_str_radix(h, 16).ok()).unwrap_or(b'?'));
            } else {
                bytes.push(b);
            }
        }
        use std::os::unix::ffi::OsStringExt;
        let p = PathBuf::from(std::ffi::OsString::from_vec(bytes));
        let _ = slint::invoke_from_event_loop(move || crate::handover::received("play", vec![p]));
    }
    #[zbus(signal)]
    async fn seeked(e: &SignalEmitter<'_>, position: i64) -> zbus::Result<()>;

    #[zbus(property)]
    fn playback_status(&self) -> &str {
        self.now(|n| if !n.any { "Stopped" } else if n.playing { "Playing" } else { "Paused" })
    }
    #[zbus(property)]
    fn metadata(&self) -> HashMap<String, Value<'static>> {
        self.now(|n| {
            let mut m: HashMap<String, Value<'static>> = HashMap::new();
            if !n.any {
                return m;
            }
            m.insert("mpris:trackid".into(), n.track_id().into());
            m.insert("xesam:title".into(), n.title.clone().into());
            if n.duration > 0.0 {
                m.insert("mpris:length".into(), micros(n.duration).into());
            }
            if !n.artist.is_empty() {
                m.insert("xesam:artist".into(), vec![n.artist.clone()].into());
            }
            if !n.album.is_empty() {
                m.insert("xesam:album".into(), n.album.clone().into());
            }
            if !n.cover.is_empty() {
                m.insert("mpris:artUrl".into(), n.cover.clone().into());
            }
            m
        })
    }
    #[zbus(property(emits_changed_signal = "false"))]
    fn position(&self) -> i64 {
        micros(self.now(Now::position))
    }
    #[zbus(property)]
    fn rate(&self) -> f64 {
        1.0
    }
    #[zbus(property)]
    fn minimum_rate(&self) -> f64 {
        1.0
    }
    #[zbus(property)]
    fn maximum_rate(&self) -> f64 {
        1.0
    }
    #[zbus(property)]
    fn volume(&self) -> f64 {
        self.now(|n| n.volume)
    }
    #[zbus(property)]
    fn set_volume(&self, v: f64) {
        if v.is_finite() {
            let v = v.clamp(0.0, 1.0);
            self.0.lock().unwrap_or_else(|e| e.into_inner()).volume = v;
            player(move |p| p.set_volume(v));
        }
    }
    #[zbus(property)]
    fn can_go_next(&self) -> bool {
        true
    }
    #[zbus(property)]
    fn can_go_previous(&self) -> bool {
        true
    }
    #[zbus(property)]
    fn can_play(&self) -> bool {
        true
    }
    #[zbus(property)]
    fn can_pause(&self) -> bool {
        true
    }
    #[zbus(property)]
    fn can_seek(&self) -> bool {
        true
    }
    #[zbus(property)]
    fn can_control(&self) -> bool {
        true
    }
}

fn file_url(p: &std::path::Path) -> String {
    use std::os::unix::ffi::OsStrExt;
    let mut s = String::from("file://");
    for b in p.as_os_str().as_bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'/' | b'-' | b'_' | b'.' | b'~' => s.push(*b as char),
            b => s.push_str(&format!("%{b:02X}")),
        }
    }
    s
}

fn run(rx: Receiver<Msg>) -> zbus::Result<()> {
    let now: Shared = Arc::default();
    let conn = connection::Builder::session()?.serve_at(PATH, Root)?.serve_at(PATH, Controls(now.clone()))?.build()?;
    // a test copy beside the real one gets a name of its own
    if conn.request_name("org.mpris.MediaPlayer2.tvimp").is_err() {
        conn.request_name(format!("org.mpris.MediaPlayer2.tvimp.instance{}", std::process::id()))?;
    }
    let iface = conn.object_server().interface::<_, Controls>(PATH)?;
    for m in rx {
        let (mut status, mut jumped, mut louder) = (false, None, false);
        let meta;
        {
            let mut n = now.lock().unwrap_or_else(|e| e.into_inner());
            match m {
                Msg::Track { title, artist, album, cover, duration } => {
                    let same = n.any && n.title == title && n.artist == artist;
                    if !same {
                        n.n += 1;
                        (n.pos, n.at) = (0.0, Some(Instant::now()));
                    }
                    (n.any, n.title, n.artist, n.album) = (true, title, artist, album);
                    n.cover = cover.filter(|c| c.is_file()).map(|c| file_url(&c)).unwrap_or_default();
                    n.duration = duration;
                    meta = true;
                }
                Msg::Volume(v) => {
                    louder = (n.volume - v).abs() > 0.001;
                    n.volume = v;
                    meta = false;
                }
                Msg::State { playing, pos, duration } => {
                    if n.any && (n.position() - pos).abs() > 1.5 {
                        jumped = Some(micros(pos));
                    }
                    status = n.playing != playing;
                    meta = duration > 0.0 && (n.duration - duration).abs() > 0.5;
                    if duration > 0.0 {
                        n.duration = duration;
                    }
                    (n.playing, n.pos, n.at) = (playing, pos, Some(Instant::now()));
                }
            }
        }
        let e = iface.signal_emitter();
        zbus::block_on(async {
            let i = iface.get();
            if meta {
                let _ = i.metadata_changed(e).await;
            }
            if status || meta {
                let _ = i.playback_status_changed(e).await;
            }
            if louder {
                let _ = i.volume_changed(e).await;
            }
            if let Some(p) = jumped {
                let _ = Controls::seeked(e, p).await;
            }
        });
    }
    Ok(())
}
