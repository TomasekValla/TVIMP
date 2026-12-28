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

use super::cover::{FolderCovers, FolderImage};
use super::{is_audio, Library, Track, STAGE_ANALYZED, STAGE_LISTED, STAGE_PROBED};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// The cover image of the track's folder is new or changed.
    Cover,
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
    covers: VecDeque<Job>,
    probe: VecDeque<Job>,
    analyze: VecDeque<Job>,
}

impl Queues {
    fn pop(&mut self, give_way: bool) -> Option<Job> {
        if give_way {
            return self.now.pop_front();
        }
        [&mut self.now, &mut self.urgent, &mut self.covers, &mut self.probe, &mut self.analyze].into_iter().find_map(VecDeque::pop_front)
    }
    fn clear(&mut self) {
        self.now.clear();
        self.urgent.clear();
        self.covers.clear();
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
    /// Folder covers changed that the UI was not told about yet, and when it last was (see `folder_cover`).
    covers_shown: Mutex<(bool, Instant)>,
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
            covers_shown: Mutex::new((false, Instant::now())),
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
        q.urgent.len() + q.covers.len() + q.probe.len() + q.analyze.len()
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
/// a few thousand folders take a few milliseconds. A cover image overwritten in place leaves its folder's time alone,
/// so the images in use are looked at too.
fn watch(sh: Arc<Shared>, ctl: Sender<Ctl>) {
    let stamp = |p: &Path| std::fs::metadata(p).and_then(|m| m.modified()).ok();
    let mut known: HashMap<PathBuf, Option<std::time::SystemTime>> = HashMap::new();
    let mut images: HashMap<PathBuf, Option<FolderImage>> = HashMap::new();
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
        let mut seen_images = HashMap::new();
        for p in folders {
            if let Some(used) = sh.folder_covers.in_use(&p) {
                let file = p.join(&used.name);
                let now = FolderImage::of(&file);
                changed |= *images.get(&file).unwrap_or(&Some(used)) != now;
                seen_images.insert(file, now);
            }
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
        images = seen_images;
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
    super::save_cache(tracks, sh.folder_covers.to_save());
}

fn coordinator(sh: Arc<Shared>, rx: Receiver<Ctl>) {
    let mut cache: Option<HashMap<String, Track>> = None;
    let mut last_save = Instant::now();
    loop {
        match rx.recv_timeout(Duration::from_secs(5)) {
            Ok(Ctl::Rescan(roots)) => {
                // tracks already known (from this session or the cache file) are reused when unchanged
                let mut known = cache.take().unwrap_or_else(|| {
                    let file = super::load_cache();
                    sh.folder_covers.restore(file.folder_covers);
                    file.tracks.into_iter().map(|t| (t.path.clone(), t)).collect()
                });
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
    let mut images = HashMap::new();
    for root in &roots {
        walk(root, &mut files, &mut images, &sh.listing);
    }
    sh.folder_covers.set_listed(images);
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
        let (covers_changed, unread) = folder_covers_now(&sh.folder_covers, &mut tracks);
        lib.roots = roots;
        let changed = covers_changed || lib.tracks.len() != tracks.len() || tracks.iter().any(|t| t.stage == STAGE_LISTED);
        lib.set_tracks(tracks);
        if changed {
            lib.dirty_since_save = true;
        }
        gen = lib.generation;
        let mut q = sh.queues.lock().unwrap();
        q.clear();
        q.covers.extend(unread.into_iter().map(|idx| Job { idx, gen, kind: Kind::Cover, now: false }));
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

/// Gives the tracks that were read before the image their folder has now, where that is known. Returns whether any cover
/// changed, and one track of each folder whose image has to be read (its tracks keep their cover until then).
fn folder_covers_now(covers: &FolderCovers, tracks: &mut [Track]) -> (bool, Vec<usize>) {
    let mut changed = false;
    let mut unread = HashMap::new();
    // the tracks of a folder come one after the other
    let mut last: Option<(PathBuf, Option<Option<String>>)> = None;
    for (i, t) in tracks.iter_mut().enumerate() {
        if t.stage < STAGE_PROBED || !t.uses_folder_cover() {
            continue;
        }
        let Some(dir) = Path::new(&t.path).parent() else { continue };
        if last.as_ref().is_none_or(|(d, _)| d != dir) {
            last = Some((dir.to_path_buf(), covers.known(dir)));
        }
        match &last {
            Some((_, Some(hash))) => changed |= t.set_folder_cover(hash.clone()),
            Some((dir, None)) if !unread.contains_key(dir) => {
                unread.insert(dir.clone(), i);
            }
            _ => {}
        }
    }
    let mut unread: Vec<usize> = unread.into_values().collect();
    unread.sort_unstable();
    (changed, unread)
}

/// Lists the audio files under `dir`, and for every folder its cover image.
fn walk(dir: &Path, out: &mut Vec<(PathBuf, u64, i64)>, images: &mut HashMap<PathBuf, Option<FolderImage>>, count: &AtomicUsize) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    let mut subdirs = Vec::new();
    let mut image: Option<(usize, PathBuf)> = None;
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
        } else if let Some(rank) = super::cover::image_rank(&p) {
            if image.as_ref().is_none_or(|(r, _)| rank < *r) {
                image = Some((rank, p));
            }
        }
    }
    images.insert(dir.to_path_buf(), image.and_then(|(_, p)| FolderImage::of(&p)));
    for d in subdirs {
        walk(&d, out, images, count);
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
        if job.kind == Kind::Cover {
            sh.busy.fetch_add(1, Ordering::AcqRel);
            folder_cover(&sh, &track, job.gen);
            sh.busy.fetch_sub(1, Ordering::AcqRel);
            continue;
        }
        let expected = if job.kind == Kind::Probe { STAGE_LISTED } else { STAGE_PROBED };
        if track.stage != expected {
            continue;
        }
        sh.busy.fetch_add(1, Ordering::AcqRel);
        let updated = match job.kind {
            Kind::Probe => Some(probe(&sh, track)),
            _ => analyze(track, job.now),
        };
        sh.busy.fetch_sub(1, Ordering::AcqRel);
        let Some(mut updated) = updated else {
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
                if job.kind == Kind::Analyze {
                    // the folder's image may have changed in the meantime
                    let now = &lib.tracks[job.idx];
                    (updated.cover, updated.embedded_pic) = (now.cover.clone(), now.embedded_pic);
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

/// Reads the cover image of the track's folder and gives it to all its tracks. A changed cover can be anywhere (cards,
/// queue, player), so the UI shows everything again: at the last one, and once a second while there are many.
fn folder_cover(sh: &Shared, track: &Track, gen: u64) {
    let Some(dir) = Path::new(&track.path).parent() else { return };
    let hash = sh.folder_covers.get(dir);
    let mut lib = sh.lib.write().unwrap();
    // listed again in the meantime: that listing asks for the image itself
    if lib.generation != gen {
        return;
    }
    lib.dirty_since_save = true;
    let changed = lib.set_folder_cover(dir, &hash);
    let more = !sh.queues.lock().unwrap().covers.is_empty();
    let mut shown = sh.covers_shown.lock().unwrap();
    shown.0 |= changed;
    if shown.0 && (!more || shown.1.elapsed() >= Duration::from_secs(1)) {
        *shown = (false, Instant::now());
        lib.rebuilt = true;
        drop(shown);
        drop(lib);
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
                t.cover = path.parent().and_then(|d| sh.folder_covers.get(d));
                t.stage = STAGE_ANALYZED;
                return t;
            }
            None
        }
    };
    t.cover = if t.embedded_pic { super::cover::embedded_bytes(&path, pic).and_then(|b| super::cover::thumbnail(&b)) } else { None };
    if t.cover.is_none() {
        t.set_folder_cover(path.parent().and_then(|d| sh.folder_covers.get(d)));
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

    /// A quiet 16-bit mono tone (8 kHz).
    fn tone(secs: usize) -> Vec<u8> {
        let samples: Vec<u8> = (0..secs * 8000).flat_map(|i| (((i as f64 * 0.3).sin() * 8000.0) as i16).to_le_bytes()).collect();
        let mut wav = b"RIFF".to_vec();
        wav.extend((36 + samples.len() as u32).to_le_bytes());
        wav.extend(b"WAVEfmt \x10\0\0\0\x01\0\x01\0");
        wav.extend(8000u32.to_le_bytes());
        wav.extend(16000u32.to_le_bytes());
        wav.extend(b"\x02\0\x10\0data");
        wav.extend((samples.len() as u32).to_le_bytes());
        wav.extend(samples);
        wav
    }

    #[test]
    fn an_analysis_stops_in_the_middle_without_a_result() {
        let file = std::env::temp_dir().join(format!("tvimp-give-way-{}.wav", std::process::id()));
        std::fs::write(&file, tone(20)).unwrap();
        let read = |stop: &dyn Fn() -> bool| super::super::analyze::analyze(&file, None, None, stop);
        let (stopped, whole) = (read(&|| true), read(&|| false));
        let _ = std::fs::remove_file(&file);
        assert_eq!(stopped, Ok(None));
        assert!(whole.unwrap().unwrap().lufs.is_some());
    }

    /// The colour (red, green or blue) of a track's cover once the scanner is done; `None` = no cover.
    fn cover_when_done(s: &Scanner, file: &Path, wanted: Option<usize>) -> Option<usize> {
        let started = Instant::now();
        loop {
            std::thread::sleep(Duration::from_millis(20));
            let hash = {
                let lib = s.shared.lib.read().unwrap();
                let track = lib.by_path.get(&*file.to_string_lossy()).map(|i| &lib.tracks[*i]);
                track.filter(|t| t.stage == STAGE_ANALYZED).map(|t| t.cover.clone())
            };
            let colour = hash.clone().flatten().map(|h| {
                let px = image::open(crate::library::cover::thumb_path(&h)).unwrap().to_rgb8().get_pixel(5, 5).0;
                (0..3).max_by_key(|c| px[*c]).unwrap()
            });
            if (hash.is_some() && colour == wanted) || started.elapsed() > Duration::from_secs(30) {
                return colour;
            }
        }
    }

    #[test]
    fn a_folder_image_is_noticed_when_it_comes_changes_and_goes() {
        const RED: usize = 0;
        const GREEN: usize = 1;
        const BLUE: usize = 2;
        let dir = std::env::temp_dir().join(format!("tvimp-folder-cover-{}", std::process::id()));
        let album = dir.join("Album");
        std::fs::create_dir_all(&album).unwrap();
        let picture = |file: &Path, colour: usize| {
            let mut px = [20u8; 3];
            px[colour] = 230;
            image::RgbImage::from_pixel(300, 300, image::Rgb(px)).save(file).unwrap();
        };
        let (song, cover) = (album.join("song.wav"), album.join("cover.jpg"));
        std::fs::write(&song, tone(1)).unwrap();
        // a song with its own picture (without ffmpeg this part is skipped)
        let own = album.join("own.flac");
        let has_own = crate::sys::ffmpeg().is_some_and(|ffmpeg| {
            let green = dir.join("green.png");
            picture(&green, GREEN);
            let mut cmd = crate::sys::quiet(ffmpeg);
            cmd.args(["-v", "error", "-y", "-i"]).arg(&song).arg("-i").arg(&green);
            cmd.args(["-map", "0:a", "-map", "1:v", "-c:v", "copy", "-disposition:v", "attached_pic"]).arg(&own);
            cmd.status().is_ok_and(|s| s.success())
        });
        let check = |s: &Scanner, wanted: Option<usize>, what: &str| {
            assert_eq!(cover_when_done(s, &song, wanted), wanted, "{what}");
            if has_own {
                assert_eq!(cover_when_done(s, &own, Some(GREEN)), Some(GREEN), "{what}: the embedded picture stays");
            }
        };

        let roots = vec![dir.clone()];
        let s = Scanner::start(roots.clone(), Arc::new(|| {}));
        check(&s, None, "no image yet");
        // a value no analysis gives: it is gone if the song is read again
        for t in &mut s.shared.lib.write().unwrap().tracks {
            t.lufs = Some(-99.0);
        }
        picture(&cover, RED);
        s.rescan(roots.clone());
        check(&s, Some(RED), "added");
        picture(&cover, BLUE);
        s.rescan(roots.clone());
        check(&s, Some(BLUE), "replaced");
        s.shutdown();

        picture(&cover, RED);
        let s = Scanner::start(roots.clone(), Arc::new(|| {}));
        check(&s, Some(RED), "replaced while TVIMP was closed");
        std::fs::remove_file(&cover).unwrap();
        s.rescan(roots);
        check(&s, None, "removed");
        assert!(s.shared.lib.read().unwrap().tracks.iter().all(|t| t.lufs == Some(-99.0)), "no song was read again");
        s.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(crate::paths::cache_dir());
    }
}
