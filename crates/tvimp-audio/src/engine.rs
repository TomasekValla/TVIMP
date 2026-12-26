//! The player engine: one decoder thread that owns the file and the DSP chain, feeds the device
//! thread through the ring and handles commands (play / pause / seek / loop / device / sound
//! controls). Pausing either releases the device (default: other apps get it back) or keeps it open
//! and plays silence. A seek while playing flushes the ring without reopening the device; the
//! decoder seeks sample-exactly. The ring is kept ~100 ms full, so a knob is heard right away.
//! Mono files play as stereo (the same samples on both sides: still bit-perfect, and width / 8D
//! need two channels).

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use crate::decode::{Decoder, SourceFormat};
use crate::dsp::{Chain, Meters, Params};
use crate::output::{fidelity, DeviceFormat, DeviceInfo, Fidelity, ShareMode};
use crate::ring::{ring, Producer};
#[cfg(not(any(windows, target_os = "linux")))]
use crate::Error;

#[cfg(any(windows, target_os = "linux"))]
use crate::output::sys::Stream;

/// What happens to the device while paused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PauseBehavior {
    /// Close the device on pause (exclusive mode would otherwise mute every other app).
    Release,
    /// Keep it open and play silence (instant resume).
    Keep,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutputSettings {
    /// `None` = the system default device.
    pub device: Option<String>,
    pub mode: ShareMode,
    pub pause: PauseBehavior,
    /// Silence played after the device opened in exclusive mode, before the music (ms): some DACs fade in for a moment
    /// after they lock onto a new stream, one channel after the other, and swallow the start.
    pub settle_ms: u32,
}

impl Default for OutputSettings {
    fn default() -> Self {
        Self { device: None, mode: ShareMode::Exclusive, pause: PauseBehavior::Release, settle_ms: 0 }
    }
}

/// Where the sound goes right now (for the indicator).
#[derive(Debug, Clone, PartialEq)]
pub struct OutputStatus {
    pub device: DeviceInfo,
    pub format: DeviceFormat,
    pub mode: ShareMode,
    pub fidelity: Fidelity,
    /// The file that plays now.
    pub source: SourceFormat,
    /// Exclusive was asked for but failed; the reason (the stream then runs shared).
    pub fallback: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    /// Device opened (or reopened after a resume / device change).
    Output(OutputStatus),
    /// Device released (paused with `PauseBehavior::Release`, or stopped).
    Released,
    Playing(bool),
    /// The track ended (not sent while looping).
    Ended,
    /// The device reached the queued next track (`Player::queue_next`): gapless or crossfaded, no new player.
    Advanced(u64),
    Error(String),
    /// The device went away while playing (its name): playback paused where it was.
    DeviceLost(String),
    /// The sound had gaps (at most one report a second).
    Gaps(Gaps),
}

/// Where the sound was interrupted, to tell a slow decoder from a late device thread.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Gaps {
    /// The decoder had not prepared enough.
    pub empty: u64,
    /// The device thread woke up after the device had run dry.
    pub late: u64,
    /// The longest pause between two rounds of the decoder thread, ms.
    pub stall_ms: u64,
}

pub type EventSink = Box<dyn Fn(Event) + Send>;

/// The track to follow the current one without a gap (or crossfaded over `crossfade_frames`).
pub struct Next {
    pub decoder: Decoder,
    /// The caller's id of this track (comes back in `Event::Advanced`).
    pub tag: u64,
    pub crossfade_frames: u64,
    /// The loudness normalization of this track (dB). The engine switches to it exactly where the track starts
    /// (after a crossfade, at its end): switching it from outside at the start of a crossfade changed the level of
    /// the track still fading out.
    pub norm_db: f64,
}

enum Cmd {
    Queue(Option<Box<Next>>),
    Switch(Box<Next>, EventSink),
    Play,
    Pause,
    Seek(u64),
    SetLoop(bool),
    SetOutput(OutputSettings),
    SetDsp(Box<Params>),
    Quit,
}

/// Output frame `out` (counted since the last seek) plays source frame `src`; later output frames
/// advance at `tempo` source frames each.
#[derive(Debug, Clone, Copy)]
struct Marker {
    out: u64,
    src: u64,
    tempo: f64,
    /// Which track these frames belong to (0 = the one the player was created with).
    track: u64,
}

/// State read by the UI without asking the decoder thread.
struct Shared {
    /// Output frames taken by the device since the last seek / open.
    consumed: AtomicU64,
    /// Maps output frames back to the track (tempo changes the ratio).
    markers: Mutex<VecDeque<Marker>>,
    playing: AtomicBool,
    /// The decoder reached the end of the file and everything left is queued.
    eof: AtomicBool,
    underruns: AtomicU64,
    /// Flush handshake: the decoder bumps `epoch`, the device thread clears the ring and stores it in
    /// `acked`.
    epoch: AtomicU64,
    acked: AtomicU64,
    paused_output: AtomicBool,
    /// Applied on the device thread so it acts at once.
    muted: AtomicBool,
    /// Switches to another track that the decoder thread has not done yet (`Player::switch_to`).
    switching: AtomicU64,
    /// The DSP chain is changing the samples (not bypassed).
    dsp_active: AtomicBool,
    /// What the dynamics stages did since the UI last asked.
    meters: Mutex<Meters>,
    /// Length in frames of the track the device plays now (u64::MAX = unknown).
    total: AtomicU64,
    /// The last samples handed to the device (mono), for the spectrum and the visualizer. The
    /// device thread only `try_lock`s it, so the audio never waits for the UI.
    scope: Mutex<Scope>,
}

/// Ring of recent mono samples.
pub struct Scope {
    buf: Vec<f32>,
    pos: usize,
}

const SCOPE_LEN: usize = 16384;

impl Scope {
    fn push(&mut self, interleaved: &[i32], ch: usize) {
        for fr in interleaved.chunks_exact(ch) {
            let m = fr.iter().map(|s| *s as f32).sum::<f32>() / (ch as f32 * 2_147_483_648.0);
            self.buf[self.pos] = m;
            self.pos = (self.pos + 1) % SCOPE_LEN;
        }
    }

    /// The newest `n` samples, oldest first.
    fn latest(&self, n: usize) -> Vec<f32> {
        let n = n.min(SCOPE_LEN);
        (0..n).map(|i| self.buf[(self.pos + SCOPE_LEN - n + i) % SCOPE_LEN]).collect()
    }
}

impl Shared {
    fn position(&self) -> u64 {
        self.place().1
    }

    /// The track the device is in and the frame of it. The decoder is ahead: around a join it is in the next one.
    fn place(&self) -> (u64, u64) {
        let c = self.consumed.load(Ordering::Acquire);
        let m = self.markers.lock().unwrap();
        let mk = m.iter().rev().find(|k| k.out <= c).or(m.front()).copied();
        mk.map_or((0, 0), |k| (k.track, k.src + (c.saturating_sub(k.out) as f64 * k.tempo) as u64))
    }
}

pub struct Player {
    tx: Sender<Cmd>,
    shared: Arc<Shared>,
    info: SourceFormat,
    total: Option<u64>,
    thread: Option<JoinHandle<()>>,
    status: Arc<Mutex<Option<OutputStatus>>>,
}

impl Drop for Player {
    fn drop(&mut self) {
        let _ = self.tx.send(Cmd::Quit);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl Player {
    /// Takes an opened decoder; nothing plays until `play`.
    pub fn new(decoder: Decoder, settings: OutputSettings, events: EventSink) -> Player {
        let info = decoder.info().clone();
        let total = decoder.total_frames();
        let shared = Arc::new(Shared {
            consumed: AtomicU64::new(0),
            markers: Mutex::new(VecDeque::from([Marker { out: 0, src: 0, tempo: 1.0, track: 0 }])),
            playing: AtomicBool::new(false),
            eof: AtomicBool::new(false),
            underruns: AtomicU64::new(0),
            epoch: AtomicU64::new(0),
            acked: AtomicU64::new(0),
            paused_output: AtomicBool::new(false),
            muted: AtomicBool::new(false),
            switching: AtomicU64::new(0),
            dsp_active: AtomicBool::new(false),
            meters: Mutex::new(Meters::default()),
            total: AtomicU64::new(total.unwrap_or(u64::MAX)),
            scope: Mutex::new(Scope { buf: vec![0.0; SCOPE_LEN], pos: 0 }),
        });
        let status = Arc::new(Mutex::new(None));
        let (tx, rx) = mpsc::channel();
        let (sh, st) = (shared.clone(), status.clone());
        let thread = std::thread::Builder::new()
            .name("audio-decode".into())
            .spawn(move || Worker::new(decoder, settings, sh, st, events).run(rx))
            .ok();
        Player { tx, shared, info, total, thread, status }
    }

    pub fn info(&self) -> &SourceFormat {
        &self.info
    }

    /// Length of the track the device plays now (changes on `Event::Advanced`).
    pub fn duration_frames(&self) -> Option<u64> {
        let t = self.shared.total.load(Ordering::Acquire);
        if t == u64::MAX {
            self.total
        } else {
            Some(t)
        }
    }

    /// Current position in source frames (what the device has been given, mapped back through the
    /// tempo; WASAPI exclusive adds only its few-millisecond buffer on top).
    pub fn position(&self) -> u64 {
        if self.shared.switching.load(Ordering::Acquire) > 0 {
            return 0;
        }
        let p = self.shared.position();
        self.duration_frames().map_or(p, |t| p.min(t))
    }

    /// Another track can start on the device as it is open now: exclusive mode, the same rate and channels, deep enough.
    pub fn can_switch(&self, d: &Decoder) -> bool {
        let ch = |c: u16| if c == 1 { 2 } else { c };
        let i = d.info();
        let open = self.is_playing() || self.shared.paused_output.load(Ordering::Acquire);
        open && d.total_frames().is_some()
            && i.rate == self.info.rate
            && ch(i.channels) == ch(self.info.channels)
            && self.output().is_some_and(|s| s.mode == ShareMode::Exclusive && i.bits.is_none_or(|b| b <= s.format.valid_bits as u32))
    }

    /// Plays another track at once without closing the device (see `can_switch`): a DAC does not have to lock on again,
    /// and nothing of the start is lost. From here on the events go to `events`.
    pub fn switch_to(&self, next: Next, events: EventSink) {
        self.shared.switching.fetch_add(1, Ordering::AcqRel);
        self.shared.total.store(next.decoder.total_frames().unwrap_or(u64::MAX), Ordering::Release);
        if self.tx.send(Cmd::Switch(Box::new(next), events)).is_err() {
            self.shared.switching.fetch_sub(1, Ordering::AcqRel);
        }
    }

    /// The track to follow (replaces an earlier one; `None` clears it). It plays gaplessly when its sample rate and
    /// channels match, otherwise the engine ends normally and the caller starts it in a new player.
    pub fn queue_next(&self, next: Option<Next>) {
        let _ = self.tx.send(Cmd::Queue(next.map(Box::new)));
    }

    pub fn is_playing(&self) -> bool {
        self.shared.playing.load(Ordering::Acquire)
    }

    pub fn underruns(&self) -> u64 {
        self.shared.underruns.load(Ordering::Relaxed)
    }

    /// The newest `n` mono samples that went to the device (for analysis; silence while paused).
    pub fn scope(&self, n: usize) -> Vec<f32> {
        self.shared.scope.lock().map(|s| s.latest(n)).unwrap_or_default()
    }

    /// The sound controls are changing the samples right now.
    pub fn dsp_active(&self) -> bool {
        self.shared.dsp_active.load(Ordering::Acquire)
    }

    /// The limiter's deepest reduction since the last call, the leveler's gain and the compressor's reduction now.
    pub fn take_meters(&self) -> Meters {
        let Ok(mut m) = self.shared.meters.lock() else { return Meters::default() };
        let now = *m;
        m.limit_db = 0.0;
        now
    }

    pub fn output(&self) -> Option<OutputStatus> {
        self.status.lock().ok().and_then(|s| s.clone())
    }

    pub fn play(&self) {
        let _ = self.tx.send(Cmd::Play);
    }

    pub fn pause(&self) {
        let _ = self.tx.send(Cmd::Pause);
    }

    pub fn seek(&self, frame: u64) {
        let _ = self.tx.send(Cmd::Seek(frame));
    }

    pub fn set_loop(&self, on: bool) {
        let _ = self.tx.send(Cmd::SetLoop(on));
    }

    pub fn set_muted(&self, on: bool) {
        self.shared.muted.store(on, Ordering::Release);
    }

    /// Sound controls (neutral `Params` = bypass, bit-identical samples).
    pub fn set_dsp(&self, params: Params) {
        let _ = self.tx.send(Cmd::SetDsp(Box::new(params)));
    }

    pub fn set_output(&self, settings: OutputSettings) {
        let _ = self.tx.send(Cmd::SetOutput(settings));
    }
}

/// The mix of a crossfade is stored this much quieter (24 dB of room): two loud tracks together go over full scale, and
/// clipping them here, before the normalization turns them down, crackled in the middle of the fade.
const MIX_ROOM: f64 = 16.0;

/// A running crossfade: the next track decodes alongside the end of the current one.
struct Xf {
    dec: Decoder,
    tag: u64,
    mono: bool,
    crossfade_frames: u64,
    /// The incoming track's normalization, and its gain relative to the outgoing one (the chain keeps the outgoing
    /// track's gain until the fade is over).
    norm_b: f64,
    rel: f64,
    /// Frame of the outgoing track the fade began at.
    from: u64,
    /// Frames the fade lasts and has done.
    len: u64,
    done: u64,
    a: Vec<i32>,
    b: Vec<i32>,
}

/// The track the decoder has just left, kept while the device still plays its end.
struct Past {
    dec: Decoder,
    tag: u64,
    mono: bool,
    norm: f64,
    /// How the track after it was joined.
    crossfade_frames: u64,
}

struct Worker {
    dec: Decoder,
    /// The queued next track and the running crossfade into it.
    next: Option<Box<Next>>,
    xf: Option<Xf>,
    past: Option<Past>,
    /// The last sound settings sent, the normalization the chain uses now, and one to switch to before the next block.
    dsp: Option<Params>,
    norm_cur: f64,
    norm_switch: Option<f64>,
    /// The decoded track's tag, the track the device is in, the frames decoded after a crossfade.
    cur_tag: u64,
    device_track: u64,
    totals: std::collections::HashMap<u64, u64>,
    /// Bit depth of each queued track's file (`None` = lossy), by tag.
    formats: std::collections::HashMap<u64, SourceFormat>,
    carry: Vec<i32>,
    carry_src: u64,
    tmp: Vec<i32>,
    /// Source format as played: mono becomes stereo.
    info: SourceFormat,
    mono: bool,
    chain: Option<Chain>,
    settings: OutputSettings,
    shared: Arc<Shared>,
    status: Arc<Mutex<Option<OutputStatus>>>,
    events: EventSink,
    #[cfg(any(windows, target_os = "linux"))]
    stream: Option<Stream>,
    prod: Option<Producer>,
    /// Processed samples not yet in the ring.
    pending: Vec<i32>,
    scratch: Vec<i32>,
    /// How much quieter `scratch` is stored than it is (`MIX_ROOM` in a crossfade).
    scratch_scale: f64,
    processed: Vec<i32>,
    /// Output frames produced since the last seek.
    out_written: u64,
    /// Bit depth of the device (dither target while the DSP runs).
    dither_bits: u32,
    looping: bool,
    playing: bool,
    ended: bool,
}

/// Ring capacity: one second of audio.
fn ring_samples(info: &SourceFormat) -> usize {
    info.rate as usize * info.channels as usize
}

/// How far ahead the ring is filled: short (100 ms), so the sound controls react at once.
fn fill_target(info: &SourceFormat) -> usize {
    ring_samples(info) / 10
}

/// What the device thread runs: flush on a seek, silence while paused (keep mode), mute.
/// `lead`: samples of silence before the music (`OutputSettings::settle_ms`).
fn make_fill(sh: Arc<Shared>, mut cons: crate::ring::Consumer, ch: usize, mut lead: usize) -> crate::output::Fill {
    let mut seen = sh.epoch.load(Ordering::Acquire);
    Box::new(move |out: &mut [i32]| {
        let e = sh.epoch.load(Ordering::Acquire);
        if e != seen {
            // a seek: drop the old audio; this one period stays silent on purpose
            cons.clear();
            seen = e;
            sh.acked.store(e, Ordering::Release);
            return 0;
        }
        if sh.paused_output.load(Ordering::Acquire) {
            return 0;
        }
        if lead > 0 {
            lead = lead.saturating_sub(out.len());
            out.fill(0);
            return out.len();
        }
        let n = cons.pop(out);
        sh.consumed.fetch_add((n / ch) as u64, Ordering::AcqRel);
        if n < out.len() && !sh.eof.load(Ordering::Acquire) {
            sh.underruns.fetch_add(1, Ordering::Relaxed);
        }
        if sh.muted.load(Ordering::Acquire) {
            out[..n].fill(0);
        }
        if let Ok(mut sc) = sh.scope.try_lock() {
            sc.push(&out[..n], ch);
        }
        n
    })
}

/// Watches the gap counters from the decoder thread's loop.
#[derive(Default)]
struct GapWatch {
    empty: u64,
    late: u64,
    found: Gaps,
    last_round: Option<std::time::Instant>,
    last_report: Option<std::time::Instant>,
}

impl GapWatch {
    fn round(&mut self, now: std::time::Instant, playing: bool, empty: u64, late: u64) -> Option<Gaps> {
        // `late` starts over with every new stream
        self.found.empty += empty.saturating_sub(self.empty);
        self.found.late += if late >= self.late { late - self.late } else { late };
        (self.empty, self.late) = (empty, late);
        if let (true, Some(t)) = (playing, self.last_round) {
            self.found.stall_ms = self.found.stall_ms.max(now.duration_since(t).as_millis() as u64);
        }
        self.last_round = playing.then_some(now);
        if self.last_report.is_some_and(|t| now.duration_since(t) < Duration::from_secs(1)) {
            return None;
        }
        self.last_report = Some(now);
        let g = std::mem::take(&mut self.found);
        (g.empty > 0 || g.late > 0).then_some(g)
    }
}

impl Worker {
    fn new(dec: Decoder, settings: OutputSettings, shared: Arc<Shared>, status: Arc<Mutex<Option<OutputStatus>>>, events: EventSink) -> Self {
        let mut info = dec.info().clone();
        let mono = info.channels == 1;
        if mono {
            info.channels = 2;
        }
        // the chain is stereo; multichannel files play untouched
        let chain = (info.channels == 2).then(|| Chain::new(info.rate));
        let mut totals = std::collections::HashMap::new();
        if let Some(t) = dec.total_frames() {
            totals.insert(0, t);
        }
        Worker {
            dec,
            next: None,
            xf: None,
            past: None,
            dsp: None,
            norm_cur: 0.0,
            norm_switch: None,
            cur_tag: 0,
            device_track: 0,
            totals,
            formats: std::collections::HashMap::from([(0, info.clone())]),
            carry: Vec::new(),
            carry_src: 0,
            tmp: Vec::new(),
            info,
            mono,
            chain,
            settings,
            shared,
            status,
            events,
            #[cfg(any(windows, target_os = "linux"))]
            stream: None,
            prod: None,
            pending: Vec::new(),
            scratch: Vec::new(),
            scratch_scale: 1.0,
            processed: Vec::new(),
            out_written: 0,
            dither_bits: 32,
            looping: false,
            playing: false,
            ended: false,
        }
    }

    fn run(mut self, rx: Receiver<Cmd>) {
        #[cfg(any(windows, target_os = "linux"))]
        crate::output::sys::audio_priority();
        let mut watch = GapWatch::default();
        loop {
            // playing: top up the ring every few ms; paused: just wait for commands
            let wait = if self.playing { Duration::from_millis(5) } else { Duration::from_secs(3600) };
            match rx.recv_timeout(wait) {
                Ok(Cmd::Quit) | Err(RecvTimeoutError::Disconnected) => break,
                Ok(cmd) => self.command(cmd),
                Err(RecvTimeoutError::Timeout) => {}
            }
            if self.playing {
                self.watch_device();
                self.pump();
                self.check_end();
            }
            let late = self.late();
            if let Some(g) = watch.round(std::time::Instant::now(), self.playing, self.shared.underruns.load(Ordering::Relaxed), late) {
                (self.events)(Event::Gaps(g));
            }
        }
        self.close();
    }

    #[cfg(any(windows, target_os = "linux"))]
    fn late(&self) -> u64 {
        self.stream.as_ref().map_or(0, |s| s.late.load(Ordering::Relaxed))
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    fn late(&self) -> u64 {
        0
    }

    /// The device went away: pause where the music was (like the big players: headphones out = silence, not the
    /// speakers). The Windows default changed (headphones plugged in): continue there.
    fn watch_device(&mut self) {
        let Some(s) = &self.stream else { return };
        if s.lost.load(Ordering::Acquire) {
            let name = s.device.name.clone();
            self.close_here();
            self.set_playing(false);
            (self.events)(Event::DeviceLost(name));
        } else if s.moved.load(Ordering::Acquire) {
            self.close_here();
            if !self.open() {
                self.set_playing(false);
            }
        }
    }

    /// A paused stream whose device went away is thrown away before playing again.
    fn drop_dead_stream(&mut self) {
        if self.stream.as_ref().is_some_and(|s| s.lost.load(Ordering::Acquire) || s.moved.load(Ordering::Acquire)) {
            self.close_here();
        }
    }

    fn command(&mut self, cmd: Cmd) {
        match cmd {
            Cmd::Queue(mut n) => {
                // shared mode (the system mixer, our own converter in front of it): a next track at another rate is
                // converted to this stream's rate, so it crossfades / joins like any other (bit-perfect never converts)
                if let Some(n) = n.as_mut() {
                    let ch = |c: u16| if c == 1 { 2 } else { c };
                    let i = n.decoder.info();
                    if self.settings.mode == ShareMode::Shared && i.rate != self.info.rate && ch(i.channels) == ch(self.info.channels) {
                        n.decoder.convert_to(self.info.rate);
                    }
                }
                if let Some(t) = n.as_ref().and_then(|n| n.decoder.total_frames()) {
                    self.totals.insert(n.as_ref().map_or(0, |n| n.tag), t);
                }
                if let Some(n) = &n {
                    self.formats.insert(n.tag, n.decoder.info().clone());
                }
                self.next = n;
            }
            Cmd::Switch(n, events) => self.switch(*n, events),
            Cmd::Play => self.play(),
            Cmd::Pause => self.pause(),
            Cmd::Seek(frame) => self.seek(frame),
            Cmd::SetLoop(on) => self.looping = on,
            Cmd::SetOutput(s) => {
                self.settings = s;
                if self.stream_open() {
                    // reopen at the current position on the new device / mode
                    self.close_here();
                    if self.playing {
                        self.open();
                    }
                }
            }
            Cmd::SetDsp(p) => {
                // debug builds: `TVIMP_AUDIO_LOG=1` logs what the sound controls send
                if cfg!(debug_assertions) && std::env::var_os("TVIMP_AUDIO_LOG").is_some() {
                    eprintln!(
                        "[audio] dsp: volume {:.1} filter {:.1} tempo {:.3} pitch {:.2} nc {:.0} reverb {:.0} echo {:.0} fb {:.0} width {:.0} 8d {:.0} norm {:.1} dB neutral {} chain {}",
                        p.volume, p.filter, p.tempo, p.pitch, p.nightcore, p.reverb, p.echo, p.feedback, p.width, p.rotate, p.norm_db, p.neutral(), self.chain.is_some()
                    );
                }
                // during a crossfade (and until its end is processed) the chain keeps the outgoing track's
                // normalization; the incoming one is scaled in the mix
                self.dsp = Some((*p).clone());
                let mut p = p;
                if self.xf.is_some() || self.norm_switch.is_some() {
                    p.norm_db = self.norm_cur;
                } else {
                    self.norm_cur = p.norm_db;
                }
                if let Some(c) = &mut self.chain {
                    c.set(&p);
                    // nothing played since the start / the last seek: no glide from the old values
                    if self.out_written == 0 {
                        c.snap();
                    }
                    self.shared.dsp_active.store(!c.bypassed(), Ordering::Release);
                }
            }
            Cmd::Quit => {}
        }
    }

    #[cfg(any(windows, target_os = "linux"))]
    fn stream_open(&self) -> bool {
        self.stream.is_some()
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    fn stream_open(&self) -> bool {
        false
    }

    fn set_playing(&mut self, on: bool) {
        if self.playing != on {
            self.playing = on;
            self.shared.playing.store(on, Ordering::Release);
            (self.events)(Event::Playing(on));
        }
    }

    fn play(&mut self) {
        if self.ended {
            // play after the end starts over, like the web player
            self.restart_at(0);
        }
        self.shared.paused_output.store(false, Ordering::Release);
        self.drop_dead_stream();
        if !self.stream_open() && !self.open() {
            return;
        }
        self.set_playing(true);
    }

    fn pause(&mut self) {
        if !self.playing {
            return;
        }
        self.set_playing(false);
        match self.settings.pause {
            PauseBehavior::Keep if self.stream_open() => self.shared.paused_output.store(true, Ordering::Release),
            _ => {
                // the ring is lost with the stream: continue later exactly where the device stopped
                self.close_here();
            }
        }
    }

    fn seek(&mut self, frame: u64) {
        let (track, _) = self.shared.place();
        let frame = self.totals.get(&track).map_or(frame, |t| frame.min(*t));
        self.restart_at(frame);
        if self.stream_open() {
            // decode the new spot first, so the ring is refilled right after the flush
            let ahead = fill_target(&self.info);
            while self.pending.len() < ahead && !self.shared.eof.load(Ordering::Acquire) {
                self.decode_more();
            }
            // flush handshake: the device thread empties the ring on its next wake-up
            let e = self.shared.epoch.fetch_add(1, Ordering::AcqRel) + 1;
            let t0 = std::time::Instant::now();
            while self.shared.acked.load(Ordering::Acquire) != e && t0.elapsed() < Duration::from_millis(500) {
                std::thread::sleep(Duration::from_millis(1));
            }
            // old samples played meanwhile do not count for the new position
            self.shared.consumed.store(0, Ordering::Release);
            if self.playing || self.settings.pause == PauseBehavior::Keep {
                self.pump();
            }
        }
    }

    /// Closes the device; playing again goes on exactly from here.
    fn close_here(&mut self) {
        let (track, frame) = self.shared.place();
        self.close();
        self.restart_in(track, frame, true);
    }

    /// Goes on from where the device is, with nothing queued.
    fn restart_here(&mut self) {
        let (track, frame) = self.shared.place();
        self.restart_in(track, frame, true);
    }

    /// Goes on at `frame` of the track the device is in; the position reads `frame` from now on.
    fn restart_at(&mut self, frame: u64) {
        let (track, _) = self.shared.place();
        self.restart_in(track, frame, false);
    }

    /// `track` is the one that is heard. Around a join the decoder may be in the next one already, or in a crossfade of
    /// both; `keep_fade`: a crossfade the device is in goes on from there (a seek ends it).
    fn restart_in(&mut self, track: u64, frame: u64, keep_fade: bool) {
        self.pending.clear();
        self.carry.clear();
        // the normalization to go on with, when it is not the one the chain has
        let mut norm = None;
        if let Some(mut xf) = self.xf.take() {
            if xf.tag != track {
                // the fade was only decoded ahead: it comes again at the end of this track
                let _ = xf.dec.seek(0);
                self.requeue(Next { decoder: xf.dec, tag: xf.tag, crossfade_frames: xf.crossfade_frames, norm_db: xf.norm_b });
            } else if keep_fade && frame < xf.len {
                if let Err(e) = xf.dec.seek(frame) {
                    (self.events)(Event::Error(e.to_string()));
                }
                xf.done = frame;
                xf.a.clear();
                xf.b.clear();
                self.xf = Some(xf);
            } else {
                self.dec = xf.dec;
                self.mono = xf.mono;
                self.cur_tag = xf.tag;
                norm = Some(xf.norm_b);
            }
        } else if let Some(past) = self.past.take_if(|p| p.tag == track && track != self.cur_tag) {
            let mut dec = std::mem::replace(&mut self.dec, past.dec);
            let _ = dec.seek(0);
            let norm_db = self.norm_switch.take().unwrap_or(self.norm_cur);
            self.requeue(Next { decoder: dec, tag: self.cur_tag, crossfade_frames: past.crossfade_frames, norm_db });
            self.mono = past.mono;
            self.cur_tag = past.tag;
            norm = Some(past.norm);
        }
        self.past = None;
        // in a crossfade that goes on, the outgoing track is at the same moment of the fade
        let own = self.xf.as_ref().map_or(frame, |x| x.from + frame);
        if let Err(e) = self.dec.seek(own) {
            (self.events)(Event::Error(e.to_string()));
        }
        if let Some(c) = &mut self.chain {
            // reverb / echo tails and the time-stretch history belong to the old spot
            c.reset();
            if self.xf.is_some() {
                c.hold(true);
            }
        }
        if let Some(n) = norm {
            self.norm_switch = None;
            self.set_norm(n);
        }
        self.out_written = 0;
        let track = self.xf.as_ref().map_or(self.cur_tag, |x| x.tag);
        *self.shared.markers.lock().unwrap() = VecDeque::from([Marker { out: 0, src: frame, tempo: 1.0, track }]);
        self.shared.consumed.store(0, Ordering::Release);
        self.shared.eof.store(false, Ordering::Release);
        self.ended = false;
    }

    /// A track the decoder had already begun is the next one again (unless another one was chosen meanwhile).
    fn requeue(&mut self, next: Next) {
        if self.next.is_none() {
            self.next = Some(Box::new(next));
        }
    }

    /// Decode until the ring holds `fill_target` (or the file ends).
    fn pump(&mut self) {
        let target = fill_target(&self.info);
        let cap = ring_samples(&self.info).next_power_of_two();
        if self.prod.is_none() {
            // the ring is created with the stream; before that decode ahead into `pending`
            while self.pending.len() < target && !self.shared.eof.load(Ordering::Acquire) {
                self.decode_more();
            }
            return;
        }
        loop {
            let queued = cap.saturating_sub(self.prod.as_ref().map_or(cap, |p| p.free()));
            if queued >= target {
                break;
            }
            if !self.pending.is_empty() {
                let want = (target - queued).min(self.pending.len());
                let n = self.prod.as_mut().map_or(0, |p| p.push(&self.pending[..want]));
                self.pending.drain(..n);
                if n < want {
                    break;
                }
                continue;
            }
            if self.shared.eof.load(Ordering::Acquire) {
                break;
            }
            self.decode_more();
        }
        // forget markers the device has passed (keep the one it is in)
        let c = self.shared.consumed.load(Ordering::Acquire);
        let track = {
            let mut m = self.shared.markers.lock().unwrap();
            while m.len() > 1 && m[1].out <= c {
                m.pop_front();
            }
            m.front().map_or(self.device_track, |k| k.track)
        };
        if self.past.as_ref().is_some_and(|p| p.tag != track) {
            self.past = None;
        }
        if track != self.device_track {
            self.device_track = track;
            self.shared.total.store(self.totals.get(&track).copied().unwrap_or(u64::MAX), Ordering::Release);
            (self.events)(Event::Advanced(track));
            self.source_changed(track);
        }
    }

    /// The device is in another track of the same stream now: whether that one is bit-perfect depends on its own file.
    fn source_changed(&mut self, track: u64) {
        let Some(f) = self.formats.get(&track) else { return };
        (self.info.bits, self.info.codec) = (f.bits, f.codec.clone());
        let status = self.status.lock().ok().and_then(|mut s| {
            let st = s.as_mut()?;
            let now = fidelity(&self.info, &st.format, st.mode, &st.device);
            (now != st.fidelity || self.info != st.source).then(|| {
                (st.fidelity, st.source) = (now, self.info.clone());
                st.clone()
            })
        });
        if let Some(s) = status {
            (self.events)(Event::Output(s));
        }
    }

    /// Another track from its start, on the device as it is open (`Player::switch_to`). Whatever was queued, fading or
    /// decoded ahead goes.
    fn switch(&mut self, n: Next, events: EventSink) {
        self.events = events;
        (self.next, self.xf, self.past, self.norm_switch) = (None, None, None, None);
        self.mono = n.decoder.info().channels == 1;
        self.totals.insert(n.tag, n.decoder.total_frames().unwrap_or(u64::MAX));
        self.formats.insert(n.tag, n.decoder.info().clone());
        self.dec = n.decoder;
        (self.cur_tag, self.device_track) = (n.tag, n.tag);
        self.set_norm(n.norm_db);
        *self.shared.markers.lock().unwrap() = VecDeque::from([Marker { out: 0, src: 0, tempo: 1.0, track: n.tag }]);
        self.seek(0);
        self.shared.total.store(self.totals.get(&n.tag).copied().unwrap_or(u64::MAX), Ordering::Release);
        self.shared.switching.fetch_sub(1, Ordering::AcqRel);
        self.source_changed(n.tag);
        // the new listener has heard nothing yet
        if let Some(s) = self.status.lock().ok().and_then(|s| s.clone()).filter(|_| self.stream_open()) {
            (self.events)(Event::Output(s));
        }
        (self.events)(Event::Playing(self.playing));
    }

    /// The device can go on with this track as it is: its rate, its channels, and in exclusive mode all of its bits.
    fn compatible(&self, d: &Decoder) -> bool {
        let i = d.info();
        let ch = if i.channels == 1 { 2 } else { i.channels };
        let deep_enough = self.settings.mode == ShareMode::Shared || i.bits.is_none_or(|b| b <= self.dither_bits);
        i.rate == self.info.rate && ch == self.info.channels && deep_enough
    }

    fn map_into(out: &mut Vec<i32>, src: &[i32], mono: bool) {
        if mono {
            out.extend(src.iter().flat_map(|s| [*s, *s]));
        } else {
            out.extend_from_slice(src);
        }
    }

    /// The next block of source samples (stereo-mapped) into `scratch`, with the source frame and track it starts at.
    /// Handles gapless switching and crossfades. `None` = nothing more to play.
    fn next_raw(&mut self) -> Result<Option<(u64, u64)>, crate::Error> {
        // a crossfade ended with the last block: from this one on, the new track's own normalization
        if let Some(n) = self.norm_switch.take() {
            if let Some(c) = &mut self.chain {
                c.hold(false);
            }
            self.set_norm(n);
        }
        self.scratch_scale = 1.0;
        let ch = self.info.channels as usize;
        // start a crossfade when the current track is within the fade of its end
        if self.xf.is_none() && !self.looping {
            let start = match (&self.next, self.dec.total_frames()) {
                (Some(n), Some(t)) if n.crossfade_frames > 0 && self.compatible(&n.decoder) => {
                    let left = t.saturating_sub(self.dec.position());
                    left > 0 && left <= n.crossfade_frames
                }
                _ => false,
            };
            if start {
                let n = self.next.take().expect("checked above");
                let left = self.dec.total_frames().unwrap_or(0).saturating_sub(self.dec.position()).max(1);
                let mono = n.decoder.info().channels == 1;
                let rel = if self.chain.is_some() { 10f64.powf((n.norm_db - self.norm_cur) / 20.0) } else { 1.0 };
                if let Some(c) = &mut self.chain {
                    c.hold(true);
                }
                self.xf = Some(Xf {
                    dec: n.decoder,
                    tag: n.tag,
                    mono,
                    crossfade_frames: n.crossfade_frames,
                    norm_b: n.norm_db,
                    rel,
                    from: self.dec.position(),
                    len: left,
                    done: 0,
                    a: Vec::new(),
                    b: Vec::new(),
                });
            }
        }
        if self.xf.is_some() {
            let want = 2048 * ch;
            let mut a_eof = false;
            while self.xf.as_ref().is_some_and(|x| x.a.len() < want) {
                self.tmp.clear();
                if self.dec.next(&mut self.tmp)? {
                    let (mono, tmp) = (self.mono, std::mem::take(&mut self.tmp));
                    if let Some(x) = self.xf.as_mut() {
                        Self::map_into(&mut x.a, &tmp, mono);
                    }
                    self.tmp = tmp;
                } else {
                    a_eof = true;
                    break;
                }
            }
            let xf = self.xf.as_mut().expect("crossfade");
            let mut b_eof = false;
            while xf.b.len() < want {
                self.tmp.clear();
                if xf.dec.next(&mut self.tmp)? {
                    Self::map_into(&mut xf.b, &self.tmp, xf.mono);
                } else {
                    b_eof = true;
                    break;
                }
            }
            let src_b = xf.dec.position().saturating_sub((xf.b.len() / ch) as u64);
            let n = if a_eof { xf.b.len() / ch } else { (xf.a.len().min(xf.b.len())) / ch };
            self.scratch.clear();
            // more than two channels play without the chain and its limiter: a plain fade, which cannot get louder
            let (equal_power, scale) = if self.chain.is_some() { (true, MIX_ROOM) } else { (false, 1.0) };
            self.scratch_scale = scale;
            for f in 0..n {
                let x = ((xf.done + f as u64) as f64 / xf.len as f64).min(1.0);
                let (ga, gb) = if equal_power { ((x * std::f64::consts::FRAC_PI_2).cos(), (x * std::f64::consts::FRAC_PI_2).sin()) } else { (1.0 - x, x) };
                let (ga, gb) = (ga / scale, gb * xf.rel / scale);
                for c in 0..ch {
                    let a = xf.a.get(f * ch + c).copied().unwrap_or(0) as f64;
                    let b = xf.b.get(f * ch + c).copied().unwrap_or(0) as f64;
                    self.scratch.push((a * ga + b * gb).clamp(i32::MIN as f64, i32::MAX as f64) as i32);
                }
            }
            let na = (n * ch).min(xf.a.len());
            xf.a.drain(..na);
            xf.b.drain(..n * ch);
            xf.done += n as u64;
            let tag = xf.tag;
            if (a_eof && xf.a.is_empty()) || xf.done >= xf.len || (b_eof && xf.b.is_empty()) {
                let xf = self.xf.take().expect("crossfade");
                self.carry_src = xf.dec.position().saturating_sub((xf.b.len() / ch) as u64);
                self.carry = xf.b;
                self.leave(xf.dec, xf.mono, xf.tag, xf.crossfade_frames);
                self.norm_switch = Some(xf.norm_b);
            }
            if n == 0 && self.xf.is_none() && self.carry.is_empty() {
                return self.next_raw();
            }
            return Ok(Some((src_b, tag)));
        }
        if !self.carry.is_empty() {
            self.scratch.clear();
            self.scratch.append(&mut self.carry);
            return Ok(Some((self.carry_src, self.cur_tag)));
        }
        loop {
            let src = self.dec.position();
            self.tmp.clear();
            if self.dec.next(&mut self.tmp)? {
                self.scratch.clear();
                let tmp = std::mem::take(&mut self.tmp);
                Self::map_into(&mut self.scratch, &tmp, self.mono);
                self.tmp = tmp;
                return Ok(Some((src, self.cur_tag)));
            }
            if self.looping {
                self.dec.seek(0)?;
                continue;
            }
            // gapless: the queued track takes over when the device can play it as it is
            if self.next.as_ref().is_some_and(|n| self.compatible(&n.decoder)) {
                let n = self.next.take().expect("checked above");
                let mono = n.decoder.info().channels == 1;
                self.leave(n.decoder, mono, n.tag, n.crossfade_frames);
                // gapless: the old track's last block is already processed, this track's first one is next
                self.set_norm(n.norm_db);
                continue;
            }
            return Ok(None);
        }
    }

    /// The decoder moves on to the next track; the device still plays the end of this one.
    fn leave(&mut self, dec: Decoder, mono: bool, tag: u64, crossfade_frames: u64) {
        let dec = std::mem::replace(&mut self.dec, dec);
        self.past = Some(Past { dec, tag: self.cur_tag, mono: self.mono, norm: self.norm_cur, crossfade_frames });
        self.mono = mono;
        self.cur_tag = tag;
    }

    /// The chain's normalization, at once (no glide: it changes exactly at a track boundary).
    fn set_norm(&mut self, db: f64) {
        self.norm_cur = db;
        let (Some(c), Some(p)) = (&mut self.chain, &self.dsp) else { return };
        let mut p = p.clone();
        p.norm_db = db;
        c.set(&p);
        c.snap_norm();
        self.shared.dsp_active.store(!c.bypassed(), Ordering::Release);
    }

    fn decode_more(&mut self) {
        match self.next_raw() {
            Ok(Some((src, track))) => {
                self.processed.clear();
                let tempo = match &mut self.chain {
                    Some(c) => {
                        c.process_scaled(&self.scratch, self.scratch_scale, &mut self.processed, self.dither_bits);
                        self.shared.dsp_active.store(!c.bypassed(), Ordering::Release);
                        let now = if c.bypassed() { Meters::default() } else { c.meters() };
                        if let Ok(mut m) = self.shared.meters.lock() {
                            *m = Meters { limit_db: m.limit_db.min(now.limit_db), ..now };
                        }
                        c.tempo()
                    }
                    None => {
                        self.processed.extend_from_slice(&self.scratch);
                        1.0
                    }
                };
                let frames = (self.processed.len() / self.info.channels as usize) as u64;
                self.shared.markers.lock().unwrap().push_back(Marker { out: self.out_written, src, tempo, track });
                self.out_written += frames;
                self.pending.extend_from_slice(&self.processed);
            }
            Ok(None) => self.shared.eof.store(true, Ordering::Release),
            Err(e) => {
                (self.events)(Event::Error(e.to_string()));
                self.shared.eof.store(true, Ordering::Release);
            }
        }
    }

    fn check_end(&mut self) {
        // everything decoded and handed to the device
        if self.shared.eof.load(Ordering::Acquire) && self.pending.is_empty() && self.shared.consumed.load(Ordering::Acquire) >= self.out_written {
            let total = self.dec.position();
            #[cfg(any(windows, target_os = "linux"))]
            if let Some(s) = self.stream.take() {
                s.finish();
                (self.events)(Event::Released);
            }
            self.close();
            self.set_playing(false);
            self.ended = true;
            *self.shared.markers.lock().unwrap() = VecDeque::from([Marker { out: 0, src: total, tempo: 1.0, track: self.cur_tag }]);
            self.shared.consumed.store(0, Ordering::Release);
            (self.events)(Event::Ended);
        }
    }

    #[cfg(any(windows, target_os = "linux"))]
    fn open(&mut self) -> bool {
        let info = self.info.clone();
        self.pump();
        let ch = info.channels as usize;
        let id = self.settings.device.clone();
        let (mut prod, cons) = ring(ring_samples(&info));
        let lead = if self.settings.mode == ShareMode::Exclusive { ring_samples(&info) / 1000 * self.settings.settle_ms as usize } else { 0 };
        // what was decoded ahead goes in first
        let n = prod.push(&self.pending);
        self.pending.drain(..n);
        let result = match Stream::open(id.as_deref(), &info, self.settings.mode, make_fill(self.shared.clone(), cons, ch, lead)) {
            Ok(s) => Ok((s, None)),
            Err(e) if self.settings.mode == ShareMode::Exclusive => {
                // e.g. the device cannot run at the file's rate: let the system mixer resample instead of silence
                let reason = e.to_string();
                // the ring went with the failed closure: requeue from the current position
                self.restart_here();
                self.pump();
                let (mut p2, c2) = ring(ring_samples(&info));
                let n = p2.push(&self.pending);
                self.pending.drain(..n);
                prod = p2;
                Stream::open(id.as_deref(), &info, ShareMode::Shared, make_fill(self.shared.clone(), c2, ch, 0)).map(|s| (s, Some(reason)))
            }
            Err(e) => Err(e),
        };
        match result {
            Ok((stream, fallback)) => {
                self.dither_bits = if stream.format.float { 32 } else { stream.format.valid_bits as u32 };
                let status = OutputStatus {
                    fidelity: fidelity(&info, &stream.format, stream.mode, &stream.device),
                    device: stream.device.clone(),
                    format: stream.format,
                    mode: stream.mode,
                    source: info.clone(),
                    fallback,
                };
                if let Ok(mut s) = self.status.lock() {
                    *s = Some(status.clone());
                }
                self.stream = Some(stream);
                self.prod = Some(prod);
                (self.events)(Event::Output(status));
                true
            }
            Err(e) => {
                (self.events)(Event::Error(e.to_string()));
                false
            }
        }
    }

    #[cfg(not(any(windows, target_os = "linux")))]
    fn open(&mut self) -> bool {
        (self.events)(Event::Error(Error::Device("audio output is not implemented on this system yet".into()).to_string()));
        false
    }

    fn close(&mut self) {
        #[cfg(any(windows, target_os = "linux"))]
        if self.stream.take().is_some() {
            (self.events)(Event::Released);
        }
        self.prod = None;
        self.shared.paused_output.store(false, Ordering::Release);
        // the stream (and its seek handshake) is gone: nothing can be waiting for an ack
        let e = self.shared.epoch.load(Ordering::Acquire);
        self.shared.acked.store(e, Ordering::Release);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A 16-bit stereo WAV of `frames` frames of a constant value, written to a temp file.
    fn wav(name: &str, frames: u32, value: i16, rate: u32) -> std::path::PathBuf {
        let p = std::env::temp_dir().join(format!("tvimp-engine-test-{name}-{}.wav", std::process::id()));
        let data = frames * 4;
        let mut b = Vec::new();
        b.extend_from_slice(b"RIFF");
        b.extend_from_slice(&(36 + data).to_le_bytes());
        b.extend_from_slice(b"WAVEfmt ");
        b.extend_from_slice(&16u32.to_le_bytes());
        b.extend_from_slice(&1u16.to_le_bytes());
        b.extend_from_slice(&2u16.to_le_bytes());
        b.extend_from_slice(&rate.to_le_bytes());
        b.extend_from_slice(&(rate * 4).to_le_bytes());
        b.extend_from_slice(&4u16.to_le_bytes());
        b.extend_from_slice(&16u16.to_le_bytes());
        b.extend_from_slice(b"data");
        b.extend_from_slice(&data.to_le_bytes());
        for _ in 0..frames * 2 {
            b.extend_from_slice(&value.to_le_bytes());
        }
        std::fs::write(&p, b).unwrap();
        p
    }

    fn worker(first: &std::path::Path) -> Worker {
        let dec = Decoder::open_path(first).unwrap();
        let shared = Arc::new(Shared {
            consumed: AtomicU64::new(0),
            markers: Mutex::new(VecDeque::new()),
            playing: AtomicBool::new(false),
            eof: AtomicBool::new(false),
            underruns: AtomicU64::new(0),
            epoch: AtomicU64::new(0),
            acked: AtomicU64::new(0),
            paused_output: AtomicBool::new(false),
            muted: AtomicBool::new(false),
            switching: AtomicU64::new(0),
            dsp_active: AtomicBool::new(false),
            meters: Mutex::new(Meters::default()),
            total: AtomicU64::new(u64::MAX),
            scope: Mutex::new(Scope { buf: vec![0.0; SCOPE_LEN], pos: 0 }),
        });
        Worker::new(dec, OutputSettings::default(), shared, Arc::new(Mutex::new(None)), Box::new(|_| {}))
    }

    /// Everything the worker would play: (frames, the tracks in order of appearance).
    fn drain(w: &mut Worker) -> (usize, Vec<u64>, Vec<i32>) {
        let (mut frames, mut tracks, mut all) = (0, Vec::new(), Vec::new());
        while let Some((_, t)) = w.next_raw().unwrap() {
            frames += w.scratch.len() / 2;
            all.extend(w.scratch.iter().map(|s| (*s as f64 * w.scratch_scale) as i32));
            if tracks.last() != Some(&t) {
                tracks.push(t);
            }
        }
        (frames, tracks, all)
    }

    #[test]
    fn gapless_joins_exactly() {
        let a = wav("a", 30_000, 1000, 44100);
        let b = wav("b", 20_000, -1000, 44100);
        let mut w = worker(&a);
        w.next = Some(Box::new(Next { decoder: Decoder::open_path(&b).unwrap(), tag: 7, crossfade_frames: 0, norm_db: 0.0 }));
        let (frames, tracks, all) = drain(&mut w);
        assert_eq!(frames, 50_000);
        assert_eq!(tracks, vec![0, 7]);
        // no gap and no change: the first B sample follows the last A sample
        assert_eq!(all[30_000 * 2 - 1], 1000 << 16);
        assert_eq!(all[30_000 * 2], -1000 << 16);
    }

    #[test]
    fn shared_mode_crossfades_another_rate() {
        // 48 kHz then 44.1 kHz: converted to the stream's rate, so it fades in instead of starting after a gap
        let a = wav("xrate-a", 30_000, 1000, 48000);
        let b = wav("xrate-b", 22_050, 1000, 44100);
        let mut w = worker(&a);
        w.settings.mode = ShareMode::Shared;
        w.command(Cmd::Queue(Some(Box::new(Next { decoder: Decoder::open_path(&b).unwrap(), tag: 5, crossfade_frames: 10_000, norm_db: 0.0 }))));
        assert_eq!(w.next.as_ref().map(|n| n.decoder.info().rate), Some(48000));
        let (frames, tracks, _) = drain(&mut w);
        assert_eq!(tracks, vec![0, 5]);
        // 30k + 24k (0.5 s at 48 kHz) - ~10k of overlap
        assert!((43_000..=45_500).contains(&frames), "got {frames}");
        // bit-perfect (exclusive): never converted, so no fade and no join (a new player plays it)
        let mut w = worker(&a);
        w.command(Cmd::Queue(Some(Box::new(Next { decoder: Decoder::open_path(&b).unwrap(), tag: 5, crossfade_frames: 10_000, norm_db: 0.0 }))));
        assert_eq!(w.next.as_ref().map(|n| n.decoder.info().rate), Some(44100));
        let (frames, tracks, _) = drain(&mut w);
        assert_eq!((frames, tracks), (30_000, vec![0]));
    }

    #[test]
    fn converted_decoder_keeps_time() {
        let b = wav("convert", 44_100, 1000, 44100);
        let mut d = Decoder::open_path(&b).unwrap();
        d.convert_to(48000);
        assert_eq!(d.total_frames(), Some(48_000));
        let mut out = Vec::new();
        while d.next(&mut out).unwrap() {}
        let frames = out.len() / 2;
        assert!((47_990..=48_000).contains(&frames), "a second in, a second out: {frames}");
        assert_eq!(d.position() as usize, frames);
        // the middle keeps the level
        assert!((out[48_000] - (1000 << 16)).abs() < (1000 << 16) / 100);
        d.seek(24_000).unwrap();
        assert_eq!(d.position(), 24_000);
        let mut rest = Vec::new();
        while d.next(&mut rest).unwrap() {}
        assert!((23_990..=24_000).contains(&(rest.len() / 2)), "{}", rest.len() / 2);
    }

    #[test]
    fn crossfade_overlaps_by_its_length() {
        let a = wav("c", 30_000, 1000, 44100);
        let b = wav("d", 20_000, 1000, 44100);
        let mut w = worker(&a);
        w.next = Some(Box::new(Next { decoder: Decoder::open_path(&b).unwrap(), tag: 3, crossfade_frames: 10_000, norm_db: 0.0 }));
        let (frames, tracks, all) = drain(&mut w);
        // the fade starts at a packet boundary, so the overlap is up to one packet shorter than asked
        assert!((40_000..=41_200).contains(&frames), "30k + 20k - ~10k of overlap, got {frames}");
        assert_eq!(tracks, vec![0, 3]);
        // equal-power fade of two equal signals: never louder than sqrt(2) x, never silent
        let peak = all.iter().map(|s| s.unsigned_abs()).max().unwrap() as f64;
        assert!(peak <= (1000i64 << 16) as f64 * 1.4143);
        assert!(all.iter().all(|s| *s != 0));
    }

    /// Tracks with different normalization: the outgoing one keeps its level through the fade, the incoming one
    /// ends at its own, and nothing steps on the way (the gain used to switch at the start of the fade).
    #[test]
    fn crossfade_keeps_each_tracks_normalization() {
        let a = wav("g", 30_000, 1000, 44100);
        let b = wav("h", 20_000, 1000, 44100);
        let mut w = worker(&a);
        w.command(Cmd::SetDsp(Box::new(Params { norm_db: -6.0, ..Params::default() })));
        w.chain.as_mut().unwrap().snap();
        w.next = Some(Box::new(Next { decoder: Decoder::open_path(&b).unwrap(), tag: 3, crossfade_frames: 10_000, norm_db: 0.0 }));
        let mut out: Vec<i32> = Vec::new();
        while w.next_raw().unwrap().is_some() {
            // the player sends the new track's settings as soon as the fade starts: they must not touch track A
            if w.xf.is_some() {
                w.command(Cmd::SetDsp(Box::new(Params { norm_db: 0.0, ..Params::default() })));
            }
            let mut p = Vec::new();
            w.chain.as_mut().unwrap().process_scaled(&w.scratch, w.scratch_scale, &mut p, 24);
            out.extend_from_slice(&p);
        }
        let lv: Vec<f64> = out.chunks(2).map(|f| f[0] as f64 / (1000i64 << 16) as f64).collect();
        let half = 10f64.powf(-6.0 / 20.0);
        assert!((lv[5_000] - half).abs() < 0.02, "A at -6 dB, got {}", lv[5_000]);
        let last = *lv.last().unwrap();
        assert!((last - 1.0).abs() < 0.02, "B at 0 dB, got {last}");
        let step = lv.windows(2).skip(1_000).map(|w| (w[1] - w[0]).abs()).fold(0.0, f64::max);
        assert!(step < 0.01, "a level step of {step}");
        assert_eq!(w.norm_cur, 0.0);
    }

    #[test]
    fn gaps_are_reported_once_a_second_with_their_cause() {
        let t0 = std::time::Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        let mut w = GapWatch::default();
        assert_eq!(w.round(at(0), true, 0, 0), None);
        assert_eq!(w.round(at(300), true, 2, 1), None);
        assert_eq!(w.round(at(305), true, 3, 1), None);
        assert_eq!(w.round(at(1000), true, 3, 1), Some(Gaps { empty: 3, late: 1, stall_ms: 695 }));
        assert_eq!(w.round(at(2100), true, 3, 1), None);
        // a new stream counts from zero again
        assert_eq!(w.round(at(3200), true, 3, 0), None);
        assert_eq!(w.round(at(4300), true, 3, 2).map(|g| g.late), Some(2));
    }

    /// What the device gets, 0-1, left channel.
    fn play(w: &mut Worker) -> Vec<f64> {
        while !w.shared.eof.load(Ordering::Acquire) {
            w.decode_more();
        }
        w.pending.chunks(2).map(|f| f[0] as f64 / 2_147_483_648.0).collect()
    }

    /// Two tracks near full scale: the sum in the middle of the fade is over it, and is turned down whole by the
    /// normalization instead of being cut off before (that crackled for seconds).
    #[test]
    fn a_crossfade_of_loud_tracks_does_not_clip() {
        let a = wav("loud-a", 40_000, 32_000, 44100);
        let b = wav("loud-b", 40_000, 32_000, 44100);
        let full = 32_000.0 / 32_768.0;
        for (na, nb) in [(-9.0, -9.0), (-10.0, 0.0)] {
            let mut w = worker(&a);
            w.command(Cmd::SetDsp(Box::new(Params { norm_db: na, ..Params::default() })));
            w.next = Some(Box::new(Next { decoder: Decoder::open_path(&b).unwrap(), tag: 3, crossfade_frames: 20_000, norm_db: nb }));
            let out = play(&mut w);
            let (ga, gb) = (10f64.powf(na / 20.0) * full, 10f64.powf(nb / 20.0) * full);
            // the loudest point of cos * ga + sin * gb; over full scale only the limiter may touch it
            let want = ga.hypot(gb).min(1.0);
            let peak = out.iter().fold(0.0f64, |m, v| m.max(v.abs()));
            assert!((peak - want).abs() < 0.01, "peak {peak} instead of {want}");
        }
    }

    /// With nothing switched on, the limiter works during the fade only; before and after it the samples are untouched.
    #[test]
    fn a_neutral_crossfade_is_limited_and_then_untouched() {
        let a = wav("neutral-a", 40_000, 30_000, 44100);
        let b = wav("neutral-b", 60_000, 30_000, 44100);
        let mut w = worker(&a);
        w.command(Cmd::SetDsp(Box::default()));
        w.next = Some(Box::new(Next { decoder: Decoder::open_path(&b).unwrap(), tag: 3, crossfade_frames: 20_000, norm_db: 0.0 }));
        let out = play(&mut w);
        let v = 30_000.0 / 32_768.0;
        assert_eq!(out[10_000], v);
        assert_eq!(*out.last().unwrap(), v);
        assert!(w.chain.as_ref().unwrap().bypassed());
        assert!(out.iter().all(|x| x.abs() <= 1.0));
        let step = out.windows(2).map(|x| (x[1] - x[0]).abs()).fold(0.0, f64::max);
        assert!(step < 0.01, "a level step of {step}");
    }

    /// Real tracks, by hand: TVIMP_FADE="a|b|normalization of a|of b|out.f32".
    #[test]
    #[ignore]
    fn render_a_crossfade() {
        let v = std::env::var("TVIMP_FADE").unwrap();
        let v: Vec<&str> = v.split('|').collect();
        let mut w = worker(std::path::Path::new(v[0]));
        let (na, nb): (f64, f64) = (v[2].parse().unwrap(), v[3].parse().unwrap());
        let (rate, total) = (w.info.rate as u64, w.dec.total_frames().unwrap());
        w.restart_at(total - 14 * rate);
        w.command(Cmd::SetDsp(Box::new(Params { norm_db: na, ..Params::default() })));
        w.next = Some(Box::new(Next { decoder: Decoder::open_path(std::path::Path::new(v[1])).unwrap(), tag: 3, crossfade_frames: 12 * rate, norm_db: nb }));
        while w.out_written < 16 * rate {
            w.decode_more();
        }
        let b: Vec<u8> = w.pending.iter().flat_map(|s| (*s as f32 / 2_147_483_648.0).to_le_bytes()).collect();
        std::fs::write(v[4], b).unwrap();
    }

    #[test]
    fn other_rate_is_not_joined() {
        let a = wav("e", 10_000, 1000, 44100);
        let b = wav("f", 10_000, 1000, 48000);
        let mut w = worker(&a);
        w.next = Some(Box::new(Next { decoder: Decoder::open_path(&b).unwrap(), tag: 1, crossfade_frames: 0, norm_db: 0.0 }));
        let (frames, tracks, _) = drain(&mut w);
        assert_eq!(frames, 10_000);
        assert_eq!(tracks, vec![0]);
        assert!(w.next.is_some(), "left for a new player");
    }

    /// A 24-bit stereo WAV whose samples use the low bits a 16-bit device would cut off.
    fn wav24(name: &str, frames: u32) -> std::path::PathBuf {
        let p = std::env::temp_dir().join(format!("tvimp-engine-test-{name}-{}.wav", std::process::id()));
        let data = frames * 6;
        let mut b = Vec::new();
        b.extend_from_slice(b"RIFF");
        b.extend_from_slice(&(36 + data).to_le_bytes());
        b.extend_from_slice(b"WAVEfmt ");
        b.extend_from_slice(&16u32.to_le_bytes());
        b.extend_from_slice(&1u16.to_le_bytes());
        b.extend_from_slice(&2u16.to_le_bytes());
        b.extend_from_slice(&44100u32.to_le_bytes());
        b.extend_from_slice(&(44100u32 * 6).to_le_bytes());
        b.extend_from_slice(&6u16.to_le_bytes());
        b.extend_from_slice(&24u16.to_le_bytes());
        b.extend_from_slice(b"data");
        b.extend_from_slice(&data.to_le_bytes());
        for i in 0..frames * 2 {
            b.extend_from_slice(&(0x12_3401 + i as i32 % 200).to_le_bytes()[..3]);
        }
        std::fs::write(&p, b).unwrap();
        p
    }

    /// A 24-bit track after a 16-bit one: joined with all its bits, or left for a new player when the device was opened
    /// with fewer (it used to lose its low 8 bits there while the indicator said bit-perfect).
    #[test]
    fn a_deeper_track_keeps_its_bits() {
        let a = wav("deep-a", 10_000, 1000, 44100);
        let b = wav24("deep-b", 10_000);
        let next = || Some(Box::new(Next { decoder: Decoder::open_path(&b).unwrap(), tag: 1, crossfade_frames: 0, norm_db: 0.0 }));
        for (device_bits, joined) in [(16, false), (24, true), (32, true)] {
            let mut w = worker(&a);
            w.settings.mode = ShareMode::Exclusive;
            w.dither_bits = device_bits;
            w.next = next();
            let (frames, _, _) = drain(&mut w);
            assert_eq!(frames, if joined { 20_000 } else { 10_000 }, "device {device_bits} bit");
        }
        // a 16-bit file opens the device as deep as it goes
        assert_eq!(crate::output::exclusive_candidates(Some(16))[0], (4, 32));
        assert!(crate::output::exclusive_candidates(Some(24)).iter().all(|c| c.1 >= 24));
    }

    /// The indicator follows the file the device plays now, not the one it was opened for.
    #[test]
    fn the_indicator_follows_the_track() {
        let a = wav("ind-a", 1_000, 1000, 44100);
        let mut w = worker(&a);
        let (tx, rx) = mpsc::channel();
        w.events = Box::new(move |e| drop(tx.send(e)));
        let format = DeviceFormat { rate: 44100, channels: 2, container_bytes: 2, valid_bits: 16, float: false };
        let device = DeviceInfo { id: "x".into(), name: "x".into(), default: true, bluetooth: false, hw_volume: true };
        *w.status.lock().unwrap() = Some(OutputStatus { device, format, mode: ShareMode::Exclusive, fidelity: Fidelity::BitPerfect, source: w.info.clone(), fallback: None });
        let file = |bits, codec: &str| SourceFormat { bits, codec: codec.into(), ..w.info.clone() };
        w.formats = [(1, w.info.clone()), (2, file(None, "MP3")), (3, file(Some(24), "FLAC")), (4, file(None, "PCM_F32LE"))].into();
        let mut seen = Vec::new();
        for t in 1..=4 {
            w.source_changed(t);
            seen.push(rx.try_recv().ok().map(|e| if let Event::Output(s) = e { s.fidelity } else { panic!("{e:?}") }));
        }
        assert_eq!(seen[0], None, "nothing new to say");
        assert_eq!(seen[1], Some(Fidelity::LossySource));
        assert!(matches!(&seen[2], Some(Fidelity::NotBitPerfect(r)) if r.contains("24-bit")));
        assert_eq!(seen[3], Some(Fidelity::FloatSource(32)), "a float WAV is not lossy");
    }

    /// The silence a DAC gets to wake up: only before the music, which then starts with its very first sample and at 0.
    #[test]
    fn the_music_starts_after_the_silence() {
        let w = worker(&wav("lead", 1_000, 1000, 44100));
        let (mut prod, cons) = ring(4096);
        let music: Vec<i32> = (1..=600).collect();
        prod.push(&music);
        let mut fill = make_fill(w.shared.clone(), cons, 2, 500);
        let mut heard = Vec::new();
        for _ in 0..4 {
            let mut block = [7i32; 200];
            let n = fill(&mut block);
            heard.extend_from_slice(&block[..n]);
            if heard.len() <= 600 {
                assert_eq!(w.shared.position(), 0);
            }
        }
        assert!(heard[..600].iter().all(|s| *s == 0));
        assert_eq!(heard[600..], music[..200]);
        assert_eq!(w.shared.consumed.load(Ordering::Acquire), 100);
        assert_eq!(w.shared.underruns.load(Ordering::Relaxed), 0);
    }

    /// Another song on the open device: from its first sample, with nothing left of the old one, its fade or its queue.
    #[test]
    fn a_switch_starts_the_new_track() {
        for (fade, at) in [(0, 50_000), (0, 98_000), (20_000, 90_000)] {
            let (mut w, _) = stopped_at(fade, at);
            let c = numbered(&format!("switch-{fade}-{at}"), 30_000, 9_000);
            let alone = drain(&mut worker(&c)).2;
            let (tx, rx) = mpsc::channel();
            w.shared.switching.store(1, Ordering::Release);
            w.switch(Next { decoder: Decoder::open_path(&c).unwrap(), tag: 9, crossfade_frames: 0, norm_db: 0.0 }, Box::new(move |e| drop(tx.send(e))));
            assert_eq!((w.shared.place(), w.shared.total.load(Ordering::Acquire), w.shared.switching.load(Ordering::Acquire)), ((9, 0), 30_000, 0));
            let (_, tracks, rest) = drain(&mut w);
            assert_eq!(tracks, vec![9], "no news of a track the caller knows about");
            assert!(rest == alone, "fade {fade}, switched at {at}");
            assert!(!rx.try_iter().any(|e| matches!(e, Event::Advanced(_) | Event::Ended)));
        }
    }

    /// A 16-bit stereo WAV in which every frame is different, to tell exactly where playback goes on.
    fn numbered(name: &str, frames: u32, first: i32) -> std::path::PathBuf {
        let p = wav(name, frames, 0, 44100);
        let mut b = std::fs::read(&p).unwrap();
        for f in 0..frames as usize {
            // about 4000 steps of 3, so that a place is unique within any stretch the tests compare
            let v = ((first + f as i32 * 3) % 12_000) as i16;
            b[44 + f * 4..46 + f * 4].copy_from_slice(&v.to_le_bytes());
            b[46 + f * 4..48 + f * 4].copy_from_slice(&(-v).to_le_bytes());
        }
        std::fs::write(&p, b).unwrap();
        p
    }

    /// Two tracks of 100 000 frames joined over `fade` frames, stopped while the device is at output frame `at` and the
    /// decoder 100 ms ahead of it.
    fn stopped_at(fade: u64, at: u64) -> (Worker, Vec<i32>) {
        let a = numbered(&format!("stop-a-{fade}-{at}"), 100_000, 0);
        let b = numbered(&format!("stop-b-{fade}-{at}"), 100_000, 5_000);
        let make = || {
            let mut w = worker(&a);
            w.settings.mode = ShareMode::Shared;
            w.next = Some(Box::new(Next { decoder: Decoder::open_path(&b).unwrap(), tag: 7, crossfade_frames: fade, norm_db: 0.0 }));
            w
        };
        let (_, _, whole) = drain(&mut make());
        let mut w = make();
        while w.out_written < at + 4410 {
            w.decode_more();
        }
        w.shared.consumed.store(at, Ordering::Release);
        (w, whole)
    }

    /// Pause and play again, or another output device: the music goes on with the very next sample, also inside a
    /// crossfade and when the decoder is already in the next track (it used to go on in the wrong track).
    #[test]
    fn a_pause_goes_on_where_it_was() {
        // in the middle of a fade, after it; before, at and after a gapless join
        for (fade, at) in [(20_000, 85_000), (20_000, 90_000), (20_000, 130_000), (0, 60_000), (0, 98_000), (0, 100_000), (0, 100_500)] {
            let (mut w, whole) = stopped_at(fade, at);
            w.restart_here();
            let (_, tracks, rest) = drain(&mut w);
            let from = at as usize * 2;
            let wrong = rest.iter().zip(&whole[from..]).position(|(x, y)| x != y);
            assert_eq!((wrong, rest.len()), (None, whole.len() - from), "fade {fade}, paused at {at}");
            assert_eq!(tracks.last(), Some(&7));
        }
    }

    /// Paused before a fade, also when it was decoded already: the old track goes on and the fade comes at its end (it
    /// begins with a decoded block, so its length may differ by one).
    #[test]
    fn a_pause_before_a_fade_keeps_the_fade() {
        for at in [60_000, 78_000, 80_500] {
            let (mut w, whole) = stopped_at(20_000, at);
            w.restart_here();
            assert_eq!((w.cur_tag, w.dec.position()), (0, at));
            let (frames, tracks, rest) = drain(&mut w);
            let from = at as usize * 2;
            let same = 80_000usize.saturating_sub(at as usize) * 2;
            assert_eq!(rest[..same], whole[from..from + same], "paused at {at}");
            assert!((whole.len() / 2 - at as usize).abs_diff(frames) < 4096, "paused at {at}: {frames}");
            assert!(tracks.starts_with(&[0]) || at == 80_500);
            assert_eq!(tracks.last(), Some(&7));
        }
    }

    /// The last 100 ms of a fade: the decoder is through, only the new track goes on (the old one is as good as silent).
    #[test]
    fn a_pause_at_the_end_of_a_fade_goes_on_in_the_new_track() {
        let (mut w, _) = stopped_at(20_000, 98_000);
        let (track, pos) = w.shared.place();
        assert!(track == 7 && pos > 17_000 && w.xf.is_none());
        w.restart_here();
        assert_eq!((w.cur_tag, w.dec.position()), (7, pos));
    }

    /// A seek moves within the track that is heard and ends a fade.
    #[test]
    fn a_seek_stays_in_the_track_that_is_heard() {
        // (fade, device at, heard track, frames left after a seek to 50 000)
        for (fade, at, track, left) in [(20_000, 90_000, 7, 50_000), (0, 98_000, 0, 150_000), (0, 100_500, 7, 50_000), (20_000, 78_000, 0, 130_000)] {
            let (mut w, _) = stopped_at(fade, at);
            w.seek(50_000);
            assert_eq!(w.shared.place(), (track, 50_000));
            let (frames, tracks, _) = drain(&mut w);
            assert_eq!(tracks[0], track, "fade {fade}, device at {at}");
            assert!(frames >= left && frames - left < if fade > 0 { 4096 } else { 1 }, "fade {fade}, device at {at}: {frames}");
            assert_eq!(tracks.last(), Some(&7));
        }
    }

    /// Each track keeps its own normalization when playback goes back over a join.
    #[test]
    fn going_back_over_a_join_brings_the_normalization_back() {
        let a = numbered("norm-back-a", 100_000, 0);
        let b = numbered("norm-back-b", 100_000, 0);
        let mut w = worker(&a);
        w.dsp = Some(Params { norm_db: -3.0, ..Params::default() });
        w.set_norm(-3.0);
        w.next = Some(Box::new(Next { decoder: Decoder::open_path(&b).unwrap(), tag: 7, crossfade_frames: 0, norm_db: -9.0 }));
        while w.out_written < 104_000 {
            w.decode_more();
        }
        assert_eq!(w.norm_cur, -9.0);
        w.shared.consumed.store(99_000, Ordering::Release);
        w.restart_here();
        assert_eq!((w.cur_tag, w.norm_cur), (0, -3.0));
        while w.out_written < 5_000 {
            w.decode_more();
        }
        assert_eq!((w.cur_tag, w.norm_cur), (7, -9.0));
    }
}
