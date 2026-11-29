//! Windows' media controls (SMTC): the media keys, headphone and Bluetooth buttons, the volume overlay and the lock
//! screen control TVIMP (play, pause, next, previous, seek) and show its track with the cover.
//!
//! Everything runs on its own thread (WinRT, multithreaded apartment): the UI thread only sends what changed; the
//! buttons come back to the UI thread through the event loop.

use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::OnceLock;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use windows::core::HSTRING;
use windows::Foundation::{TimeSpan, TypedEventHandler};
use windows::Media::{
    MediaPlaybackStatus, MediaPlaybackType, PlaybackPositionChangeRequestedEventArgs, SystemMediaTransportControls,
    SystemMediaTransportControlsButton, SystemMediaTransportControlsButtonPressedEventArgs, SystemMediaTransportControlsTimelineProperties,
};
use windows::Storage::StorageFile;
use windows::Storage::Streams::RandomAccessStreamReference;
use windows::Win32::Foundation::HWND;
use windows::Win32::System::WinRT::{ISystemMediaTransportControlsInterop, RoInitialize, RO_INIT_MULTITHREADED};

enum Msg {
    Track { title: String, artist: String, album: String, cover: Option<PathBuf>, duration: f64 },
    State { playing: bool, pos: f64, duration: f64 },
}

static TX: OnceLock<Mutex<Sender<Msg>>> = OnceLock::new();

fn send(m: Msg) {
    if let Some(tx) = TX.get() {
        if let Ok(tx) = tx.lock() {
            let _ = tx.send(m);
        }
    }
}

/// Starts the media controls for the main window (its HWND).
pub fn start(hwnd: isize) {
    let (tx, rx) = mpsc::channel();
    if TX.set(Mutex::new(tx)).is_err() {
        return;
    }
    let _ = std::thread::Builder::new().name("media-controls".into()).spawn(move || {
        if let Err(e) = run(hwnd, rx) {
            eprintln!("media controls: {e:?}");
        }
    });
}

/// A new track plays (its cover thumbnail, when there is one).
pub fn track(title: String, artist: String, album: String, cover: Option<PathBuf>, duration: f64) {
    send(Msg::Track { title, artist, album, cover, duration });
}

/// Every player tick: play / pause and the position (sent on to Windows at most once a second, or at once on a change).
pub fn state(playing: bool, pos: f64, duration: f64) {
    send(Msg::State { playing, pos, duration });
}

fn span(secs: f64) -> TimeSpan {
    TimeSpan { Duration: (secs.max(0.0) * 10_000_000.0) as i64 }
}

fn run(hwnd: isize, rx: Receiver<Msg>) -> windows::core::Result<()> {
    unsafe { RoInitialize(RO_INIT_MULTITHREADED)? };
    let interop = windows::core::factory::<SystemMediaTransportControls, ISystemMediaTransportControlsInterop>()?;
    let smtc: SystemMediaTransportControls = unsafe { interop.GetForWindow(HWND(hwnd as *mut _))? };
    smtc.SetIsEnabled(true)?;
    smtc.SetIsPlayEnabled(true)?;
    smtc.SetIsPauseEnabled(true)?;
    smtc.SetIsStopEnabled(true)?;
    smtc.SetIsNextEnabled(true)?;
    smtc.SetIsPreviousEnabled(true)?;
    smtc.SetPlaybackStatus(MediaPlaybackStatus::Closed)?;
    smtc.ButtonPressed(&TypedEventHandler::<SystemMediaTransportControls, SystemMediaTransportControlsButtonPressedEventArgs>::new(
        |_, args| {
            if let Some(a) = args.as_ref() {
                let b = a.Button()?;
                let _ = slint::invoke_from_event_loop(move || button(b));
            }
            Ok(())
        },
    ))?;
    smtc.PlaybackPositionChangeRequested(&TypedEventHandler::<SystemMediaTransportControls, PlaybackPositionChangeRequestedEventArgs>::new(
        |_, args| {
            if let Some(a) = args.as_ref() {
                let secs = a.RequestedPlaybackPosition()?.Duration as f64 / 10_000_000.0;
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(pb) = crate::player::get() {
                        pb.borrow_mut().seek_secs(secs);
                    }
                });
            }
            Ok(())
        },
    ))?;
    let mut last_playing: Option<bool> = None;
    let mut last_sent = Instant::now();
    let mut last_pos = 0.0f64;
    let mut duration = 0.0f64;
    let timeline = |pos: f64, dur: f64| -> windows::core::Result<()> {
        let t = SystemMediaTransportControlsTimelineProperties::new()?;
        t.SetStartTime(span(0.0))?;
        t.SetEndTime(span(dur))?;
        t.SetMinSeekTime(span(0.0))?;
        t.SetMaxSeekTime(span(dur))?;
        t.SetPosition(span(pos.min(dur)))?;
        smtc.UpdateTimelineProperties(&t)
    };
    loop {
        let m = match rx.recv_timeout(Duration::from_secs(5)) {
            Ok(m) => m,
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => return Ok(()),
        };
        match m {
            Msg::Track { title, artist, album, cover, duration: d } => {
                duration = d;
                let up = smtc.DisplayUpdater()?;
                up.ClearAll()?;
                up.SetType(MediaPlaybackType::Music)?;
                let mp = up.MusicProperties()?;
                mp.SetTitle(&HSTRING::from(title))?;
                mp.SetArtist(&HSTRING::from(artist))?;
                mp.SetAlbumTitle(&HSTRING::from(album))?;
                if let Some(c) = cover.filter(|c| c.is_file()) {
                    let file = StorageFile::GetFileFromPathAsync(&HSTRING::from(c.as_os_str()))?.join();
                    if let Ok(f) = file {
                        if let Ok(r) = RandomAccessStreamReference::CreateFromFile(&f) {
                            let _ = up.SetThumbnail(&r);
                        }
                    }
                }
                up.Update()?;
                let _ = timeline(0.0, duration);
                last_pos = 0.0;
                last_sent = Instant::now();
            }
            Msg::State { playing, pos, duration: d } => {
                if d > 0.0 {
                    duration = d;
                }
                if last_playing != Some(playing) {
                    smtc.SetPlaybackStatus(if playing { MediaPlaybackStatus::Playing } else { MediaPlaybackStatus::Paused })?;
                    last_playing = Some(playing);
                    let _ = timeline(pos, duration);
                    last_sent = Instant::now();
                    last_pos = pos;
                    continue;
                }
                // a seek, or a second of playing
                let jumped = (pos - last_pos - last_sent.elapsed().as_secs_f64() * playing as u8 as f64).abs() > 1.5;
                if jumped || (playing && last_sent.elapsed() >= Duration::from_secs(1)) {
                    let _ = timeline(pos, duration);
                    last_sent = Instant::now();
                    last_pos = pos;
                }
            }
        }
    }
}

fn button(b: SystemMediaTransportControlsButton) {
    let Some(pb) = crate::player::get() else { return };
    let mut p = pb.borrow_mut();
    match b {
        SystemMediaTransportControlsButton::Play => {
            if !p.is_playing() {
                p.toggle();
            }
        }
        SystemMediaTransportControlsButton::Pause | SystemMediaTransportControlsButton::Stop => {
            if p.is_playing() {
                p.toggle();
            }
        }
        SystemMediaTransportControlsButton::Next => p.next(true),
        SystemMediaTransportControlsButton::Previous => p.prev(),
        _ => {}
    }
}

/// The main window's HWND (for the media controls).
pub fn window_handle(ui: &crate::MainWindow) -> Option<isize> {
    use slint::winit_030::winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use slint::winit_030::WinitWindowAccessor;
    use slint::ComponentHandle;
    ui.window()
        .with_winit_window(|w| match w.window_handle().ok()?.as_raw() {
            RawWindowHandle::Win32(h) => Some(h.hwnd.get()),
            _ => None,
        })
        .flatten()
}
