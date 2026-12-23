//! Background library work: listing the library folders, then (on ~80 % of the cores, at background priority)
//! ffprobe + cover for every new or changed file, then loudness + tempo. Results go straight into the shared
//! `Library`; the UI is poked through `notify` and reads what changed. The cache is saved every few seconds while
//! something changes, and on exit.

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::time::{Duration, Instant, UNIX_EPOCH};

use super::cover::FolderCovers;
use super::{is_audio, Library, Track, STAGE_ANALYZED, STAGE_LISTED, STAGE_PROBED};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Probe,
    Analyze,
}

struct Job {
    idx: usize,
    gen: u64,
    kind: Kind,
    /// Also while the analysis gives way (the track that plays, and the next one).
    now: bool,
}

#[derive(Default)]
struct Queues {
    now: VecDeque<Job>,
    urgent: VecDeque<Job>,
    probe: VecDeque<Job>,
    analyze: VecDeque<Job>,
}

impl Queues {
    fn pop(&mut self, give_way: bool) -> Option<Job> {
        if give_way {
            return self.now.pop_front();
        }
        self.now.pop_front().or_else(|| self.urgent.pop_front()).or_else(|| self.probe.pop_front()).or_else(|| self.analyze.pop_front())
    }
    fn clear(&mut self) {
        self.now.clear();
        self.urgent.clear();
        self.probe.clear();
        self.analyze.clear();
    }
}

/// Something moves on the full screen: the analysis waits. Processors with built-in graphics share their power between
/// both, and even one busy core made the full screen drop frames (a low priority shares time, not power).
pub static GIVE_WAY: AtomicBool = AtomicBool::new(false);

pub type Notify = Arc<dyn Fn() + Send + Sync>;

pub struct Shared {
    pub lib: RwLock<Library>,
    queues: Mutex<Queues>,
    cv: Condvar,
    pub paused: AtomicBool,
    quit: AtomicBool,
    /// Workers busy with a job right now.
    pub busy: AtomicUsize,
    /// Files found so far while listing (shown before the list is complete).
    pub listing: AtomicUsize,
    pub listing_active: AtomicBool,
    folder_covers: FolderCovers,
    /// When the last listing of the folders began.
    listed_at: Mutex<Option<std::time::SystemTime>>,
    notify: Notify,
}

enum Ctl {
    Rescan(Vec<PathBuf>),
    SaveNow(Sender<()>),
}

pub struct Scanner {
    pub shared: Arc<Shared>,
    ctl: Sender<Ctl>,
    pub workers: usize,
}

impl Scanner {
    pub fn start(roots: Vec<PathBuf>, notify: Notify) -> Scanner {
        let shared = Arc::new(Shared {
            lib: RwLock::new(Library::default()),
            queues: Mutex::new(Queues::default()),
            cv: Condvar::new(),
            paused: AtomicBool::new(false),
            quit: AtomicBool::new(false),
            busy: AtomicUsize::new(0),
            listing: AtomicUsize::new(0),
            listing_active: AtomicBool::new(false),
            folder_covers: FolderCovers::default(),
            listed_at: Mutex::new(None),
            notify,
        });
        let workers = crate::sys::worker_count();
        for n in 0..workers {
            let sh = shared.clone();
            let _ = std::thread::Builder::new().name(format!("lib-worker-{n}")).spawn(move || worker(sh));
        }
        let (tx, rx) = mpsc::channel();
        let sh = shared.clone();
        let _ = std::thread::Builder::new().name("lib-scan".into()).spawn(move || coordinator(sh, rx));
        let _ = tx.send(Ctl::Rescan(roots));
        let (sh, wtx) = (shared.clone(), tx.clone());
        let _ = std::thread::Builder::new().name("lib-watch".into()).spawn(move || watch(sh, wtx));
        Scanner { shared, ctl: tx, workers }
    }

    pub fn rescan(&self, roots: Vec<PathBuf>) {
        let _ = self.ctl.send(Ctl::Rescan(roots));
    }

    /// Moves these tracks to the front of the queue (the folder the user is looking at).
    pub fn prioritize(&self, idxs: &[usize]) {
        let lib = self.shared.lib.read().unwrap();
        let gen = lib.generation;
        let mut q = self.shared.queues.lock().unwrap();
        for &i in idxs.iter().rev() {
            let Some(t) = lib.tracks.get(i) else { continue };
            let kind = match t.stage {
                STAGE_LISTED => Kind::Probe,
                STAGE_PROBED => Kind::Analyze,
                _ => continue,
            };
            if kind == Kind::Probe {
                q.probe.retain(|j| j.idx != i);
            }
            q.urgent.push_front(Job { idx: i, gen, kind, now: false });
        }
        drop(q);
        self.shared.cv.notify_all();
    }

    /// These tracks play now or next: their loudness is needed even while the analysis gives way.
    pub fn need(&self, idxs: &[usize]) {
        let lib = self.shared.lib.read().unwrap();
        let mut q = self.shared.queues.lock().unwrap();
        for &i in idxs {
            let kind = match lib.tracks.get(i).map(|t| t.stage) {
                Some(STAGE_LISTED) => Kind::Probe,
                Some(STAGE_PROBED) => Kind::Analyze,
                _ => continue,
            };
            if !q.now.iter().any(|j| j.idx == i) {
                q.now.push_back(Job { idx: i, gen: lib.generation, kind, now: true });
            }
        }
        drop(q);
        self.shared.cv.notify_all();
    }

    /// Track indices of these files; files the library does not know (outside its folders) are added at the end
    /// of the track list for this session (indices of other tracks stay) and read first.
    pub fn add_files(&self, paths: &[PathBuf]) -> Vec<usize> {
        let mut out = Vec::new();
        let mut new = Vec::new();
        {
            let mut lib = self.shared.lib.write().unwrap();
            for p in paths {
                let key = p.to_string_lossy().into_owned();
                if let Some(&i) = lib.by_path.get(&key) {
                    out.push(i);
                    continue;
                }
                let Ok(md) = std::fs::metadata(p) else { continue };
                let mtime = md.modified().ok().and_then(|m| m.duration_since(UNIX_EPOCH).ok()).map_or(0, |d| d.as_secs() as i64);
                let t = Track { path: key.clone(), size: md.len(), mtime, stage: STAGE_LISTED, ..Default::default() };
                let i = lib.tracks.len();
                let hay = t.haystack();
                lib.hay.push(hay);
                lib.tracks.push(t);
                lib.by_path.insert(key.clone(), i);
                if !lib.extra.contains(&key) {
                    lib.extra.push(key);
                }
                out.push(i);
                new.push(i);
            }
        }
        self.prioritize(&new);
        out
    }

    pub fn set_paused(&self, on: bool) {
        self.shared.paused.store(on, Ordering::Release);
        self.shared.cv.notify_all();
    }

    pub fn pending(&self) -> usize {
        let q = self.shared.queues.lock().unwrap();
        q.urgent.len() + q.probe.len() + q.analyze.len()
    }

    /// Saves the cache now and waits for it (on exit).
    pub fn save_now(&self) {
        let (tx, rx) = mpsc::channel();
        if self.ctl.send(Ctl::SaveNow(tx)).is_ok() {
            let _ = rx.recv_timeout(Duration::from_secs(10));
        }
    }

    pub fn shutdown(&self) {
        self.save_now();
        self.shared.quit.store(true, Ordering::Release);
        self.shared.cv.notify_all();
    }
}

/// Live folders: every few seconds the modification time of each library folder is read (Windows changes it when a
/// file or subfolder is added, removed or renamed in it). A change, once nothing has changed for 2 s (a copy can
/// take a while), starts a rescan, which only reads new and changed files. No file-system hooks, no extra crate:
/// a few thousand folders take a few milliseconds.
fn watch(sh: Arc<Shared>, ctl: Sender<Ctl>) {
    let stamp = |p: &Path| std::fs::metadata(p).and_then(|m| m.modified()).ok();
    let mut known: HashMap<PathBuf, Option<std::time::SystemTime>> = HashMap::new();
    let mut dirty_since: Option<Instant> = None;
    loop {
        for _ in 0..10 {
            std::thread::sleep(Duration::from_millis(500));
            if sh.quit.load(Ordering::Acquire) {
                return;
            }
        }
        // while a scan lists the folders, wait for it
        if sh.listing_active.load(Ordering::Acquire) {
            continue;
        }
        let (folders, roots): (Vec<PathBuf>, Vec<PathBuf>) = {
            let lib = sh.lib.read().unwrap();
            (lib.folders.iter().map(|f| f.path.clone()).collect(), lib.roots.clone())
        };
        if roots.is_empty() {
            continue;
        }
        let listed_at = *sh.listed_at.lock().unwrap();
        let mut changed = false;
        let mut seen: HashMap<PathBuf, Option<std::time::SystemTime>> = HashMap::with_capacity(folders.len());
        for p in folders {
            let now = stamp(&p);
            if let Some(before) = known.get(&p) {
                changed |= *before != now;
            } else {
                // looked at for the first time: changed since the listing began, so the listing may have missed it
                changed |= now.zip(listed_at).is_some_and(|(n, l)| n >= l);
            }
            seen.insert(p, now);
        }
        // folders that vanished count as a change too
        changed |= known.keys().any(|p| !seen.contains_key(p));
        known = seen;
        if changed {
            dirty_since = Some(Instant::now());
            continue;
        }
        if dirty_since.is_some_and(|t| t.elapsed() >= Duration::from_secs(2)) {
            dirty_since = None;
            if ctl.send(Ctl::Rescan(roots)).is_err() {
                return;
            }
        }
    }
}

fn save(sh: &Shared) {
    let tracks = {
        let mut lib = sh.lib.write().unwrap();
        if !lib.dirty_since_save {
            return;
        }
        lib.dirty_since_save = false;
        lib.tracks.clone()
    };
    super::save_cache(&tracks);
}

fn coordinator(sh: Arc<Shared>, rx: Receiver<Ctl>) {
    let mut cache: Option<HashMap<String, Track>> = None;
    let mut last_save = Instant::now();
    loop {
        match rx.recv_timeout(Duration::from_secs(5)) {
            Ok(Ctl::Rescan(roots)) => {
                // tracks already known (from this session or the cache file) are reused when unchanged
                let mut known = cache.take().unwrap_or_else(super::load_cache);
                {
                    let lib = sh.lib.read().unwrap();
                    for t in &lib.tracks {
                        known.insert(t.path.clone(), t.clone());
                    }
                }
                *sh.listed_at.lock().unwrap() = Some(std::time::SystemTime::now());
                list_and_queue(&sh, roots, &known);
                cache = Some(HashMap::new());
            }
            Ok(Ctl::SaveNow(done)) => {
                save(&sh);
                let _ = done.send(());
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
        if sh.quit.load(Ordering::Acquire) {
            break;
        }
        if last_save.elapsed() > Duration::from_secs(15) {
            save(&sh);
            last_save = Instant::now();
        }
    }
}

fn list_and_queue(sh: &Arc<Shared>, roots: Vec<PathBuf>, known: &HashMap<String, Track>) {
    sh.listing_active.store(true, Ordering::Release);
    sh.listing.store(0, Ordering::Release);
    (sh.notify)();
    let mut files: Vec<(PathBuf, u64, i64)> = Vec::new();
    for root in &roots {
        walk(root, &mut files, &sh.listing);
    }
    let mut tracks: Vec<Track> = files
        .into_iter()
        .map(|(p, size, mtime)| {
            let path = p.to_string_lossy().into_owned();
            match known.get(&path) {
                Some(t) if t.size == size && t.mtime == mtime => t.clone(),
                _ => Track { path, size, mtime, stage: STAGE_LISTED, ..Default::default() },
            }
        })
        .collect();
    let gen;
    {
        let mut lib = sh.lib.write().unwrap();
        // files opened from outside the library folders stay (unless a library folder holds them now)
        if !lib.extra.is_empty() {
            let listed: std::collections::HashSet<String> = tracks.iter().map(|t| t.path.clone()).collect();
            let extra = lib.extra.clone();
            for path in extra.iter().filter(|p| !listed.contains(*p)) {
                let Ok(md) = std::fs::metadata(path) else { continue };
                let (size, mtime) = (md.len(), md.modified().ok().and_then(|m| m.duration_since(UNIX_EPOCH).ok()).map_or(0, |d| d.as_secs() as i64));
                tracks.push(match lib.by_path.get(path).and_then(|i| lib.tracks.get(*i)).or_else(|| known.get(path)) {
                    Some(t) if t.size == size && t.mtime == mtime => t.clone(),
                    _ => Track { path: path.clone(), size, mtime, stage: STAGE_LISTED, ..Default::default() },
                });
            }
        }
        lib.roots = roots;
        let changed = lib.tracks.len() != tracks.len() || tracks.iter().any(|t| t.stage == STAGE_LISTED);
        lib.set_tracks(tracks);
        if changed {
            lib.dirty_since_save = true;
        }
        gen = lib.generation;
        let mut q = sh.queues.lock().unwrap();
        q.clear();
        for (i, t) in lib.tracks.iter().enumerate() {
            match t.stage {
                STAGE_LISTED => q.probe.push_back(Job { idx: i, gen, kind: Kind::Probe, now: false }),
                STAGE_PROBED => q.analyze.push_back(Job { idx: i, gen, kind: Kind::Analyze, now: false }),
                _ => {}
            }
        }
    }
    sh.listing_active.store(false, Ordering::Release);
    sh.cv.notify_all();
    (sh.notify)();
}

fn walk(dir: &Path, out: &mut Vec<(PathBuf, u64, i64)>, count: &AtomicUsize) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    let mut subdirs = Vec::new();
    for e in entries.flatten() {
        let Ok(ft) = e.file_type() else { continue };
        let name = e.file_name();
        if name.to_string_lossy().starts_with('.') {
            continue;
        }
        let p = e.path();
        if ft.is_dir() {
            subdirs.push(p);
        } else if ft.is_file() && is_audio(&p) {
            if let Ok(md) = e.metadata() {
                let mtime = md.modified().ok().and_then(|m| m.duration_since(UNIX_EPOCH).ok()).map_or(0, |d| d.as_secs() as i64);
                out.push((p, md.len(), mtime));
                count.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
    for d in subdirs {
        walk(&d, out, count);
    }
}

fn worker(sh: Arc<Shared>) {
    crate::sys::background_thread();
    loop {
        let job = {
            let mut q = sh.queues.lock().unwrap();
            loop {
                if sh.quit.load(Ordering::Acquire) {
                    return;
                }
                if !sh.paused.load(Ordering::Acquire) {
                    if let Some(j) = q.pop(GIVE_WAY.load(Ordering::Acquire)) {
                        break j;
                    }
                }
                q = sh.cv.wait_timeout(q, Duration::from_secs(2)).unwrap().0;
            }
        };
        let track = {
            let lib = sh.lib.read().unwrap();
            if lib.generation != job.gen {
                continue;
            }
            match lib.tracks.get(job.idx) {
                Some(t) => t.clone(),
                None => continue,
            }
        };
        let expected = if job.kind == Kind::Probe { STAGE_LISTED } else { STAGE_PROBED };
        if track.stage != expected {
            continue;
        }
        sh.busy.fetch_add(1, Ordering::AcqRel);
        let updated = match job.kind {
            Kind::Probe => Some(probe(&sh, track)),
            Kind::Analyze => analyze(track, job.now),
        };
        sh.busy.fetch_sub(1, Ordering::AcqRel);
        let Some(updated) = updated else {
            // it gave way in the middle: first in line later
            sh.queues.lock().unwrap().analyze.push_front(job);
            continue;
        };
        let mut next = None;
        {
            let mut lib = sh.lib.write().unwrap();
            if lib.generation == job.gen {
                if updated.stage == STAGE_PROBED {
                    next = Some(Job { idx: job.idx, gen: job.gen, kind: Kind::Analyze, now: job.now });
                }
                lib.update_track(job.idx, updated);
            }
        }
        if let Some(n) = next {
            let mut q = sh.queues.lock().unwrap();
            if n.now {
                q.now.push_back(n);
            } else {
                q.analyze.push_back(n);
            }
        }
        (sh.notify)();
    }
}

fn probe(sh: &Shared, mut t: Track) -> Track {
    let path = PathBuf::from(&t.path);
    let pic = match super::probe::ffprobe(&mut t, &path) {
        Ok(pic) => pic,
        Err(e) => {
            if let Err(e2) = super::probe::decoder_fallback(&mut t, &path) {
                t.error = Some(format!("{e}; {e2}"));
                t.stage = STAGE_ANALYZED;
                return t;
            }
            None
        }
    };
    t.cover = if t.embedded_pic { super::cover::embedded_bytes(&path, pic).and_then(|b| super::cover::thumbnail(&b)) } else { None };
    if t.cover.is_none() {
        t.cover = path.parent().and_then(|d| sh.folder_covers.get(d));
    }
    t.stage = STAGE_PROBED;
    t
}

/// `None`: it stopped in the middle, because the analysis gives way (never when the track is needed `now`).
fn analyze(mut t: Track, now: bool) -> Option<Track> {
    match super::analyze::analyze(Path::new(&t.path), t.rate, t.channels, &|| !now && GIVE_WAY.load(Ordering::Acquire)) {
        Ok(None) => return None,
        Ok(Some(a)) => {
            t.lufs = a.lufs;
            t.bpm = a.bpm;
        }
        Err(e) => t.error = Some(e),
    }
    t.stage = STAGE_ANALYZED;
    Some(t)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_playing_tracks_are_read_while_it_gives_way() {
        let job = |idx, now| Job { idx, gen: 0, kind: Kind::Analyze, now };
        let mut q = Queues::default();
        q.urgent.push_back(job(1, false));
        q.analyze.push_back(job(2, false));
        q.now.push_back(job(3, true));
        assert_eq!(q.pop(true).map(|j| j.idx), Some(3));
        assert!(q.pop(true).is_none(), "the rest waits");
        assert_eq!((q.pop(false).map(|j| j.idx), q.pop(false).map(|j| j.idx)), (Some(1), Some(2)));
    }

    #[test]
    fn an_analysis_stops_in_the_middle_without_a_result() {
        // 20 s of a quiet 16-bit mono tone
        let samples: Vec<u8> = (0..160_000).flat_map(|i| (((i as f64 * 0.3).sin() * 8000.0) as i16).to_le_bytes()).collect();
        let mut wav = b"RIFF".to_vec();
        wav.extend((36 + samples.len() as u32).to_le_bytes());
        wav.extend(b"WAVEfmt \x10\0\0\0\x01\0\x01\0");
        wav.extend(8000u32.to_le_bytes());
        wav.extend(16000u32.to_le_bytes());
        wav.extend(b"\x02\0\x10\0data");
        wav.extend((samples.len() as u32).to_le_bytes());
        wav.extend(samples);
        let file = std::env::temp_dir().join(format!("tvimp-give-way-{}.wav", std::process::id()));
        std::fs::write(&file, wav).unwrap();
        let read = |stop: &dyn Fn() -> bool| super::super::analyze::analyze(&file, None, None, stop);
        let (stopped, whole) = (read(&|| true), read(&|| false));
        let _ = std::fs::remove_file(&file);
        assert_eq!(stopped, Ok(None));
        assert!(whole.unwrap().unwrap().lufs.is_some());
    }
}
