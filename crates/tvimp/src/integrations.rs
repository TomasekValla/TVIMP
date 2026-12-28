//! Things outside the window that follow the playing track: Discord Rich Presence ("Listening to TVIMP") and
//! Last.fm (now playing + scrobbles).
//!
//! Discord: its local IPC pipe (`discord-ipc-N`), frames of op + length + JSON, no crate. Needs the Application ID
//! of a Discord application named TVIMP (the name is what Discord shows).
//! Last.fm: the web API over HTTPS through `curl` (part of Windows 10 and later), signed with the user's API key and
//! secret; the session comes from the browser approval flow. Scrobbles that fail wait in `scrobbles.json` (cache)
//! and go out with the next one that works.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::library::Track;

fn now_secs() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)
}

/// The track now: what Discord and Last.fm get.
#[derive(Clone, Default)]
struct Now {
    title: String,
    artist: String,
    album: String,
    duration: f64,
    /// When it started playing (unix seconds; the scrobble timestamp).
    started: i64,
    playing: bool,
    pos: f64,
    /// "FLAC · 24 bit · 96 kHz · 1 509 kbps"
    quality: String,
    /// The cover as a picture on the internet (Discord shows only those), once found.
    cover_url: Option<String>,
}

thread_local! {
    static NOW: RefCell<Option<Now>> = const { RefCell::new(None) };
}

fn cfg<R>(f: impl FnOnce(&crate::config::Config) -> R) -> Option<R> {
    crate::ui::app().and_then(|a| a.try_borrow().ok().map(|a| f(&a.cfg)))
}

/// The system's media overlay shows this track (again, when its tags or cover changed while it plays).
pub fn show_media(track: &Track) {
    crate::media::track(
        track.display_title(),
        track.display_artist(),
        track.album.clone().unwrap_or_default(),
        track.cover.as_deref().map(crate::library::cover::thumb_path),
        track.duration.unwrap_or(0.0),
    );
}

pub fn track_changed(_t: usize, track: &Track) {
    let b = track.badges();
    let quality = [b.codec.0, b.bits.0, b.rate.0, b.kbps.0].into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join(" \u{00b7} ");
    let n = Now {
        title: track.display_title(),
        artist: track.display_artist(),
        album: track.album.clone().unwrap_or_default(),
        duration: track.duration.unwrap_or(0.0),
        started: now_secs(),
        playing: true,
        pos: 0.0,
        quality,
        cover_url: None,
    };
    NOW.with(|c| *c.borrow_mut() = Some(n.clone()));
    show_media(track);
    crate::desktop::now_playing(Some(if n.artist.is_empty() { n.title.clone() } else { format!("{} - {}", n.title, n.artist) }), true);
    discord_show(Some(&n));
    discord_cover(&n);
    if let Some(lf) = lastfm_creds() {
        let n = n.clone();
        std::thread::spawn(move || {
            let mut p = params(&[("method", "track.updateNowPlaying"), ("artist", &n.artist), ("track", &n.title), ("sk", &lf.session)]);
            if !n.album.is_empty() {
                p.insert("album".into(), n.album.clone());
            }
            if n.duration > 0.0 {
                p.insert("duration".into(), format!("{}", n.duration.round() as i64));
            }
            let _ = lastfm_call(&lf, p);
        });
    }
}

/// Every player tick: Discord follows pause, play and seeks (its bar counts on its own in between).
pub fn timeline(pos: f64, dur: f64, playing: bool) {
    let changed = NOW.with(|c| {
        let mut c = c.borrow_mut();
        let Some(n) = c.as_mut() else { return None };
        let expected = n.pos + 0.25;
        let jumped = (pos - expected).abs() > 2.0;
        let flipped = n.playing != playing;
        n.pos = pos;
        n.duration = if dur > 0.0 { dur } else { n.duration };
        if flipped || (playing && jumped) {
            n.playing = playing;
            return Some(n.clone());
        }
        None
    });
    {
        crate::desktop::now_playing(None, playing);
        crate::media::state(playing, pos, dur);
    }
    if let Some(n) = changed {
        discord_show(n.playing.then_some(&n));
    }
}

/// The current track counted as played (half its length or four minutes): it is scrobbled.
pub fn played() {
    let Some(n) = NOW.with(|c| c.borrow().clone()) else { return };
    let Some(lf) = lastfm_creds() else { return };
    std::thread::spawn(move || scrobble(&lf, &n));
}

/// Settings changed (switches, ID, keys): Discord reconnects or clears.
pub fn settings_changed() {
    let n = NOW.with(|c| c.borrow().clone());
    discord_show(n.as_ref().filter(|n| n.playing));
}

// ------------------------------------------------------------------ Discord

enum Dc {
    Show(Option<DcActivity>, String),
}

#[derive(Clone)]
struct DcActivity {
    details: String,
    state: String,
    large_image: String,
    large_text: String,
    /// The TVIMP logo, small, when the big picture is the cover.
    small: bool,
    start_ms: i64,
    end_ms: i64,
}

static DISCORD: OnceLock<Mutex<Sender<Dc>>> = OnceLock::new();

/// Discord needs at least 2 characters and at most 128 in a text field.
fn dc_text(s: &str) -> String {
    let mut t: String = s.chars().take(127).collect();
    while t.chars().count() < 2 {
        t.push(' ');
    }
    t
}

fn discord_show(n: Option<&Now>) {
    let (on, id) = cfg(|c| (c.discord, c.discord_app_id.trim().to_string())).unwrap_or((false, String::new()));
    if id.is_empty() {
        return;
    }
    let activity = n.filter(|_| on).map(|n| {
        let now_ms = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64);
        let start = now_ms - (n.pos * 1000.0) as i64;
        // the card: the title; "Artist | quality" under it; the album on the third line (and on the
        // cover's hover)
        let line2 = match (n.artist.is_empty(), n.quality.is_empty()) {
            (false, false) => format!("{} | {}", n.artist, n.quality),
            (false, true) => n.artist.clone(),
            (true, false) => n.quality.clone(),
            (true, true) => "TVIMP".into(),
        };
        DcActivity {
            details: dc_text(&n.title),
            state: dc_text(&line2),
            large_image: n.cover_url.clone().unwrap_or_else(|| "tvimp".into()),
            large_text: dc_text(if n.album.is_empty() { "TVIMP" } else { &n.album }),
            small: n.cover_url.is_some(),
            start_ms: start,
            end_ms: if n.duration > 0.0 { start + (n.duration * 1000.0) as i64 } else { 0 },
        }
    });
    let tx = DISCORD.get_or_init(|| {
        let (tx, rx) = mpsc::channel();
        let _ = std::thread::Builder::new().name("discord".into()).spawn(move || discord_worker(rx));
        Mutex::new(tx)
    });
    let _ = tx.lock().unwrap().send(Dc::Show(activity, id));
}

struct Pipe {
    #[cfg(windows)]
    f: std::fs::File,
    #[cfg(unix)]
    f: std::os::unix::net::UnixStream,
}

impl Pipe {
    fn open() -> Option<Pipe> {
        #[cfg(windows)]
        {
            // a busy pipe (error 231: its free instance was just taken) gets a new instance a moment later
            for _ in 0..15 {
                let mut busy = false;
                for i in 0..10 {
                    match std::fs::OpenOptions::new().read(true).write(true).open(format!(r"\\.\pipe\discord-ipc-{i}")) {
                        Ok(f) => return Some(Pipe { f }),
                        Err(e) if e.raw_os_error() == Some(231) => busy = true,
                        Err(_) => {}
                    }
                }
                if !busy {
                    return None;
                }
                std::thread::sleep(Duration::from_millis(200));
            }
            None
        }
        #[cfg(unix)]
        {
            let base = std::env::var("XDG_RUNTIME_DIR").or_else(|_| std::env::var("TMPDIR")).unwrap_or_else(|_| "/tmp".into());
            let base = &base;
            let dirs = ["", "app/com.discordapp.Discord/", "snap.discord/", ".flatpak/dev.vencord.Vesktop/xdg-run/"];
            dirs.iter()
                .flat_map(|d| (0..10).map(move |i| format!("{base}/{d}discord-ipc-{i}")))
                .find_map(|p| std::os::unix::net::UnixStream::connect(p).ok())
                .map(|f| Pipe { f })
        }
    }

    fn send(&mut self, op: u32, v: &serde_json::Value) -> std::io::Result<()> {
        let body = serde_json::to_vec(v).unwrap_or_default();
        let mut frame = Vec::with_capacity(body.len() + 8);
        frame.extend_from_slice(&op.to_le_bytes());
        frame.extend_from_slice(&(body.len() as u32).to_le_bytes());
        frame.extend_from_slice(&body);
        self.f.write_all(&frame)
    }

    /// One frame back (answers ping with pong); Err when Discord closed the pipe.
    fn recv(&mut self) -> std::io::Result<(u32, serde_json::Value)> {
        loop {
            let mut head = [0u8; 8];
            self.f.read_exact(&mut head)?;
            let op = u32::from_le_bytes([head[0], head[1], head[2], head[3]]);
            let len = u32::from_le_bytes([head[4], head[5], head[6], head[7]]) as usize;
            let mut body = vec![0u8; len.min(1 << 20)];
            self.f.read_exact(&mut body)?;
            let v: serde_json::Value = serde_json::from_slice(&body).unwrap_or_default();
            match op {
                2 => return Err(std::io::Error::other("closed by Discord")),
                3 => self.send(4, &v)?,
                _ => return Ok((op, v)),
            }
        }
    }
}

fn discord_worker(rx: Receiver<Dc>) {
    let mut pipe: Option<(Pipe, String)> = None;
    let mut want: Option<(Option<DcActivity>, String)> = None;
    let mut nonce = 0u64;
    loop {
        // the newest wish only; while Discord is not running, try again every 15 s
        match rx.recv_timeout(Duration::from_secs(15)) {
            Ok(Dc::Show(a, id)) => want = Some((a, id)),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return,
        }
        while let Ok(Dc::Show(a, id)) = rx.try_recv() {
            want = Some((a, id));
        }
        let Some((activity, id)) = want.clone() else { continue };
        if pipe.as_ref().is_some_and(|(_, pid)| *pid != id) {
            pipe = None;
        }
        if pipe.is_none() {
            if activity.is_none() {
                want = None;
                continue;
            }
            let Some(mut p) = Pipe::open() else { continue };
            if p.send(0, &serde_json::json!({ "v": 1, "client_id": id })).is_err() || p.recv().is_err() {
                continue;
            }
            pipe = Some((p, id.clone()));
        }
        let Some((p, _)) = pipe.as_mut() else { continue };
        nonce += 1;
        let args = match &activity {
            Some(a) => {
                let mut ts = serde_json::json!({ "start": a.start_ms });
                if a.end_ms > a.start_ms {
                    ts["end"] = serde_json::json!(a.end_ms);
                }
                let logo = logo_url(&id);
                let large = if a.large_image == "tvimp" { logo.clone() } else { a.large_image.clone() };
                let mut assets = serde_json::json!({ "large_image": large, "large_text": a.large_text });
                if a.small {
                    assets["small_image"] = serde_json::json!(logo);
                    // hovering the logo: the app (a GitHub address did not fit)
                    assets["small_text"] = serde_json::json!("TVIMP Music Player");
                }
                serde_json::json!({
                    "pid": std::process::id(),
                    "activity": {
                        // 2 = "Listening to"; status_display_type 2: the member list shows the details line
                        "type": 2,
                        "status_display_type": 2,
                        "details": a.details,
                        "state": a.state,
                        "timestamps": ts,
                        "assets": assets,
                    }
                })
            }
            None => serde_json::json!({ "pid": std::process::id() }),
        };
        let msg = serde_json::json!({ "cmd": "SET_ACTIVITY", "args": args, "nonce": nonce.to_string() });
        if p.send(1, &msg).is_err() || p.recv().is_err() {
            // Discord closed: try again with the next wish (or in 15 s)
            pipe = None;
            continue;
        }
        want = None;
    }
}

/// The TVIMP logo as the app's uploaded image, by its direct CDN address: Discord clients resolve image *names*
/// from a list they cache, so a freshly uploaded "tvimp" stayed invisible; an address always works. The image id
/// comes once from the app's public asset list; without it, the name.
fn logo_url(app_id: &str) -> String {
    static LOGO: Mutex<Option<(String, String)>> = Mutex::new(None);
    if let Some((id, url)) = LOGO.lock().unwrap().clone() {
        if id == app_id {
            return url;
        }
    }
    let curl = if cfg!(windows) { std::path::PathBuf::from(r"C:\Windows\System32\curl.exe") } else { std::path::PathBuf::from("curl") };
    let mut cmd = crate::sys::quiet(&curl);
    cmd.args(["-s", "-m", "8", &format!("https://discord.com/api/v10/oauth2/applications/{app_id}/assets")]);
    let found = crate::sys::run_capture(cmd, 1 << 18)
        .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
        .and_then(|v| v.as_array().cloned())
        .and_then(|list| list.into_iter().find(|a| a.get("name").and_then(|n| n.as_str()) == Some("tvimp")))
        .and_then(|a| a.get("id").and_then(|i| i.as_str()).map(str::to_string));
    let url = found.map_or_else(|| "tvimp".to_string(), |asset| format!("https://cdn.discordapp.com/app-assets/{app_id}/{asset}.png"));
    *LOGO.lock().unwrap() = Some((app_id.to_string(), url.clone()));
    url
}

/// Finds the cover on the internet for Discord (it cannot show a picture from this PC): Apple's free iTunes search
/// by artist and album (or title). Answers are kept in the cache, found or not, so each album is asked once.
fn discord_cover(n: &Now) {
    let on = cfg(|c| c.discord && c.discord_covers && !c.discord_app_id.trim().is_empty()).unwrap_or(false);
    if !on || n.artist.is_empty() {
        return;
    }
    let key = format!("{}|{}", n.artist.to_lowercase(), if n.album.is_empty() { n.title.to_lowercase() } else { n.album.to_lowercase() });
    if let Some(hit) = COVERS.lock().unwrap().get_or_insert_with(load_covers).get(&key).cloned() {
        if let Some(url) = hit {
            NOW.with(|c| {
                if let Some(now) = c.borrow_mut().as_mut() {
                    now.cover_url = Some(url);
                }
            });
            let n = NOW.with(|c| c.borrow().clone());
            discord_show(n.as_ref().filter(|n| n.playing));
        }
        return;
    }
    let (artist, album, title) = (n.artist.clone(), n.album.clone(), n.title.clone());
    std::thread::spawn(move || {
        let url = itunes_cover(&artist, &album, &title);
        {
            let mut c = COVERS.lock().unwrap();
            let map = c.get_or_insert_with(load_covers);
            map.insert(key.clone(), url.clone());
            let _ = std::fs::write(covers_file(), serde_json::to_vec(&*map).unwrap_or_default());
        }
        let Some(url) = url else { return };
        let _ = slint::invoke_from_event_loop(move || {
            // still the same track?
            let n = NOW.with(|c| {
                let mut c = c.borrow_mut();
                let now = c.as_mut()?;
                let same = format!("{}|{}", now.artist.to_lowercase(), if now.album.is_empty() { now.title.to_lowercase() } else { now.album.to_lowercase() }) == key;
                same.then(|| {
                    now.cover_url = Some(url);
                    now.clone()
                })
            });
            if let Some(n) = n {
                discord_show(n.playing.then_some(&n));
            }
        });
    });
}

static COVERS: Mutex<Option<std::collections::HashMap<String, Option<String>>>> = Mutex::new(None);

fn covers_file() -> std::path::PathBuf {
    crate::paths::cache_dir().join("discord-covers-2.json")
}

fn load_covers() -> std::collections::HashMap<String, Option<String>> {
    std::fs::read(covers_file()).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
}

/// A GET with query parameters; the JSON answer.
fn get_json(url: &str, query: &[(&str, &str)]) -> Option<serde_json::Value> {
    let curl = if cfg!(windows) { std::path::PathBuf::from(r"C:\Windows\System32\curl.exe") } else { std::path::PathBuf::from("curl") };
    let mut cmd = crate::sys::quiet(&curl);
    cmd.args(["-s", "-m", "10", "-G", url]);
    for (k, v) in query {
        cmd.arg("--data-urlencode").arg(format!("{k}={v}"));
    }
    let out = crate::sys::run_capture(cmd, 2 << 20)?;
    serde_json::from_slice(&out).ok()
}

/// The first of several artists ("CYPARISS, KoruSe, Kasane Teto" -> "CYPARISS"): catalogues join them differently.
fn first_artist(a: &str) -> String {
    let low = a.to_lowercase();
    let mut cut = a.len();
    for sep in [",", "&", ";", " feat", " ft.", " x ", " with ", " vs"] {
        if let Some(k) = low.find(sep) {
            cut = cut.min(k);
        }
    }
    a[..cut].trim().to_string()
}

/// A name without its brackets ("FLY (Sped Up)" -> "fly"), folded.
fn core_name(s: &str) -> String {
    let mut out = String::new();
    let mut depth = 0;
    for c in s.chars() {
        match c {
            '(' | '[' => depth += 1,
            ')' | ']' => depth = (depth - 1).max(0),
            _ if depth == 0 => out.push(c),
            _ => {}
        }
    }
    crate::search::fold(&out)
}

fn names_match(a: &str, b: &str) -> bool {
    let (a, b) = (core_name(a), core_name(b));
    !a.is_empty() && !b.is_empty() && (a == b || a.starts_with(&b) || b.starts_with(&a))
}

fn artist_match(wanted: &str, got: &str) -> bool {
    let (w, g) = (crate::search::fold(&first_artist(wanted)), crate::search::fold(got));
    !w.is_empty() && !g.is_empty() && (g.contains(&w) || w.contains(&g))
}

/// The cover on the internet: Apple's iTunes search (album, then song), then Deezer (track, then album); both are
/// free and need no key. The artist must match and the name too: a wrong cover is worse than the TVIMP logo.
fn itunes_cover(artist: &str, album: &str, title: &str) -> Option<String> {
    let first = first_artist(artist);
    let itunes = |entity: &str, name: &str, field: &str| -> Option<String> {
        let v = get_json("https://itunes.apple.com/search", &[("term", &format!("{first} {name}")), ("entity", entity), ("limit", "15")])?;
        let hit = v.get("results")?.as_array()?.iter().find(|r| {
            artist_match(artist, r.get("artistName").and_then(|x| x.as_str()).unwrap_or(""))
                && names_match(name, r.get(field).and_then(|x| x.as_str()).unwrap_or(""))
        })?;
        Some(hit.get("artworkUrl100")?.as_str()?.replace("100x100bb", "600x600bb"))
    };
    let deezer_track = || -> Option<String> {
        let q = format!("artist:\"{first}\" track:\"{}\"", core_name(title));
        let v = get_json("https://api.deezer.com/search", &[("q", &q), ("limit", "15")])?;
        let hit = v.get("data")?.as_array()?.iter().find(|r| {
            artist_match(artist, r.pointer("/artist/name").and_then(|x| x.as_str()).unwrap_or(""))
                && names_match(title, r.get("title").and_then(|x| x.as_str()).unwrap_or(""))
        })?;
        Some(hit.pointer("/album/cover_xl")?.as_str()?.to_string())
    };
    let deezer_album = || -> Option<String> {
        let q = format!("artist:\"{first}\" album:\"{}\"", core_name(album));
        let v = get_json("https://api.deezer.com/search/album", &[("q", &q), ("limit", "15")])?;
        let hit = v.get("data")?.as_array()?.iter().find(|r| {
            artist_match(artist, r.pointer("/artist/name").and_then(|x| x.as_str()).unwrap_or(""))
                && names_match(album, r.get("title").and_then(|x| x.as_str()).unwrap_or(""))
        })?;
        Some(hit.get("cover_xl")?.as_str()?.to_string())
    };
    let with_album = !album.is_empty();
    (if with_album { itunes("album", album, "collectionName") } else { None })
        .or_else(|| itunes("song", title, "trackName"))
        .or_else(deezer_track)
        .or_else(|| if with_album { deezer_album() } else { None })
        .filter(|u| u.starts_with("https://"))
}

// ------------------------------------------------------------------ Last.fm

const API: &str = "https://ws.audioscrobbler.com/2.0/";

#[derive(Clone)]
pub struct LastFm {
    key: String,
    secret: String,
    session: String,
}

fn lastfm_creds() -> Option<LastFm> {
    cfg(|c| {
        (c.lastfm && !c.lastfm_key.is_empty() && !c.lastfm_secret.is_empty() && !c.lastfm_session.is_empty())
            .then(|| LastFm { key: c.lastfm_key.trim().into(), secret: c.lastfm_secret.trim().into(), session: c.lastfm_session.clone() })
    })
    .flatten()
}

fn params(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
}

/// The request signature: every parameter (sorted, without `format`) as key + value, then the secret, MD5.
fn sign(p: &BTreeMap<String, String>, secret: &str) -> String {
    use md5::Digest;
    let mut s = String::new();
    for (k, v) in p {
        if k != "format" && k != "callback" {
            s.push_str(k);
            s.push_str(v);
        }
    }
    s.push_str(secret);
    format!("{:x}", md5::Md5::digest(s.as_bytes()))
}

/// A signed POST; the JSON answer, or an error in words.
fn lastfm_call(lf: &LastFm, mut p: BTreeMap<String, String>) -> Result<serde_json::Value, String> {
    p.insert("api_key".into(), lf.key.clone());
    let sig = sign(&p, &lf.secret);
    p.insert("api_sig".into(), sig);
    p.insert("format".into(), "json".into());
    let curl = if cfg!(windows) { std::path::PathBuf::from(r"C:\Windows\System32\curl.exe") } else { std::path::PathBuf::from("curl") };
    let mut cmd = crate::sys::quiet(&curl);
    cmd.args(["-s", "-m", "20", "-X", "POST", API]);
    for (k, v) in &p {
        cmd.arg("--data-urlencode").arg(format!("{k}={v}"));
    }
    let out = crate::sys::run_capture(cmd, 1 << 20).ok_or("no answer from Last.fm (offline?)")?;
    let v: serde_json::Value = serde_json::from_slice(&out).map_err(|_| "Last.fm answered something unreadable".to_string())?;
    if let Some(e) = v.get("error") {
        return Err(v.get("message").and_then(|m| m.as_str()).map_or_else(|| format!("Last.fm error {e}"), str::to_string));
    }
    Ok(v)
}

fn queue_file() -> std::path::PathBuf {
    crate::paths::cache_dir().join("scrobbles.json")
}

#[derive(serde::Serialize, serde::Deserialize, Clone)]
struct Pending {
    artist: String,
    track: String,
    album: String,
    duration: i64,
    timestamp: i64,
}

static QUEUE_LOCK: Mutex<()> = Mutex::new(());

fn scrobble(lf: &LastFm, n: &Now) {
    let _g = QUEUE_LOCK.lock().unwrap();
    let mut waiting: Vec<Pending> = std::fs::read(queue_file()).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
    waiting.push(Pending { artist: n.artist.clone(), track: n.title.clone(), album: n.album.clone(), duration: n.duration.round() as i64, timestamp: n.started });
    // Last.fm takes up to 50 in one request
    let mut left: Vec<Pending> = Vec::new();
    for chunk in waiting.chunks(50) {
        let mut p = params(&[("method", "track.scrobble"), ("sk", &lf.session)]);
        for (i, s) in chunk.iter().enumerate() {
            p.insert(format!("artist[{i}]"), s.artist.clone());
            p.insert(format!("track[{i}]"), s.track.clone());
            p.insert(format!("timestamp[{i}]"), s.timestamp.to_string());
            if !s.album.is_empty() {
                p.insert(format!("album[{i}]"), s.album.clone());
            }
            if s.duration > 0 {
                p.insert(format!("duration[{i}]"), s.duration.to_string());
            }
        }
        if lastfm_call(lf, p).is_err() {
            left.extend_from_slice(chunk);
        }
    }
    // keep two weeks at most (Last.fm refuses older scrobbles anyway)
    left.retain(|s| now_secs() - s.timestamp < 14 * 86_400);
    let _ = std::fs::write(queue_file(), serde_json::to_vec(&left).unwrap_or_default());
}

thread_local! {
    /// The token waiting for the user's approval in the browser.
    static TOKEN: RefCell<Option<String>> = const { RefCell::new(None) };
}

fn set_status(text: String) {
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(ui) = crate::ui::app().and_then(|a| a.borrow().ui.upgrade()) {
            ui.set_lastfm_status(text.into());
        }
    });
}

/// "Connect": a token from Last.fm, then its approval page in the browser.
pub fn lastfm_connect() {
    let Some((key, secret)) = cfg(|c| (c.lastfm_key.trim().to_string(), c.lastfm_secret.trim().to_string())) else { return };
    if key.is_empty() || secret.is_empty() {
        set_status("Fill in the API key and the secret first.".into());
        return;
    }
    set_status("Asking Last.fm\u{2026}".into());
    let lf = LastFm { key: key.clone(), secret, session: String::new() };
    std::thread::spawn(move || match lastfm_call(&lf, params(&[("method", "auth.getToken")])) {
        Ok(v) => {
            let Some(token) = v.get("token").and_then(|t| t.as_str()).map(str::to_string) else {
                set_status("Last.fm gave no token.".into());
                return;
            };
            let url = format!("https://www.last.fm/api/auth/?api_key={key}&token={token}");
            let _ = slint::invoke_from_event_loop(move || {
                TOKEN.with(|t| *t.borrow_mut() = Some(token));
                let _ = opener::open(&url);
                if let Some(ui) = crate::ui::app().and_then(|a| a.borrow().ui.upgrade()) {
                    ui.set_lastfm_waiting(true);
                    ui.set_lastfm_status("Allow TVIMP on the Last.fm page in your browser, then press Finish.".into());
                }
            });
        }
        Err(e) => set_status(e),
    });
}

/// "Finish": the approved token becomes a session (kept in the settings).
pub fn lastfm_finish() {
    let Some(token) = TOKEN.with(|t| t.borrow().clone()) else { return };
    let Some((key, secret)) = cfg(|c| (c.lastfm_key.trim().to_string(), c.lastfm_secret.trim().to_string())) else { return };
    let lf = LastFm { key, secret, session: String::new() };
    set_status("Finishing\u{2026}".into());
    std::thread::spawn(move || match lastfm_call(&lf, params(&[("method", "auth.getSession"), ("token", &token)])) {
        Ok(v) => {
            let key = v.pointer("/session/key").and_then(|k| k.as_str()).unwrap_or_default().to_string();
            let name = v.pointer("/session/name").and_then(|k| k.as_str()).unwrap_or_default().to_string();
            let _ = slint::invoke_from_event_loop(move || {
                TOKEN.with(|t| *t.borrow_mut() = None);
                if let Some(app) = crate::ui::app() {
                    let mut a = app.borrow_mut();
                    a.cfg.lastfm_session = key;
                    a.cfg.lastfm_user = name;
                    a.cfg.lastfm = true;
                    a.cfg.save();
                    drop(a);
                    if let Some(ui) = app.borrow().ui.upgrade() {
                        ui.set_lastfm_waiting(false);
                        crate::settings::fill(&ui);
                    }
                }
            });
        }
        Err(e) => set_status(format!("{e} (did you allow TVIMP on the page?)")),
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The signature recipe from the Last.fm docs: sorted pairs, the secret at the end, MD5 in hex.
    #[test]
    fn signature() {
        let p = params(&[("method", "auth.getToken"), ("api_key", "abc"), ("format", "json")]);
        // md5("api_keyabcmethodauth.getTokensecret")
        use md5::Digest;
        let want = format!("{:x}", md5::Md5::digest(b"api_keyabcmethodauth.getTokensecret"));
        assert_eq!(sign(&p, "secret"), want);
    }

    /// Live check against the running Discord (not part of the normal tests):
    /// `TVIMP_DISCORD_TEST_ID=<application id> cargo test -p tvimp discord_live -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn discord_live() {
        let id = std::env::var("TVIMP_DISCORD_TEST_ID").expect("TVIMP_DISCORD_TEST_ID");
        let mut p = Pipe::open().expect("Discord is not running");
        p.send(0, &serde_json::json!({ "v": 1, "client_id": id })).unwrap();
        let (op, ready) = p.recv().unwrap();
        println!("handshake: op {op} evt {}", ready.get("evt").unwrap_or(&serde_json::Value::Null));
        let now_ms = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_millis() as i64;
        let msg = serde_json::json!({
            "cmd": "SET_ACTIVITY",
            "args": {
                "pid": std::process::id(),
                "activity": {
                    "type": 2,
                    "status_display_type": 2,
                    "details": dc_text("Numb"),
                    "state": dc_text("Linkin Park | FLAC \u{00b7} 16 bit \u{00b7} 44.1 kHz \u{00b7} 1 009 kbps"),
                    "timestamps": { "start": now_ms - 30_000, "end": now_ms - 30_000 + 185_000 },
                    "assets": {
                        "large_image": itunes_cover("Linkin Park", "Meteora", "Numb").unwrap_or_else(|| "tvimp".into()),
                        "large_text": dc_text("Meteora"),
                        "small_image": logo_url(&id),
                        "small_text": "TVIMP Music Player",
                    },
                }
            },
            "nonce": "1",
        });
        p.send(1, &msg).unwrap();
        let (_, answer) = p.recv().unwrap();
        println!("set activity: evt {} data {}", answer.get("evt").unwrap_or(&serde_json::Value::Null), answer.get("data").map(|d| d.to_string()).unwrap_or_default());
        std::thread::sleep(Duration::from_secs(60));
        p.send(1, &serde_json::json!({ "cmd": "SET_ACTIVITY", "args": { "pid": std::process::id() }, "nonce": "2" })).unwrap();
        let (_, cleared) = p.recv().unwrap();
        println!("cleared: evt {}", cleared.get("evt").unwrap_or(&serde_json::Value::Null));
    }

    #[test]
    fn cover_matching() {
        assert_eq!(first_artist("CYPARISS, KoruSe, Kasane Teto"), "CYPARISS");
        assert_eq!(first_artist("Alan Walker & The Walkers"), "Alan Walker");
        assert!(artist_match("CYPARISS, KoruSe", "CYPARISS, KoruSe & Kasane Teto"));
        assert!(names_match("FLY (Sped Up)", "Fly"));
        assert!(!names_match("Numb", "Faint"));
    }

    /// Live: `cargo test -p tvimp cover_live -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn cover_live() {
        for (a, al, t) in [("Linkin Park", "Meteora", "Numb"), ("CYPARISS, KoruSe, Kasane Teto", "FLY", "FLY")] {
            println!("{a} / {al} / {t}: {:?}", itunes_cover(a, al, t));
        }
    }

    #[test]
    fn discord_texts_fit() {
        assert_eq!(dc_text("a").chars().count(), 2);
        assert_eq!(dc_text(&"x".repeat(300)).chars().count(), 127);
    }
}
