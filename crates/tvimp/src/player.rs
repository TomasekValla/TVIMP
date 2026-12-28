//! Playback: the queue (shuffle, repeat), the audio engine from naTiVeFS, the now-playing views and the output
//! indicator. Lives on the UI thread.

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;

use slint::{ComponentHandle, Image, Model, ModelRc, SharedString, VecModel};
use tvimp_audio::decode::Decoder;
use tvimp_audio::dsp::Params;
use tvimp_audio::engine::{Event, OutputSettings, OutputStatus, PauseBehavior, Player};
use tvimp_audio::output::{Fidelity, ShareMode};

use crate::library::{fmt_duration, Track};
use crate::{MainWindow, QueueItem, QueueSlot};

thread_local! {
    static PLAYER: RefCell<Option<Rc<RefCell<Playback>>>> = const { RefCell::new(None) };
}

pub fn get() -> Option<Rc<RefCell<Playback>>> {
    PLAYER.with(|p| p.borrow().clone())
}

pub struct Playback {
    ui: slint::Weak<MainWindow>,
    /// Tracks in queue order.
    pub queue: Vec<usize>,
    /// Paths of `queue` (indices change when the library is rescanned).
    pub queue_paths: Vec<String>,
    pub current_path: Option<String>,
    /// Play order: indices into `queue` (shuffled or not).
    pub order: Vec<usize>,
    /// Position in `order`.
    pub pos: Option<usize>,
    pub current: Option<usize>,
    engine: Option<Player>,
    /// Engine events of older players are ignored.
    generation: u64,
    pub status: Option<OutputStatus>,
    tick: slint::Timer,
    /// Up next: every row, and the recycled slots showing the rows on screen (`q-rows-needed`)
    queue_items: Vec<QueueItem>,
    /// The cover (its hash) of each of `queue_items`.
    queue_covers: Vec<Option<String>>,
    queue_model: Rc<VecModel<QueueSlot>>,
    q_rows: (i32, i32),
    /// Sound deck + EQ (all neutral by default).
    pub params: Params,
    pub norm_db: f64,
    pub muted: bool,
    /// Where the next load starts: (the track it belongs to, seconds). Another track starts at its beginning (the
    /// place kept from the last session belongs to that session's track only).
    pub pending_seek: Option<(usize, f64)>,
    /// The listening history: seconds listened to the current track, the last tick, when it started (see `log_listen`).
    listened: f64,
    listen_tick: Option<std::time::Instant>,
    listen_started: i64,
    /// The next track handed to the engine for a gapless / crossfaded change: (tag, position in `order`).
    queued: Option<(u64, usize)>,
    queue_tag: u64,
    big_cover: Option<(usize, Image)>,
    /// The playing track's cover (its hash) when it was last shown.
    np_cover: Option<String>,
    error_count: u32,
    /// Stop when the current track ends (the next one waits, paused).
    pub stop_after: bool,
    /// A seek just asked for: the bar shows it until the engine reports a position near it (no jump back and forth).
    seek_hold: Option<(f64, std::time::Instant)>,
    /// The queued next track's crossfade length (0: none; it needs the same sample rate as the current one).
    queued_xf: f64,
    /// A crossfade running: the track it comes from (length, title) and its length.
    xf: Option<XfView>,
    /// This load was counted as a play (play history).
    counted: bool,
    /// The sleep timer: when it pauses.
    sleep_until: Option<std::time::Instant>,
    sleep: slint::Timer,
}

/// The crossfade the bar and the full-screen cards show: the engine moved on to the new track when it started.
#[derive(Clone)]
struct XfView {
    prev_dur: f64,
    secs: f64,
    prev_title: String,
}

pub fn init(ui: &MainWindow) {
    let pb = Rc::new(RefCell::new(Playback {
        ui: ui.as_weak(),
        queue: Vec::new(),
        queue_paths: Vec::new(),
        current_path: None,
        order: Vec::new(),
        pos: None,
        current: None,
        engine: None,
        generation: 0,
        status: None,
        tick: slint::Timer::default(),
        queue_items: Vec::new(),
        queue_covers: Vec::new(),
        queue_model: Rc::new(VecModel::default()),
        q_rows: (0, 24),
        params: Params::default(),
        norm_db: 0.0,
        muted: false,
        pending_seek: None,
        listened: 0.0,
        listen_tick: None,
        listen_started: 0,
        queued: None,
        queue_tag: 0,
        big_cover: None,
        np_cover: None,
        error_count: 0,
        stop_after: false,
        seek_hold: None,
        queued_xf: 0.0,
        xf: None,
        counted: false,
        sleep_until: None,
        sleep: slint::Timer::default(),
    }));
    ui.set_queue_slots(ModelRc::from(pb.borrow().queue_model.clone()));
    ui.on_q_rows_needed(|first, last| {
        if let Some(pb) = get() {
            if let Ok(mut p) = pb.try_borrow_mut() {
                p.q_rows = (first, last);
                p.fill_queue_slots();
            }
        }
    });
    if let Some(app) = crate::ui::app() {
        let a = app.borrow();
        ui.set_shuffle(a.cfg.shuffle);
        ui.set_repeat(a.cfg.repeat);
        ui.set_volume(a.cfg.volume as f32);
    }
    PLAYER.with(|p| *p.borrow_mut() = Some(pb.clone()));
    wire(ui);
    crate::output::wire(ui);
    sync_output_props();
    pb.borrow_mut().sync_volume();
    update_output_idle(&pb.borrow());
    pb.borrow_mut().restore();
}

fn cfg<R>(f: impl FnOnce(&crate::config::Config) -> R) -> Option<R> {
    crate::ui::app().map(|a| f(&a.borrow().cfg))
}

fn cfg_mut(f: impl FnOnce(&mut crate::config::Config)) {
    if let Some(a) = crate::ui::app() {
        let mut a = a.borrow_mut();
        f(&mut a.cfg);
        a.cfg.save();
    }
}

fn track(i: usize) -> Option<Track> {
    let app = crate::ui::app()?;
    let a = app.borrow();
    let lib = a.scanner.shared.lib.read().unwrap();
    lib.tracks.get(i).cloned()
}

fn paths_of(tracks: &[usize]) -> Vec<String> {
    let Some(app) = crate::ui::app() else { return Vec::new() };
    let a = app.borrow();
    let lib = a.scanner.shared.lib.read().unwrap();
    tracks.iter().map(|t| lib.tracks.get(*t).map(|x| x.path.clone()).unwrap_or_default()).collect()
}

fn shuffled(n: usize, first: Option<usize>) -> Vec<usize> {
    // xorshift seeded from the clock: good enough for a play order
    let mut s = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0x9e37_79b9, |d| d.as_nanos() as u64) | 1;
    let mut v: Vec<usize> = (0..n).collect();
    for i in (1..n).rev() {
        s ^= s << 13;
        s ^= s >> 7;
        s ^= s << 17;
        v.swap(i, (s % (i as u64 + 1)) as usize);
    }
    if let Some(f) = first {
        if let Some(p) = v.iter().position(|x| *x == f) {
            v.swap(0, p);
        }
    }
    v
}

/// Smart shuffle: the same artist never plays twice in a row while another one can go between (a plain random order
/// often puts two tracks of one album side by side). `key` 0 = unknown artist, never counted as the same.
fn spread(order: &mut [usize], key: impl Fn(usize) -> u64) {
    for i in 1..order.len() {
        let prev = key(order[i - 1]);
        if prev == 0 || key(order[i]) != prev {
            continue;
        }
        // the nearest later track by someone else takes this place
        if let Some(j) = (i + 1..order.len()).find(|j| key(order[*j]) != prev) {
            order[i..=j].rotate_right(1);
        }
    }
}

/// The first artist of every track, as a number (for `spread`).
fn artist_keys(queue: &[usize]) -> Vec<u64> {
    let Some(app) = crate::ui::app() else { return vec![0; queue.len()] };
    let a = app.borrow();
    let lib = a.scanner.shared.lib.read().unwrap();
    queue
        .iter()
        .map(|t| {
            let Some(tr) = lib.tracks.get(*t) else { return 0 };
            let artist = tr.display_artist().to_lowercase();
            let first = artist.split([',', '&', ';', '/']).next().unwrap_or("").split(" feat").next().unwrap_or("").trim().to_string();
            if first.is_empty() {
                return 0;
            }
            let mut h: u64 = 0xcbf2_9ce4_8422_2325;
            for b in first.bytes() {
                h = (h ^ b as u64).wrapping_mul(0x0100_0000_01b3);
            }
            h | 1
        })
        .collect()
}

impl Playback {
    /// A shuffled play order of the whole queue (`first` plays first), artists spread out.
    fn shuffled_order(&self, first: Option<usize>) -> Vec<usize> {
        let mut v = shuffled(self.queue.len(), first);
        let keys = artist_keys(&self.queue);
        let start = usize::from(first.is_some());
        spread(&mut v[start.min(self.queue.len())..], |q| keys[q]);
        if first.is_some() && v.len() > 1 && keys[v[0]] != 0 && keys[v[1]] == keys[v[0]] {
            spread(&mut v, |q| keys[q]);
        }
        v
    }

    /// The current track leaves (another one, or the app closes): what was listened of it goes into the history.
    pub fn log_listen(&mut self) {
        let secs = std::mem::take(&mut self.listened);
        self.listen_tick = None;
        let started = std::mem::replace(&mut self.listen_started, crate::stats::now_secs() as i64);
        if secs < 5.0 {
            return;
        }
        let Some(tr) = self.current.and_then(track) else { return };
        crate::history::append(&crate::history::Listen {
            t: if started > 0 { started } else { crate::stats::now_secs() as i64 - secs as i64 },
            tz: crate::history::tz_minutes(),
            path: tr.path.clone(),
            title: tr.display_title(),
            artist: tr.display_artist(),
            album: tr.album.clone().unwrap_or_default(),
            genre: tr.display_genre().unwrap_or_default(),
            secs: (secs * 10.0).round() / 10.0,
            len: tr.duration.unwrap_or(0.0),
            done: self.counted,
        });
    }

    fn ui(&self) -> Option<MainWindow> {
        self.ui.upgrade()
    }

    fn shuffle_on(&self) -> bool {
        self.ui().is_some_and(|u| u.get_shuffle())
    }

    /// Replaces the queue and starts at `start` (an index into `tracks`).
    pub fn play_list(&mut self, tracks: Vec<usize>, start: usize, force_shuffle: Option<bool>) {
        // the quality filter: what does not pass never plays (the start moves to the next track that does)
        let (tracks, start) = {
            let q = crate::ui::app().map(|a| a.borrow().cfg.quality.clone()).unwrap_or_default();
            if q.active() {
                let pass = |t: &usize| track(*t).is_some_and(|tr| q.passes(&tr));
                let start = tracks.iter().take(start).filter(|t| pass(t)).count();
                (tracks.into_iter().filter(pass).collect::<Vec<_>>(), start)
            } else {
                (tracks, start)
            }
        };
        if tracks.is_empty() {
            return;
        }
        if let Some(s) = force_shuffle {
            if let Some(ui) = self.ui() {
                ui.set_shuffle(s);
            }
            cfg_mut(|c| c.shuffle = s);
        }
        let start = start.min(tracks.len() - 1);
        self.queue_paths = paths_of(&tracks);
        self.queue = tracks;
        self.order = if self.shuffle_on() { self.shuffled_order(Some(start)) } else { (0..self.queue.len()).collect() };
        let pos = self.order.iter().position(|q| *q == start).unwrap_or(0);
        self.start_at(pos);
    }

    pub fn enqueue(&mut self, tracks: &[usize], next: bool) {
        if self.pos.is_none() {
            self.play_list(tracks.to_vec(), 0, None);
            return;
        }
        let base = self.queue.len();
        self.queue.extend_from_slice(tracks);
        self.queue_paths.extend(paths_of(tracks));
        let new: Vec<usize> = (base..self.queue.len()).collect();
        let at = if next { self.pos.map_or(0, |p| p + 1) } else { self.order.len() };
        self.order.splice(at..at, new);
        self.refresh_queue();
        self.queue_upcoming();
    }

    fn start_at(&mut self, pos: usize) {
        let Some(&q) = self.order.get(pos) else { return };
        self.pos = Some(pos);
        let t = self.queue[q];
        self.load(t, true);
    }

    fn load(&mut self, t: usize, autoplay: bool) {
        let Some(tr) = track(t) else { return };
        self.log_listen();
        self.end_xf();
        self.generation += 1;
        let gen = self.generation;
        // the old one closes here, except in Bit-perfect: there the next song takes over the open device when it can
        // play on it as it is. A DAC that locks on again for every song may fade in and swallow its start.
        let kept = self.engine.take().filter(|_| autoplay && crate::output::bit_perfect());
        self.status = None;
        self.current = Some(t);
        self.current_path = Some(tr.path.clone());
        self.counted = false;
        self.norm_db = norm_db_for(loudness(t, &tr), cfg(|c| c.target_lufs).unwrap_or(-14.0));
        if let Some(app) = crate::ui::app() {
            app.borrow_mut().set_playing(Some(t));
        }
        self.show_track(t, &tr);
        let path = PathBuf::from(&tr.path);
        match open_decoder(&path) {
            Ok(dec) => {
                // this track's sound (its own or the global one) before the first samples
                crate::sound::track_changed(&tr.path, tr.bpm.map(|b| b as f64), dec.info().rate);
                if let Some(snd) = crate::sound::get() {
                    self.params = snd.borrow().params();
                }
                crate::fullscreen::track_changed(dec.info().rate, tr.bpm.map(|b| b as f64));
                let settings = output_settings();
                let sink: tvimp_audio::engine::EventSink = Box::new(move |e| {
                    let _ = slint::invoke_from_event_loop(move || on_event(gen, e));
                });
                let p = match kept {
                    Some(p) if p.can_switch(&dec) => {
                        self.queue_tag += 1;
                        p.switch_to(tvimp_audio::engine::Next { decoder: dec, tag: self.queue_tag, crossfade_frames: 0, norm_db: 0.0 }, sink);
                        p
                    }
                    old => {
                        drop(old);
                        Player::new(dec, settings, sink)
                    }
                };
                p.set_loop(self.ui().is_some_and(|u| u.get_repeat() == 2));
                self.engine = Some(p);
                self.apply_dsp();
                if let (Some((for_t, s)), Some(e)) = (self.pending_seek.take(), &self.engine) {
                    if for_t == t {
                        e.seek((s.max(0.0) * e.info().rate as f64) as u64);
                    }
                }
                if autoplay {
                    if let Some(e) = &self.engine {
                        e.play();
                    }
                }
                self.error_count = 0;
                self.queued = None;
                self.queue_upcoming();
                self.save_resume();
            }
            Err(e) => {
                toast(&format!("Cannot play {}: {e}", tr.file_name()));
                self.error_count += 1;
                // skip unplayable files, but do not spin through a whole broken queue
                if self.error_count < 5 {
                    let weak = self.ui.clone();
                    slint::Timer::single_shot(Duration::from_millis(300), move || {
                        let _ = weak;
                        if let Some(pb) = get() {
                            pb.borrow_mut().next(false);
                        }
                    });
                }
            }
        }
        self.refresh_queue();
        self.start_tick();
        crate::integrations::track_changed(t, &tr);
    }

    fn show_track(&mut self, t: usize, tr: &Track) {
        let Some(ui) = self.ui() else { return };
        // the card cross-fades from the old track (cover, title, badges; 0.5 s)
        if ui.get_has_track() && ui.get_np().id != t as i32 {
            ui.set_np_old(ui.get_np());
            ui.set_np_old_cover(ui.get_np_cover());
            ui.set_np_old_has_cover(ui.get_np_has_cover());
            ui.set_np_fade_ms(0);
            ui.set_np_swap(true);
            let weak = ui.as_weak();
            slint::Timer::single_shot(Duration::from_millis(40), move || {
                if let Some(ui) = weak.upgrade() {
                    ui.set_np_fade_ms(500);
                    ui.set_np_swap(false);
                }
            });
        }
        // their loudness, also while the full screen keeps the analysis waiting
        let next = self.upcoming().and_then(|p| self.order.get(p)).and_then(|q| self.queue.get(*q)).copied();
        if let Some(app) = crate::ui::app() {
            app.borrow().scanner.need(&[Some(t), next].into_iter().flatten().collect::<Vec<_>>());
        }
        crate::lyrics::track_changed(&tr.path);
        ui.set_np_loved(crate::stats::loved(&tr.path));
        if let Some(app) = crate::ui::app() {
            let a = app.borrow();
            let lib = a.scanner.shared.lib.read().unwrap();
            ui.set_np(crate::ui::make_item(&lib, t, 0, true, false));
        }
        ui.set_has_track(true);
        ui.set_total(tr.duration.map(fmt_duration).unwrap_or_else(|| "0:00".into()).into());
        ui.set_total_secs(tr.duration.unwrap_or(0.0) as f32);
        ui.set_elapsed("0:00".into());
        ui.set_position(0.0);
        self.show_cover(t, tr);
    }

    /// The playing track's cover: the thumbnail first, the big one when decoded.
    fn show_cover(&mut self, t: usize, tr: &Track) {
        let Some(ui) = self.ui() else { return };
        self.np_cover = tr.cover.clone();
        let thumb = tr.cover.as_ref().and_then(|h| crate::ui::with_covers(|c| c.get(h)).flatten());
        ui.set_np_has_cover(thumb.is_some());
        ui.set_np_cover(thumb.unwrap_or_default());
        self.big_cover = None;
        let (path, embedded, has_cover) = (PathBuf::from(&tr.path), tr.embedded_pic, tr.cover.is_some());
        if has_cover {
            std::thread::spawn(move || {
                let img = crate::library::cover::large(&path, embedded, 720);
                let buf = img.map(|i| slint::SharedPixelBuffer::<slint::Rgba8Pixel>::clone_from_slice(i.as_raw(), i.width(), i.height()));
                let _ = slint::invoke_from_event_loop(move || {
                    let Some(pb) = get() else { return };
                    let mut pb = pb.borrow_mut();
                    if pb.current != Some(t) {
                        return;
                    }
                    if let Some(b) = buf {
                        let img = Image::from_rgba8(b);
                        if let Some(ui) = pb.ui() {
                            ui.set_np_cover(img.clone());
                            ui.set_np_has_cover(true);
                        }
                        pb.big_cover = Some((t, img));
                    }
                });
            });
        }
    }

    /// The position in `order` that plays after the current one (repeat one: none, the engine loops).
    fn upcoming(&self) -> Option<usize> {
        let pos = self.pos?;
        let repeat = self.ui().map_or(0, |u| u.get_repeat());
        if repeat == 2 {
            None
        } else if pos + 1 < self.order.len() {
            Some(pos + 1)
        } else if repeat == 1 && !self.order.is_empty() {
            Some(0)
        } else {
            None
        }
    }

    /// Hands the next track to the engine so it follows without a gap (or crossfaded in Normal mode). Formats the
    /// built-in decoder cannot read, and other sample rates, still change with a short gap (new player).
    pub fn queue_upcoming(&mut self) {
        let Some(e) = &self.engine else { return };
        // "stop after this track": nothing joins on
        if self.stop_after {
            e.queue_next(None);
            self.queued = None;
            return;
        }
        let gapless = cfg(|c| c.gapless).unwrap_or(true);
        let xf_secs = if crate::output::bit_perfect() { 0.0 } else { cfg(|c| c.crossfade_secs).unwrap_or(0.0) };
        let next = if gapless || xf_secs > 0.0 { self.upcoming() } else { None };
        let Some(np) = next else {
            e.queue_next(None);
            self.queued = None;
            return;
        };
        let t = self.queue[self.order[np]];
        let (Some(tr), cur) = (track(t), self.current.and_then(track)) else { return };
        let Ok(dec) = Decoder::open_path(std::path::Path::new(&tr.path)) else {
            e.queue_next(None);
            self.queued = None;
            return;
        };
        // "smart" crossfade: one album plays gaplessly even with crossfade on
        let same_album = cur.as_ref().is_some_and(|c| {
            c.album.is_some() && c.album == tr.album && std::path::Path::new(&c.path).parent() == std::path::Path::new(&tr.path).parent()
        });
        let smart = cfg(|c| c.crossfade_smart).unwrap_or(true);
        // in frames of the stream that plays now (the engine fades over the end of the current track)
        let xf = if xf_secs > 0.0 && !(smart && same_album) { (xf_secs * e.info().rate as f64) as u64 } else { 0 };
        // the engine crossfades tracks with the same channel layout (mono counts as stereo); another sample rate is
        // converted in Normal mode (bit-perfect has no crossfade at all)
        let (di, ei) = (dec.info(), e.info());
        let ch = |c: u16| if c == 1 { 2 } else { c };
        let rate_ok = di.rate == ei.rate || !crate::output::bit_perfect();
        self.queued_xf = if xf > 0 && rate_ok && ch(di.channels as u16) == ch(ei.channels as u16) { xf_secs } else { 0.0 };
        self.queue_tag += 1;
        let tag = self.queue_tag;
        self.queued = Some((tag, np));
        // its normalization goes with it: the engine switches exactly where it starts
        let norm_db = if crate::output::bit_perfect() || !cfg(|c| c.normalize).unwrap_or(true) {
            0.0
        } else {
            norm_db_for(loudness(t, &tr), cfg(|c| c.target_lufs).unwrap_or(-14.0))
        };
        e.queue_next(Some(tvimp_audio::engine::Next { decoder: dec, tag, crossfade_frames: xf, norm_db }));
    }

    /// The engine moved on to the queued track by itself.
    fn advanced(&mut self, tag: u64) {
        let Some((qt, np)) = self.queued else { return };
        if qt != tag || np >= self.order.len() {
            return;
        }
        self.queued = None;
        // a crossfade: the old track's card stays while the new one rolls in, the bar shows both in a row
        let xf_secs = std::mem::take(&mut self.queued_xf);
        let prev_dur = self.current.and_then(track).and_then(|p| p.duration).unwrap_or(0.0);
        if xf_secs > 0.0 && prev_dur > xf_secs {
            if let Some(ui) = self.ui() {
                let old = ui.get_np();
                ui.set_prev_np(old.clone());
                ui.set_prev_np_cover(ui.get_np_cover());
                ui.set_prev_np_has_cover(ui.get_np_has_cover());
                ui.set_xf_secs(xf_secs as f32);
                ui.set_xf_anim_ms((xf_secs * 1000.0) as i32);
                ui.set_xf_going(true);
                self.xf = Some(XfView { prev_dur, secs: xf_secs, prev_title: old.title.to_string() });
            }
        }
        self.log_listen();
        self.pos = Some(np);
        let t = self.queue[self.order[np]];
        let Some(tr) = track(t) else { return };
        self.current = Some(t);
        self.current_path = Some(tr.path.clone());
        self.norm_db = norm_db_for(loudness(t, &tr), cfg(|c| c.target_lufs).unwrap_or(-14.0));
        if let Some(app) = crate::ui::app() {
            app.borrow_mut().set_playing(Some(t));
        }
        self.show_track(t, &tr);
        let rate = self.engine.as_ref().map_or(44100, |e| e.info().rate);
        crate::sound::track_changed(&tr.path, tr.bpm.map(|b| b as f64), rate);
        if let Some(snd) = crate::sound::get() {
            self.params = snd.borrow().params();
        }
        crate::fullscreen::track_changed(rate, tr.bpm.map(|b| b as f64));
        self.apply_dsp();
        self.refresh_queue();
        crate::integrations::track_changed(t, &tr);
        self.queue_upcoming();
        // the bar shows the crossfade from its first moment (and keeps ticking through it)
        self.start_tick();
        self.update_time();
        self.update_output();
    }

    /// While a crossfade runs (`p` = the new track's time, `d` its length): both tracks in a row on the bar, the old
    /// track's time until half the overlap, then the new one's. False once it is over.
    fn show_xf(&self, ui: &MainWindow, p: f64, d: f64) -> bool {
        let Some(x) = &self.xf else { return false };
        if p >= x.secs || d <= 0.0 {
            return false;
        }
        let start_b = x.prev_dur - x.secs;
        let total = x.prev_dur + d - x.secs;
        ui.set_xf_total_secs(total as f32);
        ui.set_xf_start_secs(start_b as f32);
        ui.set_xf_a((start_b / total) as f32);
        ui.set_xf_b((x.prev_dur / total) as f32);
        ui.set_xf_pos(((start_b + p) / total) as f32);
        ui.set_xf_title_a(x.prev_title.clone().into());
        ui.set_xf_title_b(ui.get_np().title);
        ui.set_xf_label(format!("Crossfade \u{00b7} {} s", (x.secs - p).ceil().max(1.0) as i64).into());
        ui.set_xf_active(true);
        // the single-track view meanwhile is the old track's (the bar shrinks from there)
        ui.set_position(((start_b + p) / x.prev_dur) as f32);
        if p < x.secs / 2.0 {
            ui.set_elapsed(fmt_duration(start_b + p).into());
            ui.set_total(fmt_duration(x.prev_dur).into());
        } else {
            ui.set_elapsed(fmt_duration(p).into());
            ui.set_total(fmt_duration(d).into());
        }
        ui.set_total_secs(d as f32);
        true
    }

    /// The crossfade view ends: the bar widens to the new track, the cards settle (instantly: the swap is done, or
    /// another track was loaded).
    fn end_xf(&mut self) {
        if self.xf.take().is_none() {
            return;
        }
        if let Some(ui) = self.ui() {
            ui.set_xf_back_ms(0);
            ui.set_xf_anim_ms(0);
            ui.set_xf_going(false);
            ui.set_xf_active(false);
            let d = self.duration_secs();
            ui.set_total(fmt_duration(d).into());
            ui.set_total_secs(d as f32);
        }
    }

    /// A click on the bar while it shows both tracks: before the overlap = the old track at that time, after it (or
    /// in it) = the new one. Returns false when the bar shows one track.
    fn seek_in_xf(&mut self, f: f64) -> bool {
        let Some(x) = self.xf.clone() else { return false };
        let d = self.duration_secs();
        let start_b = x.prev_dur - x.secs;
        let c = f.clamp(0.0, 1.0) * (x.prev_dur + d - x.secs);
        let Some(pos) = self.pos else { return false };
        if c < start_b {
            // back into the old track: load it again at that time (the crossfade comes again at its end)
            let Some(prev) = pos.checked_sub(1) else { return false };
            self.end_xf();
            if let Some(q) = self.order.get(prev) {
                self.pending_seek = self.queue.get(*q).map(|t| (*t, c));
            }
            self.start_at(prev);
        } else {
            // the new track at that time, loaded fresh (the engine is still mixing the old one in)
            self.end_xf();
            if let Some(q) = self.order.get(pos) {
                self.pending_seek = self.queue.get(*q).map(|t| (*t, c - start_b));
            }
            self.start_at(pos);
        }
        true
    }

    /// Test harness: the place in the queue, seconds, inside a crossfade, the engine's rate, sent bit-perfect.
    pub fn probe(&self) -> (Option<usize>, f64, bool, u32, bool) {
        let rate = self.engine.as_ref().map_or(0, |e| e.info().rate);
        let exact = self.status.as_ref().is_some_and(|s| s.fidelity == Fidelity::BitPerfect);
        (self.pos, self.position_secs(), self.xf.is_some(), rate, exact)
    }

    /// Test harness: the crossfade bookkeeping in one line.
    pub fn xf_debug(&self) -> String {
        format!(
            "pos {:?} queued {:?} queued_xf {:.1} xf {} p {:.1} d {:.1} playing {} engine {}",
            self.pos,
            self.queued,
            self.queued_xf,
            self.xf.is_some(),
            self.position_secs(),
            self.duration_secs(),
            self.is_playing(),
            self.engine.is_some()
        )
    }

    /// Remembers the queue, the place in it and the time (read back at the next start).
    pub fn save_resume(&self) {
        let Some(pos) = self.pos else { return };
        let r = crate::config::Resume { paths: self.queue_paths.clone(), order: self.order.clone(), pos, secs: self.position_secs() };
        if let Some(a) = crate::ui::app() {
            if let Ok(mut a) = a.try_borrow_mut() {
                a.cfg.resume = Some(r);
            }
        }
    }

    /// Shows the track playback stopped at, paused at its time; the device opens on play, not at start.
    pub fn restore(&mut self) {
        if self.pos.is_some() {
            return;
        }
        let Some(r) = cfg(|c| c.resume.clone()).flatten() else { return };
        let Some(app) = crate::ui::app() else { return };
        let mut found: Vec<Option<usize>> = {
            let a = app.borrow();
            let lib = a.scanner.shared.lib.read().unwrap();
            r.paths.iter().map(|p| lib.by_path.get(p).copied()).collect()
        };
        // files from outside the library folders (opened from Explorer) join it again while they exist
        let roots = app.borrow().cfg.roots.clone();
        let outside: Vec<(usize, std::path::PathBuf)> = found
            .iter()
            .enumerate()
            .filter(|(i, f)| {
                let p = std::path::Path::new(&r.paths[*i]);
                f.is_none() && !roots.iter().any(|root| p.starts_with(root)) && p.is_file()
            })
            .map(|(i, _)| (i, std::path::PathBuf::from(&r.paths[i])))
            .collect();
        if !outside.is_empty() {
            let files: Vec<std::path::PathBuf> = outside.iter().map(|(_, p)| p.clone()).collect();
            let got = app.borrow().scanner.add_files(&files);
            if got.len() == outside.len() {
                for ((i, _), t) in outside.iter().zip(got) {
                    found[*i] = Some(t);
                }
            }
        }
        // the queue without files that are gone; the order and the place follow
        let mut new_index = vec![None; found.len()];
        let mut queue = Vec::new();
        let mut paths = Vec::new();
        for (i, t) in found.iter().enumerate() {
            if let Some(t) = t {
                new_index[i] = Some(queue.len());
                queue.push(*t);
                paths.push(r.paths[i].clone());
            }
        }
        if queue.is_empty() {
            return;
        }
        let cur_q = r.order.get(r.pos).and_then(|q| new_index.get(*q).copied().flatten());
        let order: Vec<usize> = r.order.iter().filter_map(|q| new_index.get(*q).copied().flatten()).collect();
        let pos = cur_q.and_then(|q| order.iter().position(|x| *x == q)).unwrap_or(0);
        self.queue = queue;
        self.queue_paths = paths;
        self.order = order;
        self.pos = Some(pos);
        let t = self.queue[self.order[pos]];
        let Some(tr) = track(t) else { return };
        self.current = Some(t);
        self.current_path = Some(tr.path.clone());
        app.borrow_mut().set_playing(Some(t));
        self.show_track(t, &tr);
        let d = tr.duration.unwrap_or(0.0);
        let secs = if d > 0.0 && r.secs > d - 3.0 { 0.0 } else { r.secs };
        self.pending_seek = (secs > 1.0).then_some((t, secs));
        if let Some(ui) = self.ui() {
            ui.set_playing(false);
            ui.set_elapsed(fmt_duration(secs).into());
            ui.set_position(if d > 0.0 { (secs / d) as f32 } else { 0.0 });
        }
        self.refresh_queue();
    }

    /// The current track ended with "stop after this track" on: the next one waits, paused.
    fn stopped_after(&mut self) {
        self.stop_after = false;
        self.engine = None;
        if let Some(ui) = self.ui() {
            ui.set_playing(false);
            ui.set_stop_after(false);
        }
        if let Some(pos) = self.pos {
            if pos + 1 < self.order.len() {
                self.pos = Some(pos + 1);
                let t = self.queue[self.order[pos + 1]];
                if let Some(tr) = track(t) {
                    self.current = Some(t);
                    self.current_path = Some(tr.path.clone());
                    if let Some(app) = crate::ui::app() {
                        app.borrow_mut().set_playing(Some(t));
                    }
                    self.show_track(t, &tr);
                }
                self.refresh_queue();
            }
        }
        toast("Stopped after the track, as asked");
    }

    pub fn set_stop_after(&mut self, on: bool) {
        self.stop_after = on;
        if let Some(ui) = self.ui() {
            ui.set_stop_after(on);
        }
        self.sleep_check();
        // the next track must not be joined on gaplessly (or must be again)
        self.queue_upcoming();
    }

    /// Sleep timer: pauses after `minutes` (0 = off).
    pub fn set_sleep(&mut self, minutes: u64) {
        self.sleep.stop();
        self.sleep_until = None;
        if minutes > 0 {
            self.sleep_until = Some(std::time::Instant::now() + Duration::from_secs(minutes * 60));
            self.sleep.start(slint::TimerMode::Repeated, Duration::from_secs(5), || {
                if let Some(pb) = get() {
                    pb.borrow_mut().sleep_check();
                }
            });
        }
        self.sleep_check();
    }

    fn sleep_check(&mut self) {
        let left = self.sleep_until.map(|t| t.saturating_duration_since(std::time::Instant::now()));
        if left.is_some_and(|l| l.is_zero()) {
            self.sleep_until = None;
            self.sleep.stop();
            if let Some(e) = &self.engine {
                if e.is_playing() {
                    e.pause();
                }
            }
            toast("Sleep timer: paused");
        }
        let label = match (self.sleep_until.map(|t| t.saturating_duration_since(std::time::Instant::now())), self.stop_after) {
            (Some(l), _) => format!("{} min", l.as_secs().div_ceil(60)),
            (None, true) => "End of track".into(),
            _ => String::new(),
        };
        if let Some(ui) = self.ui() {
            ui.set_sleep_label(label.into());
        }
    }

    /// Queue view: removes one place of the play order (never the current track).
    pub fn remove_at(&mut self, order_pos: usize) {
        if Some(order_pos) == self.pos || order_pos >= self.order.len() {
            return;
        }
        self.order.remove(order_pos);
        if let Some(p) = self.pos {
            if order_pos < p {
                self.pos = Some(p - 1);
            }
        }
        self.refresh_queue();
        self.queue_upcoming();
    }

    /// Queue view: moves a place of the play order (the current track stays where it is).
    pub fn move_in_order(&mut self, from: usize, to: usize) {
        if Some(from) == self.pos || Some(to) == self.pos || from >= self.order.len() || to >= self.order.len() {
            return;
        }
        let q = self.order.remove(from);
        self.order.insert(to, q);
        self.refresh_queue();
        self.queue_upcoming();
    }

    /// Queue view: drop everything after the current track.
    pub fn clear_upcoming(&mut self) {
        if let Some(p) = self.pos {
            self.order.truncate(p + 1);
        } else {
            self.order.clear();
        }
        self.refresh_queue();
        self.queue_upcoming();
    }

    /// Queue view: a new random order for what comes after the current track.
    pub fn reshuffle_upcoming(&mut self) {
        let Some(p) = self.pos else { return };
        let rest: Vec<usize> = self.order.split_off(p + 1);
        let perm = shuffled(rest.len(), None);
        let mut rest: Vec<usize> = perm.into_iter().map(|i| rest[i]).collect();
        let keys = artist_keys(&self.queue);
        spread(&mut rest, |q| keys.get(q).copied().unwrap_or(0));
        self.order.extend(rest);
        self.refresh_queue();
        self.queue_upcoming();
    }

    /// The queue's files in the order they play.
    pub fn order_paths(&self) -> Vec<String> {
        self.order.iter().filter_map(|q| self.queue_paths.get(*q).cloned()).collect()
    }

    pub fn is_playing(&self) -> bool {
        self.engine.as_ref().is_some_and(Player::is_playing)
    }

    /// The newest `n` samples the device played (visualizer, spectrum); `None` when nothing plays.
    pub fn scope(&self, n: usize) -> Option<Vec<f32>> {
        self.engine.as_ref().filter(|e| e.is_playing()).map(|e| e.scope(n))
    }

    pub fn toggle(&mut self) {
        match &self.engine {
            Some(e) if e.is_playing() => e.pause(),
            Some(e) => e.play(),
            None => {
                if let Some(p) = self.pos {
                    self.start_at(p);
                } else if let Some(app) = crate::ui::app() {
                    let tracks = app.borrow().view_tracks.clone();
                    self.play_list(tracks, 0, None);
                }
            }
        }
    }

    pub fn next(&mut self, user: bool) {
        let Some(pos) = self.pos else { return };
        if user && !self.counted && self.engine.is_some() {
            if let Some(path) = &self.current_path {
                crate::stats::skipped(path);
            }
        }
        let repeat = self.ui().map_or(0, |u| u.get_repeat());
        let more = if pos + 1 >= self.order.len() && repeat != 1 { self.autoplay_more() } else { None };
        if pos + 1 < self.order.len() {
            self.start_at(pos + 1);
        } else if let Some(more) = more {
            // end of the queue with "keep playing": a radio from the last track continues
            self.enqueue(&more, false);
            self.start_at(pos + 1);
        } else if repeat == 1 || user {
            // repeat all keeps the order it showed in the queue; a skip past the end without repeat reshuffles
            if self.shuffle_on() && repeat != 1 {
                self.order = self.shuffled_order(None);
            }
            if repeat == 1 || (user && !self.order.is_empty()) {
                self.start_at(0);
            }
        } else {
            // end of the queue
            self.engine = None;
            if let Some(ui) = self.ui() {
                ui.set_playing(false);
            }
        }
    }

    /// "Keep playing similar music": thirty more like the current track (none already in the queue).
    fn autoplay_more(&self) -> Option<Vec<usize>> {
        if !cfg(|c| c.autoplay).unwrap_or(false) {
            return None;
        }
        let t = self.current?;
        let app = crate::ui::app()?;
        let a = app.try_borrow().ok()?;
        let lib = a.scanner.shared.lib.read().unwrap();
        let avoid: std::collections::HashSet<usize> = self.queue.iter().copied().collect();
        let more = crate::browse::radio(&lib, t, 30, &avoid);
        (!more.is_empty()).then_some(more)
    }

    pub fn prev(&mut self) {
        let Some(pos) = self.pos else { return };
        let elapsed = self.position_secs();
        if elapsed > 3.0 || pos == 0 {
            self.seek_secs(0.0);
        } else {
            self.start_at(pos - 1);
        }
    }

    pub fn jump(&mut self, order_pos: usize) {
        if order_pos < self.order.len() {
            self.start_at(order_pos);
        }
    }

    fn position_secs(&self) -> f64 {
        self.engine.as_ref().map_or(0.0, |e| e.position() as f64 / e.info().rate as f64)
    }

    pub fn duration_secs(&self) -> f64 {
        if let Some(e) = &self.engine {
            if let Some(f) = e.duration_frames() {
                return f as f64 / e.info().rate as f64;
            }
        }
        self.current.and_then(track).and_then(|t| t.duration).unwrap_or(0.0)
    }

    pub fn seek_frac(&mut self, f: f64) {
        if self.seek_in_xf(f) {
            return;
        }
        let d = self.duration_secs();
        self.seek_secs(f.clamp(0.0, 1.0) * d);
    }

    pub fn seek_secs(&mut self, s: f64) {
        // a seek ends a crossfade, the bar shows the new track alone
        self.end_xf();
        if let Some(e) = &self.engine {
            e.seek((s.max(0.0) * e.info().rate as f64) as u64);
        }
        self.seek_hold = Some((s.max(0.0), std::time::Instant::now()));
        self.update_time();
    }

    pub fn seek_by(&mut self, delta: f64) {
        let p = self.position_secs();
        self.seek_secs((p + delta).min(self.duration_secs() - 0.5).max(0.0));
    }

    pub fn toggle_shuffle(&mut self) {
        let on = !self.shuffle_on();
        if let Some(ui) = self.ui() {
            ui.set_shuffle(on);
        }
        cfg_mut(|c| c.shuffle = on);
        // keep the current track, reorder the rest
        let cur = self.pos.and_then(|p| self.order.get(p).copied());
        self.order = if on { self.shuffled_order(cur) } else { (0..self.queue.len()).collect() };
        self.pos = cur.and_then(|c| self.order.iter().position(|x| *x == c));
        self.refresh_queue();
        self.queue_upcoming();
    }

    pub fn cycle_repeat(&mut self) {
        let r = (self.ui().map_or(0, |u| u.get_repeat()) + 1) % 3;
        if let Some(ui) = self.ui() {
            ui.set_repeat(r);
        }
        cfg_mut(|c| c.repeat = r);
        if let Some(e) = &self.engine {
            e.set_loop(r == 2);
        }
        self.queue_upcoming();
        // the queue lists follow: with repeat they go on with the start again
        self.refresh_queue();
        slint::Timer::single_shot(Duration::ZERO, || {
            if let Some(app) = crate::ui::app() {
                if app.borrow().mode == crate::ui::Mode::Queue {
                    app.borrow_mut().show_queue(false);
                }
            }
        });
    }

    pub fn set_volume(&mut self, v: f64) {
        let v = v.clamp(0.0, 1.0);
        if let Some(ui) = self.ui() {
            ui.set_volume(v as f32);
            show_volume_knob(&ui, v);
        }
        cfg_mut(|c| c.volume = v);
        #[cfg(target_os = "linux")]
        crate::media::volume(v);
        // Bit-perfect on a device with a hardware volume: the device turns down, the samples stay untouched
        crate::output::set_hw_volume(v);
        self.apply_dsp();
    }

    /// The slider shows the device's own volume when that is what it controls.
    pub fn sync_volume(&mut self) {
        if let Some(v) = crate::output::read_hw_volume() {
            cfg_mut(|c| c.volume = v);
            if let Some(ui) = self.ui() {
                ui.set_volume(v as f32);
            }
        }
    }

    pub fn toggle_mute(&mut self) {
        self.muted = !self.muted;
        if let Some(ui) = self.ui() {
            ui.set_muted(self.muted);
        }
        if let Some(e) = &self.engine {
            e.set_muted(self.muted);
        }
    }

    /// What the engine should do with the samples: deck + EQ + normalization + volume, or nothing in Bit-perfect.
    pub fn effective_params(&self) -> Params {
        if crate::output::bit_perfect() {
            // nothing touches the samples; only a device without its own volume needs the software one
            let mut p = Params::default();
            if !crate::output::hw_volume() {
                p.volume = (100.0 * cfg(|c| c.volume).unwrap_or(1.0)).clamp(0.0, 100.0);
            }
            return p;
        }
        self.normal_params()
    }

    /// The same as Normal output has it, also while the output is Bit-perfect (what the cards show).
    pub fn normal_params(&self) -> Params {
        let mut p = self.params.clone();
        let vol = cfg(|c| c.volume).unwrap_or(1.0);
        p.volume = (p.volume * vol).clamp(0.0, 200.0);
        p.norm_db = if cfg(|c| c.normalize).unwrap_or(true) { self.norm_db } else { 0.0 };
        crate::sound::fill_tone(&mut p, self.current.and_then(track).and_then(|t| t.lufs).map(|l| l as f64));
        p
    }

    pub fn apply_dsp(&mut self) {
        let p = self.effective_params();
        if let Some(e) = &self.engine {
            e.set_dsp(p);
            e.set_muted(self.muted);
        }
        self.update_output();
    }

    pub fn reopen_output(&mut self) {
        let Some(e) = &self.engine else { return };
        // Normal output converts a track that joins at another rate, and mixes in a crossfade. Bit-perfect does neither:
        // such a track starts again from its file, at the same place
        let own = self.current.and_then(track).and_then(|t| t.rate);
        let changed = self.xf.is_some() || own.is_some_and(|r| r != e.info().rate);
        if crate::output::bit_perfect() && changed {
            if let Some(t) = self.current {
                let (at, playing) = (self.position_secs(), e.is_playing());
                self.pending_seek = Some((t, at));
                // still the same listen: neither logged nor counted twice
                let listen = (std::mem::take(&mut self.listened), self.listen_started, self.counted);
                self.load(t, playing);
                (self.listened, self.listen_started, self.counted) = listen;
                return;
            }
        }
        e.set_output(output_settings());
    }

    fn start_tick(&mut self) {
        let weak = self.ui.clone();
        self.tick.start(slint::TimerMode::Repeated, Duration::from_millis(250), move || {
            let _ = &weak;
            if let Some(pb) = get() {
                crate::scroll::trace(18);
                pb.borrow_mut().update_time();
                crate::scroll::trace(19);
            }
        });
    }

    fn update_time(&mut self) {
        let Some(ui) = self.ui() else { return };
        let (mut p, d) = (self.position_secs(), self.duration_secs());
        if let Some((target, at)) = self.seek_hold {
            if at.elapsed() < Duration::from_millis(1500) && (p - target).abs() > 0.75 {
                p = target;
            } else {
                self.seek_hold = None;
            }
        }
        crate::lyrics::tick(p);
        if ui.get_fs_open() {
            if let Some(e) = &self.engine {
                crate::tone_ui::meters(e.take_meters());
            }
        }
        if self.xf.is_some() {
            if self.show_xf(&ui, p, d) {
                let playing = self.engine.as_ref().is_some_and(Player::is_playing);
                ui.set_playing(playing);
                if !playing {
                    self.tick.stop();
                }
                return;
            }
            self.end_xf();
        }
        ui.set_elapsed(fmt_duration(p).into());
        ui.set_total_secs(d as f32);
        ui.set_position(if d > 0.0 { (p / d) as f32 } else { 0.0 });
        let playing = self.engine.as_ref().is_some_and(Player::is_playing);
        ui.set_playing(playing);
        // listened time for the history (a pause stops the clock; a long gap between ticks counts as one tick)
        if playing {
            let now = std::time::Instant::now();
            if let Some(t) = self.listen_tick {
                self.listened += now.duration_since(t).as_secs_f64().min(1.0);
            }
            self.listen_tick = Some(now);
        } else {
            self.listen_tick = None;
        }
        // a play counts after half the track or four minutes
        if playing && !self.counted && d > 30.0 && (p >= d * 0.5 || p >= 240.0) {
            self.counted = true;
            if let Some(path) = &self.current_path {
                crate::stats::played(path);
            }
            crate::integrations::played();
        }
        crate::integrations::timeline(p, d, playing);
        if !playing {
            self.tick.stop();
        }
    }

    pub fn refresh_queue(&mut self) {
        let Some(app) = crate::ui::app() else { return };
        let a = app.borrow();
        let lib = a.scanner.shared.lib.read().unwrap();
        let start = self.pos.map_or(0, |p| p + 1);
        let mut items = Vec::new();
        let mut covers = Vec::new();
        let mut total = 0.0;
        // repeat all: the queue goes round and round (the list shows the next 250, wrapping past the end);
        // repeat one: this track comes again first
        let repeat = a.ui.upgrade().map_or(0, |u| u.get_repeat());
        let len = self.order.len();
        let mut places: Vec<usize> = Vec::new();
        if repeat == 2 {
            if let Some(p) = self.pos {
                places.push(p);
            }
        }
        if repeat == 1 && len > 0 {
            places.extend((0..250usize).map(|n| (start + n) % len));
        } else {
            places.extend(start..len);
        }
        for k in places {
            let q = &self.order[k];
            let t = &lib.tracks[self.queue[*q]];
            total += t.duration.unwrap_or(0.0);
            if items.len() < 250 {
                let cover = t.cover.as_ref().and_then(|h| crate::ui::with_covers(|c| c.get(h)).flatten());
                items.push(QueueItem {
                    pos: k as i32,
                    title: t.display_title().into(),
                    artist: t.display_artist().into(),
                    dur: t.duration.map(fmt_duration).unwrap_or_default().into(),
                    has_cover: cover.is_some(),
                    cover: cover.unwrap_or_default(),
                    art: crate::ui::art_for(&t.display_title()),
                    current: false,
                });
                covers.push(t.cover.clone());
            }
        }
        let n = if repeat == 1 { len } else { len.saturating_sub(start) };
        if repeat == 1 {
            // one round of the whole queue
            total = self.order.iter().map(|q| lib.tracks[self.queue[*q]].duration.unwrap_or(0.0)).sum();
        }
        drop(lib);
        drop(a);
        if let Some(ui) = self.ui() {
            let note = match repeat {
                1 => "  \u{00b7}  on repeat",
                2 => "  \u{00b7}  this one again",
                _ => "",
            };
            ui.set_queue_summary(if n == 0 { SharedString::default() } else { format!("{n} tracks \u{00b7} {}{note}", fmt_duration(total)).into() });
        }
        if let Some(ui) = self.ui() {
            ui.set_queue_count(items.len() as i32);
        }
        // the covers already shown stay (no blink while a fresh copy is looked up)
        for (it, cover) in items.iter_mut().zip(&covers) {
            if !it.has_cover && cover.is_some() {
                let mut shown = self.queue_items.iter().zip(&self.queue_covers);
                if let Some((old, _)) = shown.find(|(o, c)| o.has_cover && *c == cover && o.pos == it.pos && o.title == it.title) {
                    it.cover = old.cover.clone();
                    it.has_cover = true;
                }
            }
        }
        self.queue_items = items;
        self.queue_covers = covers;
        self.fill_queue_slots();
    }

    /// Each slot of the Up next list shows its row (row r sits in slot r % slots); only slots whose row or its data
    /// changed are set, so only those redraw.
    fn fill_queue_slots(&mut self) {
        const HIDE: i32 = 1 << 24;
        let (first, last) = self.q_rows;
        let len = if last >= first { (last - first + 1) as usize } else { 0 };
        // enough slots for a tall panel at once (growing one by one re-made rows)
        let want = len.max(28);
        for _ in self.queue_model.row_count()..want {
            self.queue_model.push(QueueSlot { r: HIDE, q: QueueItem::default() });
        }
        let pool = self.queue_model.row_count();
        let mut rows = vec![HIDE; pool];
        if len > 0 {
            for r in first.max(0)..=last {
                rows[r as usize % pool] = r;
            }
        }
        for (slot, r) in rows.into_iter().enumerate() {
            let q = if r == HIDE { QueueItem::default() } else { self.queue_items.get(r as usize).cloned().unwrap_or_default() };
            let data = QueueSlot { r, q };
            if self.queue_model.row_data(slot).is_none_or(|old| old.r != data.r || crate::ui::queue_item_differs(&old.q, &data.q)) {
                self.queue_model.set_row_data(slot, data);
            }
        }
    }

    fn update_output(&self) {
        let Some(ui) = self.ui() else { return };
        let bp = crate::output::bit_perfect();
        let norm = !bp && cfg(|c| c.normalize).unwrap_or(true);
        ui.set_norm_text(if norm { format!("\u{2212}{:.0} LUFS", -cfg(|c| c.target_lufs).unwrap_or(-14.0)).into() } else { "".into() });
        let Some(o) = &self.status else {
            update_output_idle(self);
            return;
        };
        let f = &o.format;
        // the file first; what the device or the system's mixer runs at comes after it
        let now = self.current.and_then(track);
        let lossy = now.as_ref().is_some_and(|t| !t.lossless && !t.codec.is_empty());
        let file = match (&now, o.source.float_bits(), o.source.bits) {
            (Some(t), _, _) if lossy => t.codec.clone(),
            (_, Some(b), _) => format!("{b}-bit float"),
            (_, _, Some(b)) => format!("{b} bit"),
            _ => o.source.codec.clone(),
        };
        let rate = now.as_ref().and_then(|t| t.rate).unwrap_or(o.source.rate);
        let then = match o.mode {
            ShareMode::Exclusive => format!("device {} bit", f.valid_bits),
            ShareMode::Shared => format!("mixed at {}", crate::library::fmt_rate(f.rate)),
        };
        ui.set_output_detail(format!("{file} / {} \u{00b7} {then}", crate::library::fmt_rate(rate)).into());
        if !bp {
            // Normal mode is meant to go through the system mixer: say so plainly, no warning colour; effects that
            // change the sound are named (a Pitch knob turned by accident made everything sound grainy, unseen)
            let mut eff = self.effective_params();
            // the deck's own boost, not the volume slider
            eff.volume = self.params.volume;
            let fx = effects_on(&eff);
            if fx.is_empty() {
                ui.set_fidelity(0);
                ui.set_chip_text("Normal".into());
                ui.set_output_text(format!("Normal \u{00b7} {}", o.device.name).into());
            } else {
                ui.set_fidelity(3);
                ui.set_chip_text("Effects on".into());
                ui.set_output_text(format!("Normal \u{00b7} effects on: {} \u{00b7} {}", fx.join(", "), o.device.name).into());
            }
            return;
        }
        let eff = self.effective_params();
        let dsp = !eff.neutral();
        let (level, text, chip) = match (&o.fidelity, dsp) {
            (Fidelity::NotBitPerfect(r), _) => (3, format!("Not bit-perfect \u{00b7} {r}"), "Not bit-perfect"),
            (_, true) => (3, "Not bit-perfect \u{00b7} software volume (the device has none)".to_string(), "Not bit-perfect"),
            // decoded by ffmpeg into whole numbers (Opus, WMA): the file is lossy all the same
            (Fidelity::LossySource, _) | (Fidelity::BitPerfect, _) if lossy => (2, "Lossy file \u{00b7} decoded samples sent unchanged".to_string(), "Lossy source"),
            (Fidelity::FloatSource(b), _) => (1, format!("Lossless \u{00b7} {b}-bit float \u{00b7} {}", o.device.name), "Lossless"),
            (Fidelity::BitPerfect, _) => (1, format!("Bit-perfect \u{00b7} {}", o.device.name), "Bit-perfect"),
            (Fidelity::LossySource, _) => (2, "Lossy file \u{00b7} decoded samples sent unchanged".to_string(), "Lossy source"),
        };
        ui.set_fidelity(level);
        ui.set_chip_text(chip.into());
        ui.set_output_text(text.into());
    }

}

fn mode_name(m: ShareMode) -> &'static str {
    match m {
        ShareMode::Exclusive => if cfg!(windows) { "WASAPI exclusive" } else { "ALSA exclusive" },
        ShareMode::Shared => "shared",
    }
}

/// The sound controls that change the sound now (not the volume), for the output chip.
fn effects_on(p: &tvimp_audio::dsp::Params) -> Vec<String> {
    let mut v = Vec::new();
    if p.pitch.abs() > 0.001 {
        v.push(format!("Pitch {:+.1} st", p.pitch));
    }
    if (p.tempo - 1.0).abs() > 0.001 {
        v.push(format!("Tempo {:.2}x", p.tempo));
    }
    if p.filter.abs() > 0.001 {
        v.push("Filter".into());
    }
    if p.reverb > 0.001 {
        v.push("Reverb".into());
    }
    if p.echo > 0.001 {
        v.push("Echo".into());
    }
    if (p.width - 100.0).abs() > 0.001 {
        v.push("Width".into());
    }
    if p.rotate.abs() > 0.001 {
        v.push("8D".into());
    }
    if p.volume > 100.001 {
        v.push("Volume boost".into());
    }
    if !p.eq_bypass && p.eq.iter().any(|b| b.gain.abs() > 0.01) {
        v.push("EQ".into());
    }
    if p.correction.iter().any(|b| b.on) {
        v.push("Headphone profile".into());
    }
    if p.preamp_db.abs() > 0.001 {
        v.push(format!("Preamp {:+.1} dB", p.preamp_db));
    }
    if p.leveler.on {
        v.push("Leveler".into());
    }
    if p.compressor.on {
        v.push("Compressor".into());
    }
    v
}

fn update_output_idle(pb: &Playback) {
    let Some(ui) = pb.ui() else { return };
    ui.set_fidelity(0);
    let bp = crate::output::bit_perfect();
    // Linux: Normal mode always plays to the system's default output, whatever card is first in the list
    let dev = if cfg!(target_os = "linux") && !bp { None } else { crate::output::current_device() };
    let dev = dev.map(|d| d.name).unwrap_or_else(|| "System default".into());
    ui.set_output_text(format!("{} \u{00b7} {dev}", if bp { "Bit-perfect" } else { "Normal" }).into());
    ui.set_output_detail("".into());
    ui.set_chip_text(if bp { "Bit-perfect".into() } else { "Normal".into() });
}

fn norm_db_for(lufs: Option<f64>, target: f64) -> f64 {
    match lufs {
        // louder tracks are turned down to the target; quieter ones are left alone (no boost, no clipping)
        Some(v) if v > target => target - v,
        _ => 0.0,
    }
}

pub fn output_settings() -> OutputSettings {
    let (device, release, settle_ms) = cfg(|c| (c.device.clone(), c.release_on_pause, c.settle_ms.min(3000))).unwrap_or((None, true, 0));
    OutputSettings { device, mode: crate::output::mode(), pause: if release { PauseBehavior::Release } else { PauseBehavior::Keep }, settle_ms }
}

/// The built-in decoder, or for formats it does not read (Opus, WMA, APE, ...) ffmpeg's lossless FLAC of them.
fn open_decoder(path: &Path) -> Result<Decoder, String> {
    match Decoder::open_path(path) {
        Ok(d) => Ok(d),
        Err(e) => {
            let Some(ff) = crate::sys::ffmpeg() else { return Err(e.to_string()) };
            let mut cmd = crate::sys::quiet(ff);
            cmd.args(["-v", "error", "-nostdin", "-i"]).arg(path).args(["-vn", "-c:a", "flac", "-compression_level", "0", "-f", "flac", "-"]);
            let bytes = crate::sys::run_capture(cmd, 1 << 30).ok_or_else(|| e.to_string())?;
            Decoder::open_bytes(bytes, Some("flac")).map_err(|e| e.to_string())
        }
    }
}

fn on_event(gen: u64, e: Event) {
    let Some(pb) = get() else { return };
    let mut p = pb.borrow_mut();
    if p.generation != gen {
        return;
    }
    match e {
        Event::Output(s) => {
            p.status = Some(s);
            p.update_output();
        }
        Event::Released => {
            p.status = None;
            p.update_output();
        }
        Event::Playing(on) => {
            if let Some(ui) = p.ui() {
                ui.set_playing(on);
            }
            if on {
                p.start_tick();
            }
            p.update_time();
            drop(p);
            crate::fullscreen::schedule();
            crate::sound::spectrum_schedule();
            return;
        }
        Event::Ended if p.stop_after => p.stopped_after(),
        Event::Ended => p.next(false),
        Event::Advanced(tag) => p.advanced(tag),
        Event::Error(msg) => toast(&friendly_error(&msg)),
        Event::DeviceLost(name) => toast(&format!("{name} went away: paused")),
        Event::Gaps(g) => {
            let title = p.current.and_then(track).map(|t| t.display_title()).unwrap_or_default();
            log_gaps(&g, &title);
        }
    }
}

/// Writes down when the sound was interrupted and why (`sound-gaps.log` in the cache folder, this computer only). A
/// crackle without a line here came after TVIMP: the driver, the Bluetooth link, the headphones.
fn log_gaps(g: &tvimp_audio::engine::Gaps, title: &str) {
    use std::io::Write;
    let path = crate::paths::cache_dir().join("sound-gaps.log");
    // it never grows over 256 KB
    let fresh = std::fs::metadata(&path).is_ok_and(|m| m.len() > 256 * 1024);
    let file = std::fs::OpenOptions::new().create(true).write(true).append(!fresh).truncate(fresh).open(&path);
    if let Ok(mut f) = file {
        let _ = writeln!(f, "{}  decoder behind {}x, device late {}x, longest wait {} ms  {title}", crate::sys::local_stamp(), g.empty, g.late, g.stall_ms);
    }
}

/// Stops playback before the app exits (the engine's threads must end while the runtime is still alive).
pub fn shutdown() {
    if let Some(pb) = get() {
        pb.borrow_mut().log_listen();
        pb.borrow().save_resume();
        let mut p = pb.borrow_mut();
        p.tick.stop();
        p.engine = None;
    }
    PLAYER.with(|p| *p.borrow_mut() = None);
}

impl Playback {
    /// UI tests: the queue and now-playing views as if `tracks[start]` were playing, without opening the device.
    pub fn preview(&mut self, tracks: Vec<usize>, start: usize) {
        if tracks.is_empty() {
            return;
        }
        let start = start.min(tracks.len() - 1);
        self.queue_paths = paths_of(&tracks);
        self.queue = tracks;
        self.order = (0..self.queue.len()).collect();
        self.pos = Some(start);
        let t = self.queue[start];
        let Some(tr) = track(t) else { return };
        self.current = Some(t);
        self.current_path = Some(tr.path.clone());
        if let Some(app) = crate::ui::app() {
            app.borrow_mut().set_playing(Some(t));
        }
        self.show_track(t, &tr);
        if let Some(ui) = self.ui() {
            ui.set_playing(true);
            ui.set_position(0.37);
            let secs = (tr.duration.unwrap_or(0.0) * 0.37) as u64;
            ui.set_elapsed(format!("{}:{:02}", secs / 60, secs % 60).into());
            // the same texts real playback would show for the chosen mode
            if crate::output::bit_perfect() {
                ui.set_fidelity(2);
                ui.set_chip_text("Lossy source".into());
                ui.set_output_text("Lossy file \u{00b7} decoded samples sent unchanged".into());
            } else {
                ui.set_fidelity(3);
                ui.set_chip_text("Normal".into());
                ui.set_output_text("Normal \u{00b7} shared mode, software volume".into());
            }
            ui.set_output_detail("MP3 / 48 kHz \u{00b7} mixed at 48 kHz".into());
        }
        self.refresh_queue();
    }
}

/// The track list was rebuilt (rescan): indices changed, so the queue follows the files by path.
pub fn remap() {
    let Some(app) = crate::ui::app() else { return };
    // the library was not loaded yet when the player started: show where playback stopped now
    if let Some(pb) = get() {
        if let Ok(mut p) = pb.try_borrow_mut() {
            if p.pos.is_none() {
                p.restore();
                return;
            }
        }
    }
    let shared = app.borrow().scanner.shared.clone();
    let lib = shared.lib.read().unwrap();
    let Some(pb) = get() else { return };
    let Ok(mut p) = pb.try_borrow_mut() else { return };
    if p.queue_paths.len() != p.queue.len() {
        return;
    }
    let cur = p.pos.and_then(|i| p.order.get(i).copied());
    let mut new_index = vec![None; p.queue.len()];
    let mut queue = Vec::new();
    let mut paths = Vec::new();
    for (qi, path) in p.queue_paths.iter().enumerate() {
        if let Some(&t) = lib.by_path.get(path) {
            new_index[qi] = Some(queue.len());
            queue.push(t);
            paths.push(path.clone());
        }
    }
    let order: Vec<usize> = p.order.iter().filter_map(|q| new_index[*q]).collect();
    p.pos = cur.and_then(|c| new_index[c]).and_then(|n| order.iter().position(|x| *x == n)).or(p.pos.map(|x| x.min(order.len().saturating_sub(1))));
    p.current = p.current_path.as_ref().and_then(|cp| lib.by_path.get(cp).copied());
    p.queue = queue;
    p.queue_paths = paths;
    p.order = order;
    let cur_t = p.current;
    drop(p);
    drop(lib);
    if let Some(app) = crate::ui::app() {
        if let Ok(mut a) = app.try_borrow_mut() {
            // the pages were just made with the old number: its mark goes, the new number gets it
            if a.playing == cur_t {
                a.playing = None;
            }
            a.set_playing(cur_t);
        }
    }
    if let Some(pb) = get() {
        let mut p = pb.borrow_mut();
        p.refresh_queue();
        // the playing track's cover is another one now (a folder's image was added, replaced or removed)
        if let Some((t, tr)) = p.current.and_then(|t| Some((t, track(t)?))).filter(|(_, tr)| p.xf.is_none() && tr.cover != p.np_cover) {
            p.show_cover(t, &tr);
            drop(p);
            crate::integrations::show_media(&tr);
            crate::fullscreen::cover_changed();
        }
    }
}

/// The tags of the playing track were read after it had started (a file from outside the library): the player bar, the
/// panel, the queue and the tray's tooltip show them instead of the file name. The position stays.
pub fn tags_read(t: usize) {
    let Some(pb) = get() else { return };
    let Ok(mut p) = pb.try_borrow_mut() else { return };
    if p.current != Some(t) || p.xf.is_some() {
        return;
    }
    let (Some(tr), Some(ui)) = (track(t), p.ui()) else { return };
    let (elapsed, position) = (ui.get_elapsed(), ui.get_position());
    p.show_track(t, &tr);
    ui.set_elapsed(elapsed);
    ui.set_position(position);
    p.refresh_queue();
    let (title, artist) = (tr.display_title(), tr.display_artist());
    crate::desktop::now_playing(Some(if artist.is_empty() { title } else { format!("{title} - {artist}") }), p.is_playing());
}

/// A file was renamed or moved by the user: the queue keeps it.
pub fn path_moved(from: &Path, to: &Path) {
    crate::stats::moved(&from.to_string_lossy(), &to.to_string_lossy());
    let Some(pb) = get() else { return };
    let mut p = pb.borrow_mut();
    let (from, to) = (from.to_string_lossy().into_owned(), to.to_string_lossy().into_owned());
    for q in &mut p.queue_paths {
        if *q == from {
            *q = to.clone();
        }
    }
    if p.current_path.as_deref() == Some(from.as_str()) {
        p.current_path = Some(to);
    }
}

/// The output settings the full-screen player shows.
pub fn sync_output_props() {
    let Some(ui) = crate::ui::app().and_then(|a| a.borrow().ui.upgrade()) else { return };
    if let Some((n, g, x, r, s)) = cfg(|c| (c.normalize, c.gapless, c.crossfade_secs, c.release_on_pause, c.still_cover)) {
        ui.set_normalize(n);
        ui.set_gapless(g);
        ui.set_crossfade_secs(x as f32);
        ui.set_release_on_pause(r);
        ui.set_still_cover(s);
    }
    ui.set_settle_secs(cfg(|c| c.settle_ms).unwrap_or(0) as f32 / 1000.0);
    ui.set_norm_album(cfg(|c| c.norm_album).unwrap_or(false));
    ui.set_norm_target(cfg(|c| c.target_lufs).unwrap_or(-14.0) as f32);
    ui.set_disc_pulse(cfg(|c| c.disc_pulse).unwrap_or(true));
}

/// The deck's Volume knob shows the main volume.
fn show_volume_knob(ui: &MainWindow, v: f64) {
    ui.global::<crate::Deck>().set_main_volume(crate::KnobData {
        name: "Volume".into(),
        color: slint::Color::from_rgb_u8(0xff, 0x8f, 0xd0),
        n: v as f32,
        def_n: 1.0,
        bipolar: false,
        value: format!("{}%", (v * 100.0).round()).into(),
        changed: false,
        idle: false,
        hot: false,
        tip: "The main volume: the same as the slider in the player bar.".into(),
    });
}

/// Engine errors in words a listener understands (Windows reports a missing device as "Element not found").
fn friendly_error(msg: &str) -> String {
    let low = msg.to_lowercase();
    if low.contains("element not found") || low.contains("0x80070490") || low.contains("no default") {
        "No sound output found. Turn on or plug in a speaker or headphones, then press play.".to_string()
    } else if low.contains("in use") || low.contains("0x8889000a") {
        "Another app holds the sound device in exclusive mode. Close it, or switch TVIMP to Normal.".to_string()
    } else {
        msg.to_string()
    }
}

/// The loudness normalization aims from: the album's (album mode) or the track's own.
fn loudness(t: usize, tr: &Track) -> Option<f64> {
    if cfg(|c| c.norm_album).unwrap_or(false) {
        if let Some(app) = crate::ui::app() {
            let a = app.borrow();
            let lib = a.scanner.shared.lib.read().unwrap();
            if let Some(l) = crate::browse::album_lufs(&lib, t) {
                return Some(l);
            }
        }
    }
    tr.lufs.map(|l| l as f64)
}

pub fn toast(text: &str) {
    if let Some(app) = crate::ui::app() {
        app.borrow().toast(text);
    }
}

/// The queue rows showing these covers ask again for their rounded copies (see `shapes::flush_baked`).
pub fn rebaked(sources: &std::collections::HashSet<u64>) {
    let Some(pb) = get() else { return };
    let Ok(p) = pb.try_borrow() else { return };
    for i in 0..p.queue_model.row_count() {
        if let Some(s) = p.queue_model.row_data(i) {
            if s.q.has_cover && crate::shapes::source_id(&s.q.cover).is_some_and(|id| sources.contains(&id)) {
                p.queue_model.set_row_data(i, s);
            }
        }
    }
}

pub fn cover_arrived(hash: &str) {
    let Some(pb) = get() else { return };
    let mut p = pb.borrow_mut();
    // the queue rows with this cover show it (only those: rebuilding the whole queue for every cover that arrived
    // anywhere cost ~50 ms each time)
    let hits: Vec<usize> = {
        let Some(app) = crate::ui::app() else { return };
        let Ok(a) = app.try_borrow() else { return };
        let lib = a.scanner.shared.lib.read().unwrap();
        p.queue_items
            .iter()
            .enumerate()
            .filter(|(_, it)| !it.has_cover)
            .filter(|(_, it)| {
                p.order.get(it.pos as usize).and_then(|q| p.queue.get(*q)).and_then(|t| lib.tracks.get(*t)).is_some_and(|t| t.cover.as_deref() == Some(hash))
            })
            .map(|(i, _)| i)
            .collect()
    };
    if !hits.is_empty() {
        if let Some(img) = crate::ui::with_covers(|c| c.get(hash)).flatten() {
            for i in hits {
                p.queue_items[i].cover = img.clone();
                p.queue_items[i].has_cover = true;
            }
            p.fill_queue_slots();
        }
    }
    if p.big_cover.is_none() {
        if let Some(t) = p.current.and_then(track) {
            if t.cover.as_deref() == Some(hash) {
                if let (Some(ui), Some(img)) = (p.ui(), crate::ui::with_covers(|c| c.get(hash)).flatten()) {
                    ui.set_np_cover(img);
                    ui.set_np_has_cover(true);
                }
            }
        }
    }
}

/// Radio from a track: it plays, then fifty that feel like it.
pub fn start_radio(t: usize) {
    let Some(app) = crate::ui::app() else { return };
    let picks = {
        let a = app.borrow();
        let lib = a.scanner.shared.lib.read().unwrap();
        crate::browse::radio(&lib, t, 50, &Default::default())
    };
    if picks.is_empty() {
        app.borrow().toast("Not enough is known about this track for a radio yet (tempo, genre)");
        return;
    }
    let name = track(t).map(|tr| tr.display_title()).unwrap_or_default();
    let mut list = vec![t];
    list.extend(picks);
    app.borrow_mut().play_source = None;
    if let Some(pb) = get() {
        pb.borrow_mut().play_list(list, 0, Some(false));
    }
    toast(&format!("Radio from \u{201c}{name}\u{201d}"));
}

/// The heart: the playing track into Liked songs, or out of it.
pub fn toggle_love() {
    let Some(pb) = get() else { return };
    let Some(path) = pb.borrow().current_path.clone() else { return };
    let on = !crate::stats::loved(&path);
    crate::stats::set_loved(&path, on);
    let ui = pb.borrow().ui();
    if let Some(ui) = ui {
        ui.set_np_loved(on);
    }
    toast(if on { "Added to Liked songs" } else { "Removed from Liked songs" });
}

/// The heart of the playing track after a menu changed it.
pub fn love_changed() {
    let Some(pb) = get() else { return };
    let Some(path) = pb.borrow().current_path.clone() else { return };
    let ui = pb.borrow().ui();
    if let Some(ui) = ui {
        ui.set_np_loved(crate::stats::loved(&path));
    }
}

fn wire(ui: &MainWindow) {
    ui.on_toggle_love(toggle_love);
    fn with(f: impl Fn(&mut Playback) + 'static) -> impl Fn() + 'static {
        move || {
            if let Some(pb) = get() {
                f(&mut pb.borrow_mut());
            }
        }
    }
    ui.on_toggle_play(with(|p| p.toggle()));
    ui.on_next(with(|p| p.next(true)));
    ui.on_prev(with(|p| p.prev()));
    ui.on_toggle_shuffle(with(|p| p.toggle_shuffle()));
    ui.on_cycle_repeat(with(|p| p.cycle_repeat()));
    ui.on_toggle_mute(with(|p| p.toggle_mute()));
    ui.on_seek(|f| {
        if let Some(pb) = get() {
            pb.borrow_mut().seek_frac(f as f64);
        }
    });
    {
        let deck = ui.global::<crate::Deck>();
        deck.on_main_volume_set(|v| {
            if let Some(pb) = get() {
                pb.borrow_mut().set_volume(v as f64);
            }
        });
        deck.on_main_volume_wheel(|d| {
            if let Some(pb) = get() {
                let v = cfg(|c| c.volume).unwrap_or(1.0) + d as f64 * 0.0011;
                pb.borrow_mut().set_volume(v);
            }
        });
        show_volume_knob(ui, cfg(|c| c.volume).unwrap_or(1.0));
    }
    ui.on_set_volume(|v| {
        if let Some(pb) = get() {
            pb.borrow_mut().set_volume(v as f64);
        }
    });
    ui.on_stop(|| {
        if let Some(pb) = get() {
            let mut p = pb.borrow_mut();
            if let Some(e) = &p.engine {
                e.pause();
            }
            p.seek_secs(0.0);
        }
    });
    ui.on_reveal_current(|| {
        if let Some(path) = get().and_then(|p| p.borrow().current_path.clone()) {
            let _ = opener::reveal(std::path::Path::new(&path));
        }
    });
    ui.on_out_disc_pulse(|v| {
        cfg_mut(|c| c.disc_pulse = v);
        sync_output_props();
    });
    ui.on_out_norm_target(|v| {
        cfg_mut(|c| c.target_lufs = v as f64);
        if let Some(pb) = get() {
            let mut p = pb.borrow_mut();
            if let Some(t) = p.current {
                if let Some(tr) = track(t) {
                    p.norm_db = norm_db_for(loudness(t, &tr), v as f64);
                }
            }
            p.apply_dsp();
        }
        sync_output_props();
    });
    ui.on_out_norm_album(|v| {
        cfg_mut(|c| c.norm_album = v);
        if let Some(pb) = get() {
            let mut p = pb.borrow_mut();
            if let Some(t) = p.current {
                if let Some(tr) = track(t) {
                    p.norm_db = norm_db_for(loudness(t, &tr), cfg(|c| c.target_lufs).unwrap_or(-14.0));
                }
            }
            p.apply_dsp();
        }
        sync_output_props();
    });
    ui.on_out_normalize(|v| {
        cfg_mut(|c| c.normalize = v);
        if let Some(pb) = get() {
            pb.borrow_mut().apply_dsp();
        }
        sync_output_props();
    });
    ui.on_out_gapless(|v| {
        cfg_mut(|c| c.gapless = v);
        sync_output_props();
        if let Some(pb) = get() {
            pb.borrow_mut().queue_upcoming();
        }
    });
    ui.on_out_crossfade(|v| {
        cfg_mut(|c| c.crossfade_secs = (v as f64).clamp(0.0, 12.0));
        sync_output_props();
        if let Some(pb) = get() {
            pb.borrow_mut().queue_upcoming();
        }
    });
    ui.on_out_release(|v| {
        cfg_mut(|c| c.release_on_pause = v);
        if let Some(pb) = get() {
            pb.borrow_mut().reopen_output();
        }
        sync_output_props();
    });
    ui.on_out_settle(|secs, done| {
        cfg_mut(|c| c.settle_ms = (secs * 1000.0).round().clamp(0.0, 3000.0) as u32);
        sync_output_props();
        // heard at once: the device opens again where the music is
        if let (true, Some(pb)) = (done && crate::output::bit_perfect(), get()) {
            pb.borrow_mut().reopen_output();
        }
    });
    ui.on_queue_click(|pos| {
        if let Some(pb) = get() {
            pb.borrow_mut().jump(pos as usize);
        }
    });
    ui.on_play_track(|t| play_from_view(t as usize));
    ui.on_play_folder(|| play_folder(false));
    ui.on_shuffle_folder(|| play_folder(true));
    ui.on_queue_folder(|| {
        let Some(app) = crate::ui::app() else { return };
        let all = app.borrow().folder_all();
        if let Some(pb) = get() {
            pb.borrow_mut().enqueue(&all, false);
        }
        toast(&format!("Added {} tracks to the queue", all.len()));
    });
}

/// A lyric line found by the search: its track plays from a moment before that line.
pub fn play_one_at(t: usize, at: Option<f64>) {
    let Some(pb) = get() else { return };
    pb.borrow_mut().play_list(vec![t], 0, None);
    if let Some(s) = at.filter(|s| *s > 1.0) {
        pb.borrow_mut().seek_secs(s - 1.0);
    }
}

/// Double-click / play button on a track: the current view becomes the queue, starting at that track.
pub fn play_from_view(t: usize) {
    let Some(app) = crate::ui::app() else { return };
    // on an albums / artists / smart lists page a card is a whole album or list
    let entry = {
        let a = app.borrow();
        matches!(a.mode, crate::ui::Mode::Browse(_)).then(|| a.browse.get(t).map(|e| (e.tracks.clone(), e.name.clone()))).flatten()
    };
    // what it plays from (a card of a page, or an opened album / artist / list)
    let source = {
        let a = app.borrow();
        match a.mode {
            crate::ui::Mode::Browse(k) => a.browse.get(t).map(|e| (k, e.name.clone())),
            crate::ui::Mode::Entry(k, i) => a.browse.get(i).map(|e| (k, e.name.clone())),
            _ => None,
        }
    };
    app.borrow_mut().play_source = source;
    let entry = entry.map(|(tracks, _)| tracks);
    if let Some(tracks) = entry {
        if let Some(pb) = get() {
            pb.borrow_mut().play_list(tracks, 0, None);
        }
        return;
    }
    // in the queue view a track is a place in the queue: jump there
    let queue_jump = {
        let a = app.borrow();
        if a.mode == crate::ui::Mode::Queue {
            a.view_tracks.iter().position(|x| *x == t).map(|r| a.queue_pos(r))
        } else {
            None
        }
    };
    if let Some(pos) = queue_jump {
        if let Some(pb) = get() {
            pb.borrow_mut().jump(pos);
        }
        return;
    }
    let tracks = app.borrow().view_tracks.clone();
    let start = tracks.iter().position(|x| *x == t).unwrap_or(0);
    if let Some(pb) = get() {
        pb.borrow_mut().play_list(tracks, start, None);
    }
}

pub fn play_folder(shuffle: bool) {
    let Some(app) = crate::ui::app() else { return };
    let source = {
        let a = app.borrow();
        match a.mode {
            crate::ui::Mode::Entry(k, i) => a.browse.get(i).map(|e| (k, e.name.clone())),
            _ => None,
        }
    };
    app.borrow_mut().play_source = source;
    let all = app.borrow().folder_all();
    if let Some(pb) = get() {
        let start = if shuffle { shuffled(all.len(), None).first().copied().unwrap_or(0) } else { 0 };
        pb.borrow_mut().play_list(all, start, Some(shuffle).filter(|s| *s).or(None));
    }
}

#[cfg(test)]
mod tests {
    use super::spread;

    #[test]
    fn spread_keeps_artists_apart() {
        // artists: 0..4 = A, 5..7 = B, 8..9 = C
        let key = |i: usize| match i {
            0..=4 => 11,
            5..=7 => 22,
            _ => 33,
        };
        let mut v: Vec<usize> = (0..10).collect();
        spread(&mut v, key);
        let mut sorted = v.clone();
        sorted.sort();
        assert_eq!(sorted, (0..10).collect::<Vec<_>>());
        let repeats = v.windows(2).filter(|w| key(w[0]) == key(w[1])).count();
        assert_eq!(repeats, 0, "{v:?}");
        // unknown artists (0) may follow each other
        let mut u = vec![1, 2, 3];
        spread(&mut u, |_| 0);
        assert_eq!(u, vec![1, 2, 3]);
    }
}
