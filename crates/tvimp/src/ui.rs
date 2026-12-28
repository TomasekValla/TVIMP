//! The main window's controller: folder tree, folder and search views, lazy covers, analysis progress. Lives on the
//! UI thread; the scanner pokes it through `request_refresh`.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use slint::{ComponentHandle, Image, Model, ModelRc, SharedString, VecModel};

use crate::config::Config;
use crate::covers::CoverCache;
use crate::library::scanner::Scanner;
use crate::library::{fmt_duration, fmt_size, group, Library, Track, STAGE_ANALYZED, STAGE_PROBED};
use crate::{Art, ChipSection, MainWindow, MenuItem, RowSlot, SubItem, TrackItem, TreeRow};

thread_local! {
    /// The scroll benchmark: time spent in `rows_needed` (total ms, calls, worst ms).
    pub static ROWS_TIME: std::cell::Cell<(f64, u32, f64)> = const { std::cell::Cell::new((0.0, 0, 0.0)) };
    /// benchmark counters: slots set, track rows set, pane shapes set, whole lists set
    pub static SETS: std::cell::Cell<[u32; 4]> = const { std::cell::Cell::new([0; 4]) };
    static APP: RefCell<Option<Rc<RefCell<App>>>> = const { RefCell::new(None) };
    static COVERS: RefCell<Option<CoverCache>> = const { RefCell::new(None) };
}

pub fn app() -> Option<Rc<RefCell<App>>> {
    APP.with(|a| a.borrow().clone())
}

/// Rounded covers finished in the background: their rows refresh (only those).
pub fn rebaked(sources: &HashSet<u64>) {
    if let Some(app) = app() {
        if let Ok(a) = app.try_borrow() {
            a.rebaked_rows(sources);
            a.rebaked_subs(sources);
        }
    }
    crate::player::rebaked(sources);
}

pub fn with_covers<R>(f: impl FnOnce(&mut CoverCache) -> R) -> Option<R> {
    COVERS.with(|c| c.borrow_mut().as_mut().map(f))
}

/// The quality filter's choices: minimum bit depth and sample rate (0 = any).
const QF_BITS: [u16; 4] = [0, 16, 24, 32];
const QF_RATES: [u32; 6] = [0, 44_100, 48_000, 88_200, 96_000, 192_000];

/// What a chip of the search results opens.
#[derive(Clone)]
pub enum Target {
    /// An artist / album page: its kind, name and second line (they find the entry again).
    Entry(u8, String, String),
    Folder(PathBuf),
    /// Nothing to open (a genre chip of Wrapped).
    Nothing,
    /// A track whose lyrics hold the query, and the time of that line.
    Lyric(usize, Option<f64>),
}

/// A page of cards: entries, picture tracks, cards, header covers, tracks in all.
type BrowseMade = (Vec<crate::browse::Entry>, Vec<usize>, Vec<TrackItem>, Vec<String>, usize);
/// What a page of cards was made from: library generation, changed tracks so far, minute (smart lists), filter.
type BrowseStamp = (u64, u64, u64, String);

/// Slint never finds two empty pictures equal (not even a copy of the same one): a struct holding one always looked
/// changed, so rows without a cover were set again (and redrawn) on every refresh, visit or queue update. Comparisons
/// of rows use these instead: empty pictures count as equal.
pub fn same_image(a: &Image, b: &Image) -> bool {
    let (sa, sb) = (a.size(), b.size());
    (sa.width == 0 && sb.width == 0) || a == b
}

thread_local! {
    /// One 1x1 picture standing in for empty ones while rows are compared.
    static BLANK: Image = Image::from_rgba8(slint::SharedPixelBuffer::new(1, 1));
}

fn blank() -> Image {
    BLANK.with(Image::clone)
}

/// Whether a list row's data changed (see `same_image`).
fn item_differs(a: &TrackItem, b: &TrackItem) -> bool {
    if !same_image(&a.cover, &b.cover) {
        return true;
    }
    let (mut a, mut b) = (a.clone(), b.clone());
    a.cover = blank();
    b.cover = blank();
    a != b
}

/// Whether a chip's data changed (see `same_image`).
fn sub_differs(a: &SubItem, b: &SubItem) -> bool {
    if !same_image(&a.cover, &b.cover) {
        return true;
    }
    let (mut a, mut b) = (a.clone(), b.clone());
    a.cover = blank();
    b.cover = blank();
    a != b
}

/// Whether an Up next row changed (see `same_image`).
pub fn queue_item_differs(a: &crate::QueueItem, b: &crate::QueueItem) -> bool {
    if !same_image(&a.cover, &b.cover) {
        return true;
    }
    let (mut a, mut b) = (a.clone(), b.clone());
    a.cover = blank();
    b.cover = blank();
    a != b
}

/// How many pages keep their own list: library folders and playlists, albums, artists, smart lists, the queue,
/// search, an opened album / artist / list.
const PANES: usize = 10;

/// The page whose list shows this mode.
fn pane_for(mode: &Mode) -> usize {
    match mode {
        Mode::Folder(_) | Mode::Playlist(_) => 0,
        Mode::Browse(k) if *k == crate::browse::ALBUMS => 1,
        Mode::Browse(k) if *k == crate::browse::ARTISTS => 2,
        Mode::Browse(_) => 3,
        Mode::Queue => 4,
        Mode::Search(_) => 5,
        Mode::Entry(..) => 6,
        Mode::ArtistAlbums(_) => 7,
        Mode::Wrapped(_) => 8,
        Mode::Home => 9,
    }
}

/// A page's list while another page is on screen (see `App::switch_pane`).
struct PaneState {
    model: Rc<VecModel<TrackItem>>,
    visible: Rc<VecModel<RowSlot>>,
    slot_shown: Rc<VecModel<i32>>,
    view_tracks: Vec<usize>,
    row_of: HashMap<usize, usize>,
    with_image: HashSet<usize>,
    rows: (i32, i32),
    scroll: f32,
    made: Option<(u64, u64, bool)>,
    made_playing: Option<usize>,
}

impl PaneState {
    fn new() -> PaneState {
        PaneState {
            model: Rc::new(VecModel::default()),
            visible: Rc::new(VecModel::default()),
            slot_shown: Rc::new(VecModel::default()),
            view_tracks: Vec::new(),
            row_of: HashMap::new(),
            with_image: HashSet::new(),
            rows: (0, -1),
            scroll: 0.0,
            made: None,
            made_playing: None,
        }
    }
}

#[derive(Clone, PartialEq)]
pub enum Mode {
    /// The listening history summed up: 0 this month, 1 this year, 2 all time.
    Wrapped(u8),
    /// What to play now: recent albums, lists made for you, new albums, recently played tracks.
    Home,
    /// The albums of the artist `i` of the Artists page (their page's Albums tab).
    ArtistAlbums(usize),
    Folder(PathBuf),
    Search(String),
    /// The play queue from the current track on.
    Queue,
    /// A saved playlist (index into `App::playlists`).
    Playlist(usize),
    /// A page of cards: albums, artists or smart lists (`browse::ALBUMS` ...).
    Browse(u8),
    /// One card of such a page opened: its tracks.
    Entry(u8, usize),
}

/// The order of the cards on the Albums and Artists pages.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum CardSort {
    Name,
    Artist,
    Year,
    Tracks,
    Quality,
    Plays,
    Added,
    Length,
}

impl CardSort {
    pub const ALBUMS: [CardSort; 8] =
        [CardSort::Name, CardSort::Artist, CardSort::Year, CardSort::Tracks, CardSort::Quality, CardSort::Plays, CardSort::Added, CardSort::Length];
    pub const ARTISTS: [CardSort; 6] = [CardSort::Name, CardSort::Tracks, CardSort::Quality, CardSort::Plays, CardSort::Added, CardSort::Length];

    pub fn label(self) -> &'static str {
        match self {
            CardSort::Name => "Name",
            CardSort::Artist => "Artist",
            CardSort::Year => "Year, newest first",
            CardSort::Tracks => "Most tracks",
            CardSort::Quality => "Best quality",
            CardSort::Plays => "Most played",
            CardSort::Added => "Recently added",
            CardSort::Length => "Longest",
        }
    }

    pub fn key(self) -> &'static str {
        match self {
            CardSort::Name => "name",
            CardSort::Artist => "artist",
            CardSort::Year => "year",
            CardSort::Tracks => "tracks",
            CardSort::Quality => "quality",
            CardSort::Plays => "plays",
            CardSort::Added => "added",
            CardSort::Length => "length",
        }
    }

    pub fn from_key(k: &str) -> CardSort {
        CardSort::ALBUMS.into_iter().find(|s| s.key() == k).unwrap_or(CardSort::Name)
    }

    /// The choices of a page (Albums, Artists).
    pub fn of(kind: u8) -> &'static [CardSort] {
        if kind == crate::browse::ALBUMS { &CardSort::ALBUMS } else { &CardSort::ARTISTS }
    }
}

/// Puts the cards of a page in this order (the name order the page is made in stays for equal ones).
fn sort_entries(lib: &Library, entries: &mut [crate::browse::Entry], sort: CardSort) {
    let t = &lib.tracks;
    match sort {
        CardSort::Name => {}
        CardSort::Artist => entries.sort_by_cached_key(|e| e.sub.to_lowercase()),
        CardSort::Year => entries.sort_by_cached_key(|e| std::cmp::Reverse(e.tracks.iter().filter_map(|i| t[*i].year.clone()).max().unwrap_or_default())),
        CardSort::Tracks => entries.sort_by_key(|e| std::cmp::Reverse(e.tracks.len())),
        CardSort::Quality => entries.sort_by_cached_key(|e| std::cmp::Reverse(e.tracks.iter().map(|i| t[*i].quality_key()).max())),
        CardSort::Plays => {
            let stats = crate::stats::all();
            entries.sort_by_cached_key(|e| std::cmp::Reverse(e.tracks.iter().map(|i| stats.get(&t[*i].path).map_or(0, |s| s.plays as u64)).sum::<u64>()))
        }
        CardSort::Added => entries.sort_by_key(|e| std::cmp::Reverse(e.tracks.iter().map(|i| t[*i].mtime).max().unwrap_or(0))),
        CardSort::Length => entries.sort_by(|a, b| {
            let d = |e: &crate::browse::Entry| e.tracks.iter().filter_map(|i| t[*i].duration).sum::<f64>();
            d(b).total_cmp(&d(a))
        }),
    }
}

#[derive(Clone, Copy, PartialEq)]
pub enum Sort {
    Name,
    /// File name with numbers in order ("2 -" before "10 -" before "1000 -").
    Natural,
    Quality,
    Title,
    Duration,
    Bpm,
    Loudness,
    Artist,
    Album,
    Year,
    Genre,
    Energy,
    Plays,
    Added,
    Random,
}

impl Sort {
    pub const ALL: [Sort; 15] = [
        Sort::Name,
        Sort::Natural,
        Sort::Title,
        Sort::Artist,
        Sort::Album,
        Sort::Year,
        Sort::Genre,
        Sort::Quality,
        Sort::Duration,
        Sort::Bpm,
        Sort::Loudness,
        Sort::Energy,
        Sort::Plays,
        Sort::Added,
        Sort::Random,
    ];
    fn label(self) -> &'static str {
        match self {
            Sort::Name => "File name",
            Sort::Natural => "Name, numbers in order",
            Sort::Quality => "Quality",
            Sort::Title => "Title",
            Sort::Duration => "Duration",
            Sort::Bpm => "BPM",
            Sort::Loudness => "Loudness",
            Sort::Artist => "Artist",
            Sort::Album => "Album, in album order",
            Sort::Year => "Year, newest first",
            Sort::Genre => "Genre",
            Sort::Energy => "Energy, most first",
            Sort::Plays => "Most played",
            Sort::Added => "Recently added",
            Sort::Random => "Random",
        }
    }
    /// How the order is remembered in the settings.
    fn key(self) -> &'static str {
        match self {
            Sort::Name => "name",
            Sort::Natural => "natural",
            Sort::Quality => "quality",
            Sort::Title => "title",
            Sort::Duration => "duration",
            Sort::Bpm => "bpm",
            Sort::Loudness => "loudness",
            Sort::Artist => "artist",
            Sort::Album => "album",
            Sort::Year => "year",
            Sort::Genre => "genre",
            Sort::Energy => "energy",
            Sort::Plays => "plays",
            Sort::Added => "added",
            Sort::Random => "random",
        }
    }
    fn from_key(k: &str) -> Sort {
        Sort::ALL.iter().copied().find(|s| s.key() == k).unwrap_or(Sort::Name)
    }
    fn next(self) -> Sort {
        match self {
            Sort::Name => Sort::Natural,
            Sort::Natural => Sort::Quality,
            Sort::Quality => Sort::Title,
            Sort::Title => Sort::Duration,
            Sort::Duration => Sort::Bpm,
            Sort::Bpm => Sort::Loudness,
            Sort::Loudness => Sort::Artist,
            Sort::Artist => Sort::Album,
            Sort::Album => Sort::Year,
            Sort::Year => Sort::Genre,
            Sort::Genre => Sort::Energy,
            Sort::Energy => Sort::Plays,
            Sort::Plays => Sort::Added,
            Sort::Added => Sort::Random,
            Sort::Random => Sort::Name,
        }
    }
}

pub struct App {
    pub ui: slint::Weak<MainWindow>,
    pub scanner: Scanner,
    pub cfg: Config,
    pub mode: Mode,
    /// Track indices shown in the centre, in order.
    pub view_tracks: Vec<usize>,
    model: Rc<VecModel<TrackItem>>,
    row_of: HashMap<usize, usize>,
    visible: Rc<VecModel<RowSlot>>,
    /// pages of cards made before, with what they were made from (see `show_browse`)
    browse_cache: HashMap<u8, (BrowseStamp, BrowseMade)>,
    /// the library was (re)loaded: pages and covers are to be made ahead
    prepare_wanted: bool,
    /// how many cards each slot shows (see Pane in library.slint)
    slot_shown: Rc<VecModel<i32>>,
    /// every page's list for the UI, the lists of the pages not on screen, and which page is
    panes: Rc<VecModel<crate::Pane>>,
    /// every page's shape (see PaneShape)
    pane_shapes: Rc<VecModel<crate::PaneShape>>,
    pane_saved: Vec<Option<PaneState>>,
    cur_pane: usize,
    /// what the rows on screen were made from (library generation, its changes, folder names shown) and the track
    /// that played then: the same again means nothing to make (a page shown again)
    made: Option<(u64, u64, bool)>,
    made_playing: Option<usize>,
    /// the artist page shown last: the Artists page's list and its index (the Tracks / Albums tabs go back to it)
    artists_ctx: Option<(Vec<crate::browse::Entry>, usize)>,
    /// a page asked to start at the top: done once it is known whether its list changed (an unchanged page shown
    /// again stays where it was, with its rows already drawn)
    pending_top: bool,
    rows: (i32, i32),
    /// Tracks whose cover image is currently set in the model.
    with_image: HashSet<usize>,
    tree: Rc<VecModel<TreeRow>>,
    pinned: Rc<VecModel<TreeRow>>,
    subs: Rc<VecModel<SubItem>>,
    sub_covers: Vec<Option<String>>,
    mosaic: Vec<String>,
    pub sort: Sort,
    pub expanded: HashSet<PathBuf>,
    /// Track index playing now (highlighted in the views).
    pub playing: Option<usize>,
    refresh_pending: Arc<AtomicBool>,
    last_refresh: Instant,
    refresh_timer: slint::Timer,
    toast_timer: slint::Timer,
    pub menu_target: Option<MenuTarget>,
    pub playlists: Vec<crate::playlists::Playlist>,
    playlist_rows: Rc<VecModel<TreeRow>>,
    /// The library changed: the playlists look for their files again a little later (see `settle_playlists`).
    playlists_timer: slint::Timer,
    /// Queue view: the order position of the first row.
    queue_base: usize,
    /// The whole play order's length (with repeat on, the queue view wraps round to its start).
    queue_len: usize,
    /// Selected view rows (Ctrl / Shift click) and the row Shift extends from.
    pub selected: std::collections::BTreeSet<usize>,
    anchor: Option<usize>,
    /// The row the keyboard moves from.
    cursor: Option<usize>,
    /// The cards of the albums / artists / smart lists page.
    pub browse: Vec<crate::browse::Entry>,
    /// The search result chips, in the order of `subs`.
    search_targets: Vec<Target>,
    /// What playback was started from, as a page card (kind, name): only that card shows it plays.
    pub play_source: Option<(u8, String)>,
    /// The quality filter box's format chips, in order.
    qf_formats: RefCell<Vec<String>>,
    /// Where the user has been (Alt+Left goes back, Alt+Right forward again).
    back: Vec<Mode>,
    forward: Vec<Mode>,
    restoring: bool,
}

#[derive(Clone)]
pub enum MenuTarget {
    Track(usize),
    Folder(usize),
    Sort,
    AddToPlaylist(Vec<usize>),
    Sleep,
}

/// The scanner's notification: schedule one refresh on the UI thread (coalesced).
fn notifier(flag: Arc<AtomicBool>) -> crate::library::scanner::Notify {
    Arc::new(move || {
        if !flag.swap(true, Ordering::AcqRel) {
            let _ = slint::invoke_from_event_loop(|| {
                if let Some(app) = app() {
                    App::schedule_refresh(&app);
                }
            });
        }
    })
}

pub fn start(ui: &MainWindow) -> Rc<RefCell<App>> {
    let cfg = Config::load();
    let flag = Arc::new(AtomicBool::new(false));
    let scanner = Scanner::start(cfg.roots.clone(), notifier(flag.clone()));
    crate::shapes::wire(ui);
    COVERS.with(|c| *c.borrow_mut() = Some(CoverCache::new(on_cover_loaded)));
    let mode = Mode::Folder(cfg.last_folder.clone().or_else(|| cfg.roots.first().cloned()).unwrap_or_default());
    let cfg_sort = cfg.sort.clone();
    let app = Rc::new(RefCell::new(App {
        ui: ui.as_weak(),
        scanner,
        expanded: cfg.expanded.iter().cloned().collect(),
        cfg,
        mode,
        view_tracks: Vec::new(),
        model: Rc::new(VecModel::default()),
        row_of: HashMap::new(),
        visible: Rc::new(VecModel::default()),
        browse_cache: HashMap::new(),
        prepare_wanted: false,
        slot_shown: Rc::new(VecModel::default()),
        panes: Rc::new(VecModel::default()),
        pane_shapes: Rc::new(VecModel::default()),
        pane_saved: Vec::new(),
        cur_pane: 0,
        pending_top: false,
        artists_ctx: None,
        made: None,
        made_playing: None,
        rows: (0, -1),
        with_image: HashSet::new(),
        tree: Rc::new(VecModel::default()),
        pinned: Rc::new(VecModel::default()),
        subs: Rc::new(VecModel::default()),
        sub_covers: Vec::new(),
        mosaic: Vec::new(),
        sort: Sort::from_key(&cfg_sort),
        playing: None,
        refresh_pending: flag,
        last_refresh: Instant::now() - Duration::from_secs(1),
        refresh_timer: slint::Timer::default(),
        toast_timer: slint::Timer::default(),
        menu_target: None,
        playlists: crate::playlists::load_all(),
        playlist_rows: Rc::new(VecModel::default()),
        playlists_timer: slint::Timer::default(),
        queue_base: 0,
        queue_len: 0,
        selected: Default::default(),
        anchor: None,
        cursor: None,
        browse: Vec::new(),
        search_targets: Vec::new(),
        play_source: None,
        qf_formats: RefCell::new(Vec::new()),
        back: Vec::new(),
        forward: Vec::new(),
        restoring: false,
    }));
    {
        {
            // every page's list: the first one is the library's (the lists the app started with)
            let mut a = app.borrow_mut();
            let mut rows = Vec::new();
            for k in 0..PANES {
                let st = if k == 0 {
                    PaneState { model: a.model.clone(), visible: a.visible.clone(), slot_shown: a.slot_shown.clone(), ..PaneState::new() }
                } else {
                    PaneState::new()
                };
                rows.push(crate::Pane {
                    tracks: ModelRc::from(st.model.clone()),
                    slots: ModelRc::from(st.visible.clone()),
                    shown: ModelRc::from(st.slot_shown.clone()),
                });
                let view = a.cfg.view;
                a.pane_shapes.push(crate::PaneShape { view, searching: false, lines: 3, queue: false });
                a.pane_saved.push((k != 0).then_some(st));
            }
            a.panes.set_vec(rows);
        }
        let a = app.borrow();
        ui.set_tracks(ModelRc::from(a.model.clone()));
        ui.set_panes(ModelRc::from(a.panes.clone()));
        ui.set_pane_shapes(ModelRc::from(a.pane_shapes.clone()));
        ui.set_active_pane(0);
        ui.set_tree(ModelRc::from(a.tree.clone()));
        ui.set_pinned(ModelRc::from(a.pinned.clone()));
        ui.set_subs(ModelRc::from(a.subs.clone()));
        ui.set_playlists(ModelRc::from(a.playlist_rows.clone()));
        ui.set_view(a.cfg.view);
        ui.set_has_library(!a.cfg.roots.is_empty());
        crate::visual::show(ui, &a.cfg);
    }
    APP.with(|a| *a.borrow_mut() = Some(app.clone()));
    app.borrow().rebuild_playlists();
    app.borrow().show_quality();
    crate::browse::set_excluded(app.borrow().cfg.excluded.clone());
    wire(ui, &app);
    if cfg!(debug_assertions) {
        if let Some(v) = std::env::var("TVIMP_DEBUG_VIEW").ok().and_then(|v| v.parse().ok()) {
            app.borrow_mut().set_view(v);
        }
        if let Ok(q) = std::env::var("TVIMP_DEBUG_QUERY") {
            let weak = Rc::downgrade(&app);
            slint::Timer::single_shot(Duration::from_millis(1500), move || {
                if let Some(app) = weak.upgrade() {
                    if let Some(ui) = app.borrow().ui() {
                        ui.set_query(q.clone().into());
                    }
                    app.borrow_mut().show_search(&q, false);
                }
            });
        }
    }
    App::prepare_ahead(&app);
    app
}

fn on_cover_loaded(hash: &str) {
    if let Some(app) = app() {
        app.borrow_mut().cover_arrived(hash);
    }
    crate::player::cover_arrived(hash);
}

impl App {
    fn ui(&self) -> Option<MainWindow> {
        self.ui.upgrade()
    }

    /// At most ~5 refreshes per second while the scanner reports progress.
    fn schedule_refresh(app: &Rc<RefCell<App>>) {
        let wait = {
            let a = app.borrow();
            Duration::from_millis(200).saturating_sub(a.last_refresh.elapsed())
        };
        if wait.is_zero() {
            app.borrow_mut().refresh();
            App::prepare_if_wanted(app);
        } else {
            let weak = Rc::downgrade(app);
            app.borrow().refresh_timer.start(slint::TimerMode::SingleShot, wait, move || {
                if let Some(app) = weak.upgrade() {
                    app.borrow_mut().refresh();
                    App::prepare_if_wanted(&app);
                }
            });
        }
    }

    /// The library was (re)loaded: make the pages and read the covers ahead (see `prepare_ahead`).
    fn prepare_if_wanted(app: &Rc<RefCell<App>>) {
        let wanted = std::mem::take(&mut app.borrow_mut().prepare_wanted);
        if wanted {
            App::prepare_ahead(app);
        }
    }

    fn refresh(&mut self) {
        self.refresh_pending.store(false, Ordering::Release);
        self.last_refresh = Instant::now();
        let shared = self.scanner.shared.clone();
        let (rebuilt, changed) = {
            let mut lib = shared.lib.write().unwrap();
            let r = std::mem::take(&mut lib.rebuilt);
            let c = std::mem::take(&mut lib.changed);
            (r, c)
        };
        if rebuilt || !changed.is_empty() {
            self.settle_playlists_soon(rebuilt);
        }
        if rebuilt {
            self.warm_fonts();
            self.prepare_wanted = true;
            self.rebuild_tree();
            // the page stays where it is (scroll, hover, the open album): the library was re-read, nothing was opened
            match self.mode.clone() {
                Mode::Search(q) => self.show_search(&q, true),
                Mode::Entry(k, i) => {
                    // the tracks are numbered anew: the open album / artist / list is found again by its name
                    let name = self.browse.get(i).map(|e| e.name.clone());
                    {
                        let lib = shared.lib.read().unwrap();
                        self.browse = crate::browse::build(&lib, k);
                    }
                    match name.and_then(|n| self.browse.iter().position(|e| e.name == n)) {
                        Some(i) => self.open_entry(k, i, false),
                        None => self.show_browse(k, false),
                    }
                }
                m => self.show_mode(m, false),
            }
            // after this borrow ends: the player reads the library and the app too
            slint::Timer::single_shot(Duration::ZERO, crate::player::remap);
        } else if !changed.is_empty() {
            // the playing track was just read (a file opened from outside the library): Windows' media overlay
            // gets its real title and cover
            if let Some(t) = self.playing.filter(|t| changed.contains(t)) {
                let lib = shared.lib.read().unwrap();
                if let Some(tr) = lib.tracks.get(t) {
                    crate::integrations::show_media(tr);
                }
                drop(lib);
                // the window too, after this borrow ends
                slint::Timer::single_shot(Duration::ZERO, move || crate::player::tags_read(t));
            }
            match &self.mode {
                Mode::Search(q) => {
                    let q = q.clone();
                    self.show_search(&q, true);
                }
                // a page of cards keeps its cards until it is opened again (a card is not a track)
                Mode::Browse(_) | Mode::ArtistAlbums(_) | Mode::Wrapped(_) | Mode::Home => {}
                Mode::Folder(_) | Mode::Queue | Mode::Playlist(_) | Mode::Entry(..) => {
                    let lib = shared.lib.read().unwrap();
                    for i in &changed {
                        if let Some(&row) = self.row_of.get(i) {
                            let keep = self.model.row_data(row).filter(|r| r.has_cover).map(|r| r.cover);
                            let mut item = make_item(&lib, *i, row + 1, self.playing == Some(*i), false);
                            if let Some(img) = keep {
                                if lib.tracks[*i].cover.is_some() {
                                    item.cover = img;
                                    item.has_cover = true;
                                }
                            }
                            self.model.set_row_data(row, item);
                        }
                    }
                    drop(lib);
                    self.update_hero();
                    self.update_sub_covers();
                    self.load_visible();
                }
            }
        }
        self.update_scan_card();
    }

    fn update_scan_card(&self) {
        let Some(ui) = self.ui() else { return };
        let sh = &self.scanner.shared;
        let listing = sh.listing_active.load(Ordering::Acquire);
        let paused = sh.paused.load(Ordering::Acquire);
        let (total, probed, analyzed) = sh.lib.read().unwrap().counts();
        ui.set_scan_paused(paused);
        if listing {
            ui.set_scan_visible(true);
            ui.set_scan_title("Reading folders".into());
            ui.set_scan_detail(format!("{} audio files found", group(sh.listing.load(Ordering::Relaxed) as u64)).into());
            ui.set_scan_progress(0.0);
        } else if total > 0 && probed < total {
            ui.set_scan_visible(true);
            ui.set_scan_title(if paused { "Paused".into() } else { "Reading tags and covers".into() });
            ui.set_scan_detail(format!("{} / {} · format, tags, cover", group(probed as u64), group(total as u64)).into());
            ui.set_scan_progress(probed as f32 / total as f32);
        } else if total > 0 && analyzed < total {
            ui.set_scan_visible(true);
            ui.set_scan_title(if paused { "Paused".into() } else { "Analyzing library".into() });
            ui.set_scan_detail(format!("{} / {} · loudness + tempo", group(analyzed as u64), group(total as u64)).into());
            ui.set_scan_progress(analyzed as f32 / total as f32);
        } else {
            ui.set_scan_visible(false);
        }
    }

    // ---------------------------------------------------------------- tree

    pub fn rebuild_tree(&mut self) {
        let lib = self.scanner.shared.lib.read().unwrap();
        let selected = match &self.mode {
            Mode::Folder(p) => Some(p.clone()),
            _ => None,
        };
        let mut rows = Vec::new();
        let playing_dir: Option<PathBuf> = self.playing.and_then(|t| lib.tracks.get(t)).and_then(|t| Path::new(&t.path).parent().map(Path::to_path_buf));
        let playing_dir = &playing_dir;
        fn push(lib: &Library, f: usize, depth: i32, expanded: &HashSet<PathBuf>, selected: &Option<PathBuf>, playing: &Option<PathBuf>, rows: &mut Vec<TreeRow>) {
            let folder = &lib.folders[f];
            let open = expanded.contains(&folder.path) || depth == 0 && !expanded.contains(&folder.path.join("\u{0}closed"));
            rows.push(TreeRow {
                folder: f as i32,
                name: folder.name.clone().into(),
                count: if folder.total > 0 { group(folder.total as u64).into() } else { SharedString::default() },
                depth,
                has_kids: !folder.children.is_empty(),
                open: open && !folder.children.is_empty(),
                selected: selected.as_ref() == Some(&folder.path),
                kind: if depth == 0 { 1 } else { 0 },
                excluded: crate::browse::excluded_dir(&folder.path),
                playing: playing.as_ref().is_some_and(|d| d.starts_with(&folder.path)),
            });
            if open {
                for c in &folder.children {
                    push(lib, *c, depth + 1, expanded, selected, playing, rows);
                }
            }
        }
        for r in &lib.root_folders {
            push(&lib, *r, 0, &self.expanded, &selected, playing_dir, &mut rows);
        }
        self.tree.set_vec(rows);
        let pinned: Vec<TreeRow> = self
            .cfg
            .pinned
            .iter()
            .filter_map(|p| lib.folder_by_path.get(p).map(|f| (p, *f)))
            .map(|(p, f)| TreeRow {
                folder: f as i32,
                name: lib.folders[f].name.clone().into(),
                count: group(lib.folders[f].total as u64).into(),
                depth: 0,
                has_kids: false,
                open: false,
                selected: selected.as_ref() == Some(p),
                kind: 2,
                excluded: crate::browse::excluded_dir(p),
                playing: playing_dir.as_ref().is_some_and(|d| d.starts_with(p)),
            })
            .collect();
        self.pinned.set_vec(pinned);
    }

    fn folder_path(&self, f: i32) -> Option<PathBuf> {
        let lib = self.scanner.shared.lib.read().unwrap();
        lib.folders.get(f as usize).map(|x| x.path.clone())
    }

    pub fn toggle_folder(&mut self, f: i32) {
        let Some(path) = self.folder_path(f) else { return };
        let is_root = self.cfg.roots.contains(&path);
        if is_root {
            // roots are open by default; "closed" is remembered with a marker entry
            let marker = path.join("\u{0}closed");
            if !self.expanded.remove(&marker) {
                self.expanded.insert(marker);
            }
        } else if !self.expanded.remove(&path) {
            self.expanded.insert(path);
        }
        self.cfg.expanded = self.expanded.iter().cloned().collect();
        self.cfg.save();
        self.rebuild_tree();
    }

    // ---------------------------------------------------------------- views

    /// The user goes somewhere new: the place they leave goes on the back stack.
    fn remember(&mut self) {
        if self.restoring {
            return;
        }
        let here = self.mode.clone();
        if self.back.last() != Some(&here) {
            self.back.push(here);
            if self.back.len() > 60 {
                self.back.remove(0);
            }
        }
        self.forward.clear();
    }

    /// Alt+Left: the previous place (and Alt+Right the one left by it).
    pub fn go_back(&mut self) {
        let Some(m) = self.back.pop() else { return };
        self.forward.push(self.mode.clone());
        self.restoring = true;
        self.show_mode(m, true);
        self.restoring = false;
    }

    pub fn go_forward(&mut self) {
        let Some(m) = self.forward.pop() else { return };
        self.back.push(self.mode.clone());
        self.restoring = true;
        self.show_mode(m, true);
        self.restoring = false;
    }

    pub fn show_mode(&mut self, mode: Mode, scroll_top: bool) {
        match mode {
            Mode::Folder(p) => self.show_folder(&p, scroll_top),
            Mode::Search(q) => self.show_search(&q, false),
            Mode::Queue => self.show_queue(scroll_top),
            Mode::Playlist(i) => self.show_playlist(i, scroll_top),
            Mode::Browse(k) => self.show_browse(k, scroll_top),
            Mode::Entry(k, i) => self.open_entry(k, i, scroll_top),
            Mode::ArtistAlbums(_) => self.show_artist_albums(scroll_top),
            Mode::Wrapped(p) => self.show_wrapped(p, scroll_top),
            Mode::Home => self.show_home(scroll_top),
        }
    }

    pub fn rebuild_playlists(&self) {
        let lib = self.scanner.shared.lib.read().unwrap();
        let rows: Vec<TreeRow> = self
            .playlists
            .iter()
            .enumerate()
            .map(|(i, p)| TreeRow {
                folder: i as i32,
                name: p.name.clone().into(),
                count: group(p.tracks(&lib).len() as u64).into(),
                depth: 0,
                has_kids: false,
                open: false,
                selected: self.mode == Mode::Playlist(i),
                kind: 3,
                excluded: false,
                playing: false,
            })
            .collect();
        self.playlist_rows.set_vec(rows);
    }

    /// A list view that is not a folder (queue, playlist): hero texts and the cover mosaic from its tracks.
    fn show_list(&mut self, eyebrow: &str, title: &str, kind: i32, tracks: Vec<usize>, scroll_top: bool) {
        let (meta, covers) = {
            let lib = self.scanner.shared.lib.read().unwrap();
            let dur: f64 = tracks.iter().filter_map(|t| lib.tracks[*t].duration).sum();
            let mut seen: Vec<String> = Vec::new();
            for t in &tracks {
                if let Some(c) = &lib.tracks[*t].cover {
                    if !seen.contains(c) {
                        seen.push(c.clone());
                        if seen.len() == 4 {
                            break;
                        }
                    }
                }
            }
            (format!("{}  \u{00b7}  {}", tracks_n(tracks.len()), fmt_duration(dur)), seen)
        };
        self.subs.set_vec(Vec::new());
        self.sub_covers.clear();
        if let Some(ui) = self.ui() {
            ui.set_searching(false);
            ui.set_hero_kind(kind);
            ui.set_section_label(if kind == 2 { "QUEUE".into() } else { "TRACKS".into() });
            ui.set_can_sort(false);
            ui.set_badge_lines(3);
            ui.set_hero_eyebrow(eyebrow.into());
            ui.set_hero_title(title.into());
            ui.set_hero_meta(meta.into());
            ui.set_hero_art(art_for(title));
            ui.set_crumbs(ModelRc::new(VecModel::from(Vec::<SharedString>::new())));
            ui.set_empty_text(if kind == 2 { "The queue is empty. Play a folder or add tracks to the queue.".into() } else { "This playlist is empty. Add tracks from their menu (right-click).".into() });
            if scroll_top {
                self.pending_top = true;
            }
        }
        self.set_tracks(tracks, false);
        self.mosaic = covers;
        self.fill_mosaic();
        self.rebuild_tree();
        self.rebuild_playlists();
        if scroll_top {
            self.fade_in();
        }
    }

    /// The place in the play order of a row of the queue view (after the last track it wraps round, with repeat).
    pub fn queue_pos(&self, row: usize) -> usize {
        (self.queue_base + row) % self.queue_len.max(1)
    }

    /// Albums / artists / smart lists: one card per entry. Each card shows one of its tracks (one with a cover if
    /// possible) for the picture, so covers load the usual way.
    pub fn show_browse(&mut self, kind: u8, scroll_top: bool) {
        if scroll_top {
            self.remember();
        }
        self.enter(Mode::Browse(kind));
        let (entries, reps, mut items, covers, total) = self.browse_made(kind);
        for (i, e) in entries.iter().enumerate() {
            if let Some(it) = items.get_mut(i) {
                it.playing = self.card_playing(kind, e, self.playing);
            }
        }
        self.show_browse_made(kind, scroll_top, entries, reps, items, covers, total);
    }

    /// What a page of cards was made from: the library (and for smart lists the minute) and the quality filter.
    fn browse_stamp(&self, kind: u8) -> BrowseStamp {
        let lib = self.scanner.shared.lib.read().unwrap();
        // smart lists follow the clock (recently played, daily mix): made again every ten minutes
        let minute = if kind == crate::browse::SMART { crate::stats::now_secs() / 600 } else { 0 };
        (lib.generation, lib.changed_count, minute, format!("{}|{}", self.cfg.quality.summary(), self.card_sort(kind).key()))
    }

    /// The card order the page uses (Albums, Artists; other pages keep their own order).
    fn card_sort(&self, kind: u8) -> CardSort {
        match kind {
            crate::browse::ALBUMS => CardSort::from_key(&self.cfg.album_sort),
            crate::browse::ARTISTS => CardSort::from_key(&self.cfg.artist_sort),
            _ => CardSort::Name,
        }
    }

    /// A new card order for a page: kept in the settings, the page shown again from the top in it.
    pub fn set_card_sort(&mut self, kind: u8, s: CardSort) {
        match kind {
            crate::browse::ALBUMS => self.cfg.album_sort = s.key().to_string(),
            crate::browse::ARTISTS => self.cfg.artist_sort = s.key().to_string(),
            _ => return,
        }
        self.cfg.save();
        self.pending_top = true;
        self.show_browse(kind, false);
    }

    /// A page of cards: the one made before while nothing changed, else made now (and kept).
    fn browse_made(&mut self, kind: u8) -> BrowseMade {
        let stamp = self.browse_stamp(kind);
        if let Some(c) = self.browse_cache.get(&kind).filter(|c| c.0 == stamp) {
            return c.1.clone();
        }
        let made = self.make_browse(kind);
        self.browse_cache.insert(kind, (stamp, made.clone()));
        made
    }

    /// Makes the pages of cards ahead (after the library loaded), one at a time while nothing scrolls, and reads every
    /// cover of the library into memory: opening Albums, Artists or Smart lists the first time is then as quick as the
    /// second time, and no picture pops in.
    pub fn prepare_ahead(app: &Rc<RefCell<App>>) {
        App::prepare_after(app, Duration::from_millis(800), 0);
    }

    /// One step of `prepare_ahead`: the three pages one by one (each made once: while the library is still being
    /// analysed it changes all the time, and waiting for it to settle never got to the covers), then the covers.
    fn prepare_after(app: &Rc<RefCell<App>>, wait: Duration, step: usize) {
        let weak = Rc::downgrade(app);
        slint::Timer::single_shot(wait, move || {
            let Some(app) = weak.upgrade() else { return };
            if crate::shapes::scrolling() || app.try_borrow_mut().is_err() {
                App::prepare_after(&app, Duration::from_millis(300), step);
                return;
            }
            const KINDS: [u8; 3] = [crate::browse::ALBUMS, crate::browse::ARTISTS, crate::browse::SMART];
            match KINDS.get(step) {
                Some(kind) => {
                    let _ = app.borrow_mut().browse_made(*kind);
                    App::prepare_after(&app, Duration::from_millis(120), step + 1);
                }
                None => {
                    let a = app.borrow();
                    let lib = a.scanner.shared.lib.read().unwrap();
                    let mut seen = HashSet::new();
                    let hashes: Vec<String> = lib.tracks.iter().filter_map(|t| t.cover.clone()).filter(|h| seen.insert(h.clone())).collect();
                    drop(lib);
                    with_covers(|c| c.preload(hashes.iter().map(String::as_str)));
                    drop(a);
                }
            }
        });
    }

    /// What a page of cards shows: its entries, each card's picture track, the cards, the header's covers, all tracks.
    fn make_browse(&self, kind: u8) -> BrowseMade {
        {
            let lib_arc = self.scanner.shared.clone();
            let lib = lib_arc.lib.read().unwrap();
            let mut entries = crate::browse::build(&lib, kind);
            // the quality filter: an album / artist shows with the tracks that pass, none at all without any
            if self.cfg.quality.active() {
                for e in entries.iter_mut() {
                    e.tracks.retain(|t| lib.tracks.get(*t).is_some_and(|tr| self.cfg.quality.passes(tr)));
                }
                entries.retain(|e| !e.tracks.is_empty());
            }
            sort_entries(&lib, &mut entries, self.card_sort(kind));
            let reps: Vec<usize> = entries
                .iter()
                .map(|e| e.tracks.iter().copied().find(|t| lib.tracks[*t].cover.is_some()).or(e.tracks.first().copied()).unwrap_or(0))
                .collect();
            let items: Vec<TrackItem> = entries
                .iter()
                .enumerate()
                .map(|(i, e)| {
                    let mut it = make_item(&lib, reps[i], i + 1, false, false);
                    it.playing = self.card_playing(kind, e, self.playing);
                    let dur: f64 = e.tracks.iter().filter_map(|t| lib.tracks[*t].duration).sum();
                    let size: u64 = e.tracks.iter().map(|t| lib.tracks[*t].size).sum();
                    it.id = i as i32;
                    it.title = e.name.clone().into();
                    it.artist = e.sub.clone().into();
                    it.genre = SharedString::default();
                    it.art = art_for(&e.name);
                    it.size = crate::library::fmt_size(size).into();
                    it.dur = fmt_duration(dur).into();
                    it.ch = tracks_n(e.tracks.len()).into();
                    if kind == crate::browse::ARTISTS {
                        // the line under the name already says how many
                        it.ch = SharedString::default();
                    }
                    if e.tracks.is_empty() {
                        it.size = SharedString::default();
                        it.dur = SharedString::default();
                        it.ch = "Empty".into();
                    }
                    if kind == crate::browse::SMART {
                        // a list is not one of its tracks: its own word, never a borrowed cover
                        it.art.initials = e.word.clone().into();
                    }
                    it.bpm = SharedString::default();
                    it.bpm_n = SharedString::default();
                    if kind == crate::browse::ALBUMS {
                        // the album as a whole, not the track that lends its picture
                        album_badges(&lib, &e.tracks, &mut it);
                    }
                    if kind != crate::browse::ALBUMS {
                        // artists and lists mix formats: no single format badge
                        it.codec = SharedString::default();
                        it.bits = SharedString::default();
                        it.rate = SharedString::default();
                        it.kbps = SharedString::default();
                        it.lufs = SharedString::default();
                        it.lufs_n = SharedString::default();
                    }
                    it
                })
                .collect();
            let mut covers: Vec<String> = Vec::new();
            for r in reps.iter().filter(|_| kind != crate::browse::SMART) {
                if let Some(c) = &lib.tracks[*r].cover {
                    if !covers.contains(c) {
                        covers.push(c.clone());
                        if covers.len() == 4 {
                            break;
                        }
                    }
                }
            }
            let total: usize = entries.iter().map(|e| e.tracks.len()).sum();
            (entries, reps, items, covers, total)
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn show_browse_made(&mut self, kind: u8, scroll_top: bool, entries: Vec<crate::browse::Entry>, reps: Vec<usize>, items: Vec<TrackItem>, covers: Vec<String>, total: usize) {
        let count = entries.len();
        self.browse = entries;
        self.subs.set_vec(Vec::new());
        self.sub_covers.clear();
        let title = crate::browse::title(kind);
        if let Some(ui) = self.ui() {
            ui.set_searching(false);
            ui.set_hero_kind(4);
            ui.set_nav_active(3 + kind as i32);
            ui.set_section_label(match kind {
                crate::browse::ALBUMS => "ALBUMS".into(),
                crate::browse::ARTISTS => "ARTISTS".into(),
                _ => "LISTS".into(),
            });
            // albums and artists have their own orders (the menu by the label)
            let sortable = kind == crate::browse::ALBUMS || kind == crate::browse::ARTISTS;
            ui.set_can_sort(sortable);
            if sortable {
                ui.set_sort_label(self.card_sort(kind).label().into());
            }
            ui.set_badge_lines(if kind == crate::browse::ALBUMS { 3 } else { 1 });
            ui.set_hero_eyebrow("Library".into());
            ui.set_hero_title(title.into());
            let what = match kind {
                crate::browse::ALBUMS => "albums",
                crate::browse::ARTISTS => "artists",
                _ => "lists",
            };
            ui.set_hero_meta(format!("{} {what}  \u{00b7}  {} tracks", group(count as u64), group(total as u64)).into());
            let mut art = art_for(title);
            if kind == crate::browse::SMART {
                art.initials = "Smart".into();
            }
            ui.set_hero_art(art);
            ui.set_crumbs(ModelRc::new(VecModel::from(Vec::<SharedString>::new())));
            ui.set_empty_text(if kind == crate::browse::ALBUMS { "No album tags yet. Albums appear once your files carry album tags.".into() } else { "Nothing here yet.".into() });
            if scroll_top {
                self.pending_top = true;
            }
        }
        // the cards: the same model as tracks, `view_tracks` holds each card's picture track
        if reps == self.view_tracks && self.model.row_count() == items.len() {
            // the same cards (shown again): only what changed (a playing mark), the page stays where it was
            for (r, it) in items.into_iter().enumerate() {
                if self.model.row_data(r).is_some_and(|o| item_differs(&o, &it)) {
                    self.model.set_row_data(r, it);
                    SETS.with(|c| { let mut v = c.get(); v[1] += 1; c.set(v); });
                }
            }
            self.pending_top = false;
            self.apply_view();
        } else {
            self.row_of = reps.iter().enumerate().map(|(r, i)| (*i, r)).collect();
            self.view_tracks = reps;
            self.selected.clear();
            self.anchor = None;
            self.cursor = None;
            self.with_image.clear();
            self.model.set_vec(items);
        SETS.with(|c| { let mut v = c.get(); v[3] += 1; c.set(v); });
            self.apply_view();
            self.refresh_slots();
            self.top_if_asked();
        }
        self.load_visible();
        self.ensure_rows();
        self.mosaic = covers;
        self.fill_mosaic();
        self.rebuild_tree();
        self.rebuild_playlists();
        if scroll_top {
            self.fade_in();
        }
    }

    /// An album / artist / list opened from its page.
    pub fn open_entry(&mut self, kind: u8, i: usize, scroll_top: bool) {
        self.open_entry_in(kind, i, scroll_top, false);
    }

    /// `keep_list`: `browse` already holds the list `i` is a place in (the artist tabs).
    fn open_entry_in(&mut self, kind: u8, i: usize, scroll_top: bool, keep_list: bool) {
        if scroll_top {
            self.remember();
        }
        // an artist's album cards hold the whole album list (their ids are places in it)
        let from_artist_albums = kind == crate::browse::ALBUMS && matches!(self.mode, Mode::ArtistAlbums(_));
        if !keep_list && !from_artist_albums && (self.browse.is_empty() || !matches!(self.mode, Mode::Browse(k) | Mode::Entry(k, _) if k == kind)) {
            let lib_arc = self.scanner.shared.clone();
            let lib = lib_arc.lib.read().unwrap();
            self.browse = crate::browse::build(&lib, kind);
        }
        let Some(e) = self.browse.get(i).cloned() else { return };
        self.enter(Mode::Entry(kind, i));
        let eyebrow = match kind {
            crate::browse::ALBUMS => format!("Album  \u{00b7}  {}", e.sub),
            crate::browse::ARTISTS => "Artist".to_string(),
            _ => "Smart list".to_string(),
        };
        if let Some(ui) = self.ui() {
            ui.set_nav_active(3 + kind as i32);
        }
        self.show_list(&eyebrow, &e.name, 4, e.tracks.clone(), scroll_top);
        if let Some(ui) = self.ui() {
            ui.set_crumbs(ModelRc::new(VecModel::from(vec![SharedString::from(crate::browse::title(kind))])));
            if kind == crate::browse::ARTISTS {
                ui.set_artist_tab(0);
            }
        }
        if kind == crate::browse::ARTISTS {
            self.artists_ctx = Some((self.browse.clone(), i));
        }
    }

    pub fn show_queue(&mut self, scroll_top: bool) {
        if scroll_top {
            self.remember();
        }
        self.enter(Mode::Queue);
        // repeat all: after the last track the queue starts over, so the view goes on with the start
        let repeat = self.ui().map_or(0, |u| u.get_repeat());
        let (base, len, tracks) = crate::player::get()
            .map(|p| {
                let p = p.borrow();
                let base = p.pos.unwrap_or(0);
                let mut v: Vec<usize> = p.order.iter().skip(base).map(|q| p.queue[*q]).collect();
                if repeat == 1 && !p.order.is_empty() {
                    // round and round: at least a thousand rows (a long queue: one more round)
                    let len = p.order.len();
                    let rows = (len * 2).max(1000).min(len * 50).min(6000);
                    v = (0..rows).map(|r| p.queue[p.order[(base + r) % len]]).collect();
                }
                (base, p.order.len(), v)
            })
            .unwrap_or((0, 0, Vec::new()));
        self.queue_base = base;
        self.queue_len = len;
        if let Some(ui) = self.ui() {
            ui.set_nav_active(2);
        }
        self.show_list("Queue", "Up next", 2, tracks, scroll_top);
        if let Some(ui) = self.ui() {
            let note = match repeat {
                1 => "  \u{00b7}  on repeat: it goes round and round",
                2 => "  \u{00b7}  repeat one: this track plays again until you skip",
                _ => "",
            };
            if !note.is_empty() {
                ui.set_hero_meta(format!("{}{note}", ui.get_hero_meta()).into());
            }
        }
    }

    pub fn show_playlist(&mut self, i: usize, scroll_top: bool) {
        if scroll_top {
            self.remember();
        }
        if i >= self.playlists.len() {
            return;
        }
        self.enter(Mode::Playlist(i));
        let (name, tracks, missing) = {
            let lib = self.scanner.shared.lib.read().unwrap();
            let pl = &self.playlists[i];
            (pl.name.clone(), pl.tracks(&lib), pl.missing(&lib).count())
        };
        if let Some(ui) = self.ui() {
            ui.set_nav_active(0);
        }
        self.show_list("Playlist", &name, 3, tracks, scroll_top);
        if let Some(ui) = self.ui() {
            ui.set_hero_missing(missing as i32);
        }
    }

    /// The playlists look for the files of songs they do not find (new, renamed, moved) after the library changed. Not
    /// at every change: a library being read changes several times a second.
    fn settle_playlists_soon(&self, now: bool) {
        if self.playlists.is_empty() || self.playlists_timer.running() && !now {
            return;
        }
        let wait = if now { Duration::ZERO } else { Duration::from_secs(2) };
        self.playlists_timer.start(slint::TimerMode::SingleShot, wait, || {
            if let Some(app) = app() {
                app.borrow_mut().settle_playlists();
            }
        });
    }

    fn settle_playlists(&mut self) {
        let shared = self.scanner.shared.clone();
        let mut finder = None;
        let mut changed = Vec::new();
        {
            let lib = shared.lib.read().unwrap();
            for (i, p) in self.playlists.iter_mut().enumerate() {
                if crate::playlists::settle_one(p, &lib, &mut finder) {
                    let _ = crate::playlists::save(p);
                    changed.push(i);
                }
            }
        }
        self.rebuild_playlists();
        if let Mode::Playlist(i) = self.mode {
            if changed.contains(&i) {
                self.show_playlist(i, false);
            }
        }
    }

    /// Playlist files (M3U, or the CSV table Exportify makes from a Spotify playlist) become playlists; the last one is
    /// shown, a message says what came of them.
    pub fn import_playlists(&mut self, files: &[PathBuf]) {
        let shared = self.scanner.shared.clone();
        let (mut done, mut last, mut error) = (0, None, String::new());
        for f in files {
            let lib = shared.lib.read().unwrap();
            match crate::playlists::import(f, &mut self.playlists, &lib) {
                Ok(r) => {
                    done += 1;
                    last = Some(r);
                }
                Err(e) => error = e.to_string(),
            }
        }
        let Some(last) = last else {
            self.toast(&if files.len() == 1 { format!("Not imported: {error}") } else { "Those files are not playlists TVIMP can read".to_string() });
            return;
        };
        self.show_playlist(last.at, true);
        let msg = if files.len() == 1 {
            let lib = shared.lib.read().unwrap();
            let p = &self.playlists[last.at];
            let (have, missing) = (p.tracks(&lib).len(), p.missing(&lib).count());
            let what = if last.updated { "updated" } else { "imported" };
            if missing > 0 {
                format!("Playlist {what}: {} of {} songs are in your library", group(have as u64), group((have + missing) as u64))
            } else {
                format!("Playlist {what}: {}", tracks_n(have))
            }
        } else if done == files.len() {
            format!("{done} playlists imported")
        } else {
            format!("{done} of {} playlists imported", files.len())
        };
        self.toast(&msg);
    }

    /// The songs of the playlist that the library does not have, to read or to copy.
    fn show_missing(&self, i: usize) {
        const SHOWN: usize = 12;
        let (all, mut text) = {
            let lib = self.scanner.shared.lib.read().unwrap();
            let Some(p) = self.playlists.get(i) else { return };
            let all: Vec<String> = p.missing(&lib).map(crate::playlists::Entry::label).collect();
            (all, p.missing(&lib).take(SHOWN).map(crate::playlists::Entry::short_label).collect::<Vec<_>>().join("\n"))
        };
        if all.len() > SHOWN {
            text.push_str(&format!("\nand {} more", group((all.len() - SHOWN) as u64)));
        }
        text.push_str(if all.len() == 1 { "\n\nIt joins the playlist by itself once it is in your library." } else { "\n\nThey join the playlist by themselves once they are in your library." });
        crate::dialogs::confirm("Not in your library", &text, "Copy list", false, move || {
            crate::fileops::copy_text(&all.join("\n"));
            if let Some(app) = app() {
                app.borrow().toast("List copied");
            }
        });
    }

    /// A file renamed or moved in TVIMP: the playlists follow at once.
    pub fn playlists_path_moved(&mut self, from: &Path, to: &Path) {
        let (from, to) = (from.to_string_lossy(), to.to_string_lossy());
        for p in &mut self.playlists {
            let mut hit = false;
            for e in p.entries.iter_mut().filter(|e| e.path == from) {
                e.path = to.clone().into_owned();
                hit = true;
            }
            if hit {
                let _ = crate::playlists::save(p);
            }
        }
    }

    /// Right-click > Add to playlist: the playlists, and "New playlist".
    pub fn open_playlist_menu(&mut self, tracks: Vec<usize>) {
        let Some(ui) = self.ui() else { return };
        let ic = ui.global::<crate::Icons>();
        let mut items: Vec<MenuItem> = self
            .playlists
            .iter()
            .enumerate()
            .map(|(i, p)| MenuItem { id: format!("pl-{i}").into(), text: p.name.clone().into(), icon: ic.get_list_music(), danger: false, separator: false })
            .collect();
        if !items.is_empty() {
            items.push(MenuItem { id: "".into(), text: "".into(), icon: Image::default(), danger: false, separator: true });
        }
        items.push(MenuItem { id: "pl-new".into(), text: "New playlist".into(), icon: ic.get_plus(), danger: false, separator: false });
        self.menu_target = Some(MenuTarget::AddToPlaylist(tracks));
        ui.set_menu_items(ModelRc::new(VecModel::from(items)));
        ui.set_menu_open(true);
    }

    fn playlist_entries(&self, tracks: &[usize]) -> Vec<crate::playlists::Entry> {
        let lib = self.scanner.shared.lib.read().unwrap();
        tracks.iter().filter_map(|t| lib.tracks.get(*t)).map(crate::playlists::Entry::of).collect()
    }

    pub fn add_to_playlist(&mut self, i: usize, tracks: &[usize]) {
        let entries = self.playlist_entries(tracks);
        let Some(pl) = self.playlists.get_mut(i) else { return };
        pl.entries.extend(entries);
        let _ = crate::playlists::save(pl);
        let name = pl.name.clone();
        self.rebuild_playlists();
        self.toast(&format!("Added to {name}"));
        if self.mode == Mode::Playlist(i) {
            self.show_playlist(i, false);
        }
    }

    pub fn show_folder(&mut self, path: &Path, scroll_top: bool) {
        if scroll_top {
            self.remember();
        }
        let lib_arc = self.scanner.shared.clone();
        let lib = lib_arc.lib.read().unwrap();
        let mut path = path.to_path_buf();
        if !lib.folder_by_path.contains_key(&path) {
            if let Some(r) = lib.root_folders.first() {
                path = lib.folders[*r].path.clone();
            }
        }
        self.enter(Mode::Folder(path.clone()));
        let Some(&f) = lib.folder_by_path.get(&path) else {
            drop(lib);
            self.set_tracks(Vec::new(), false);
            if let Some(ui) = self.ui() {
                ui.set_searching(false);
                ui.set_hero_title(if self.cfg.roots.is_empty() { "".into() } else { "Reading your library".into() });
                ui.set_hero_meta("".into());
                ui.set_crumbs(ModelRc::new(VecModel::from(Vec::<SharedString>::new())));
                ui.set_empty_text("".into());
            }
            return;
        };
        let kids = lib.folders[f].children.clone();
        // "Unbox subfolders": every track below, folder by folder, and no subfolder tiles
        let flat = self.cfg.flatten && !kids.is_empty();
        let mut tracks = if flat {
            let mut all = Vec::new();
            lib.folder_tracks_recursive(f, &mut all);
            // hidden subfolders stay out (unless this folder is itself one of them)
            if !crate::browse::excluded_dir(&path) {
                all.retain(|t| !crate::browse::excluded(&lib.tracks[*t].path));
            }
            all
        } else {
            lib.folders[f].tracks.clone()
        };
        sort_tracks(&lib, &mut tracks, self.sort);
        // subfolders with the first cover found in each
        let mut subs = Vec::new();
        let old_covers = std::mem::take(&mut self.sub_covers);
        for c in kids.iter().filter(|_| !flat) {
            let mut all = Vec::new();
            lib.folder_tracks_recursive(*c, &mut all);
            let cover = all.iter().take(400).find_map(|t| lib.tracks[*t].cover.clone());
            self.sub_covers.push(cover);
            subs.push(SubItem {
                folder: *c as i32,
                name: lib.folders[*c].name.clone().into(),
                count: tracks_n(lib.folders[*c].total).into(),
                cover: Image::default(),
                has_cover: false,
                art: art_for(&lib.folders[*c].name),
                sec: 0,
                pos: 0,
                playing: self.playing.and_then(|t| lib.tracks.get(t)).is_some_and(|t| Path::new(&t.path).starts_with(&lib.folders[*c].path)),
            });
        }
        drop(lib);
        let same = self.subs.row_count() == subs.len()
            && subs.iter().enumerate().all(|(i, s)| self.subs.row_data(i).is_some_and(|o| o.folder == s.folder && o.name == s.name));
        if same {
            // the same subfolders (a library update): only what changed, the covers they show stay (unless they are
            // others now)
            for (i, mut s) in subs.into_iter().enumerate() {
                if let Some(old) = self.subs.row_data(i) {
                    if old_covers.get(i) == self.sub_covers.get(i) {
                        s.cover = old.cover.clone();
                        s.has_cover = old.has_cover;
                    }
                    if sub_differs(&old, &s) {
                        self.subs.set_row_data(i, s);
                    }
                }
            }
        } else {
            self.subs.set_vec(subs);
        }
        if let Some(ui) = self.ui() {
            ui.set_searching(false);
            ui.set_has_subs(!kids.is_empty());
            ui.set_flatten(self.cfg.flatten);
            ui.set_sort_label(self.sort.label().into());
            ui.set_empty_text("This folder has no audio files.".into());
            if scroll_top {
                self.pending_top = true;
            }
        }
        // flattened, each track says which subfolder it comes from
        self.set_tracks(tracks, flat);
        self.update_hero();
        self.fill_sub_covers();
        self.cfg.last_folder = Some(path);
        self.rebuild_tree();
        if scroll_top {
            self.fade_in();
        }
        // what the user looks at is analysed first
        self.scanner.prioritize(&self.view_tracks.iter().take(300).copied().collect::<Vec<_>>());
    }

    pub fn show_search(&mut self, q: &str, keep_scroll: bool) {
        let q = q.trim().to_string();
        // starting a search is a place to come back from; typing on in it is not
        if !q.is_empty() && !matches!(self.mode, Mode::Search(_)) {
            self.remember();
        }
        if q.is_empty() {
            // the search is cleared: back where it started (not a new step in the history)
            let back = self.cfg.last_folder.clone().or_else(|| self.cfg.roots.first().cloned()).unwrap_or_default();
            if self.back.last() == Some(&Mode::Folder(back.clone())) {
                self.back.pop();
            }
            self.restoring = true;
            self.show_folder(&back, true);
            self.restoring = false;
            return;
        }
        self.enter(Mode::Search(q.clone()));
        let lib_arc = self.scanner.shared.clone();
        let (found, chips, covers, secs) = {
            let lib = lib_arc.lib.read().unwrap();
            // lyrics become searchable once read (in the background); the results then refresh
            crate::search::ensure_lyrics(&lib, || {
                let _ = slint::invoke_from_event_loop(|| {
                    let Some(app) = app() else { return };
                    let q = match &app.borrow().mode {
                        Mode::Search(q) => Some(q.clone()),
                        _ => None,
                    };
                    if let Some(q) = q {
                        app.borrow_mut().show_search(&q, true);
                    }
                });
            });
            let found = crate::search::run(&lib, &q);
            let mut chips: Vec<SubItem> = Vec::new();
            let mut covers: Vec<Option<String>> = Vec::new();
            let mut targets: Vec<Target> = Vec::new();
            let mut secs: Vec<ChipSection> = Vec::new();
            let first_cover = |v: &[usize]| v.iter().take(400).find_map(|t| lib.tracks[*t].cover.clone());
            let mut section = |title: &str, items: Vec<(String, String, Option<String>, Target)>| {
                if items.is_empty() {
                    return;
                }
                let sec = secs.len() as i32;
                secs.push(ChipSection { title: title.into(), count: items.len() as i32 });
                for (pos, (name, line, cover, target)) in items.into_iter().enumerate() {
                    chips.push(SubItem {
                        folder: targets.len() as i32,
                        art: art_for(&name),
                        name: name.into(),
                        count: line.into(),
                        cover: Image::default(),
                        has_cover: false,
                        sec,
                        pos: pos as i32,
                        playing: false,
                    });
                    covers.push(cover);
                    targets.push(target);
                }
            };
            section(
                "ARTISTS",
                found
                    .artists
                    .iter()
                    .map(|e| (e.name.clone(), format!("Artist  \u{00b7}  {} tracks", group(e.tracks.len() as u64)), first_cover(&e.tracks), Target::Entry(crate::browse::ARTISTS, e.name.clone(), e.sub.clone())))
                    .collect(),
            );
            section(
                "ALBUMS",
                found
                    .albums
                    .iter()
                    .map(|e| (e.name.clone(), format!("Album  \u{00b7}  {}", e.sub), first_cover(&e.tracks), Target::Entry(crate::browse::ALBUMS, e.name.clone(), e.sub.clone())))
                    .collect(),
            );
            section(
                "FOLDERS",
                found
                    .folders
                    .iter()
                    .map(|f| {
                        let folder = &lib.folders[*f];
                        let mut all = Vec::new();
                        lib.folder_tracks_recursive(*f, &mut all);
                        (folder.name.clone(), format!("Folder  \u{00b7}  {} tracks", group(folder.total as u64)), first_cover(&all), Target::Folder(folder.path.clone()))
                    })
                    .collect(),
            );
            section(
                "IN THE LYRICS",
                found
                    .lyrics
                    .iter()
                    .map(|h| {
                        let t = &lib.tracks[h.track];
                        (format!("\u{201c}{}\u{201d}", h.line), format!("{}  \u{00b7}  {}", t.display_title(), t.display_artist()), t.cover.clone(), Target::Lyric(h.track, h.at))
                    })
                    .collect(),
            );
            self.search_targets = targets;
            (found, chips, covers, secs)
        };
        self.sub_covers = covers;
        self.subs.set_vec(chips);
        let nothing = found.tracks.is_empty() && secs.is_empty();
        if let Some(ui) = self.ui() {
            ui.set_searching(true);
            ui.set_badge_lines(3);
            ui.set_chip_secs(ModelRc::new(VecModel::from(secs)));
            ui.set_hero_eyebrow("Search".into());
            ui.set_hero_title(format!("\u{201c}{q}\u{201d}").into());
            let meta = if found.close && !nothing {
                "No explicit results found. You may also like (close to your search parameters):".to_string()
            } else {
                let mut parts = vec![tracks_n(found.tracks.len())];
                for (n, one, many) in [(found.artists.len(), "artist", "artists"), (found.albums.len(), "album", "albums"), (found.folders.len(), "folder", "folders"), (found.lyrics.len(), "in the lyrics", "in the lyrics")] {
                    if n > 0 {
                        parts.push(format!("{n} {}", if n == 1 { one } else { many }));
                    }
                }
                parts.join("  \u{00b7}  ")
            };
            ui.set_hero_meta(meta.into());
            ui.set_section_label(match (&found.meant, found.close) {
                (Some(m), true) => format!("TRACKS  \u{00b7}  CLOSE TO \u{201c}{}\u{201d}", m.to_uppercase()).into(),
                (None, true) => "TRACKS  \u{00b7}  MATCHING MOST OF THE WORDS".into(),
                _ => "TRACKS  \u{00b7}  BEST MATCH FIRST".into(),
            });
            ui.set_crumbs(ModelRc::new(VecModel::from(Vec::<SharedString>::new())));
            ui.set_empty_text("Nothing found, not even close. Fewer words help, or narrow one: artist:, album:, year:1990-1999, flac".into());
            if !keep_scroll {
                self.pending_top = true;
            }
        }
        self.set_tracks(found.tracks, true);
        self.fill_sub_covers();
        self.rebuild_tree();
    }

    /// A search chip was clicked. A lyric hit is returned: playing it needs the player (the caller drops `App`).
    pub fn open_target(&mut self, i: usize) -> Option<(usize, Option<f64>)> {
        match self.search_targets.get(i).cloned()? {
            Target::Entry(kind, name, sub) => {
                self.go_entry(kind, |e| e.name == name && e.sub == sub);
                None
            }
            Target::Folder(p) => {
                if let Some(parent) = p.parent() {
                    self.expanded.insert(parent.to_path_buf());
                }
                self.show_folder(&p, true);
                None
            }
            Target::Lyric(t, at) => Some((t, at)),
            Target::Nothing => None,
        }
    }

    /// Opens an album / artist page found by `find` (as if opened from its page; Back returns here).
    pub fn go_entry(&mut self, kind: u8, find: impl Fn(&crate::browse::Entry) -> bool) -> bool {
        let entries = {
            let lib_arc = self.scanner.shared.clone();
            let lib = lib_arc.lib.read().unwrap();
            crate::browse::build(&lib, kind)
        };
        let Some(i) = entries.iter().position(find) else { return false };
        self.remember();
        self.browse = entries;
        self.mode = Mode::Browse(kind);
        self.restoring = true;
        self.open_entry(kind, i, true);
        self.restoring = false;
        true
    }

    /// A track's album (Spotify-like: a click on a card or a title). Without an album tag: its folder. False when
    /// that is what is shown already (the click then selects).
    pub fn go_album(&mut self, t: usize) -> bool {
        let (has_album, dir) = {
            let lib = self.scanner.shared.lib.read().unwrap();
            let Some(tr) = lib.tracks.get(t) else { return false };
            (tr.album.as_deref().is_some_and(|a| !a.trim().is_empty()), Path::new(&tr.path).parent().map(Path::to_path_buf))
        };
        if has_album {
            if let Mode::Entry(crate::browse::ALBUMS, i) = self.mode {
                if self.browse.get(i).is_some_and(|e| e.tracks.contains(&t)) {
                    return false;
                }
            }
            if self.go_entry(crate::browse::ALBUMS, |e| e.tracks.contains(&t)) {
                return true;
            }
        }
        let Some(dir) = dir else { return false };
        if matches!(&self.mode, Mode::Folder(p) if *p == dir) {
            return false;
        }
        if let Some(parent) = dir.parent() {
            self.expanded.insert(parent.to_path_buf());
        }
        self.show_folder(&dir, true);
        true
    }

    /// A track's artist page. False when it has none or it is shown already.
    pub fn go_artist(&mut self, t: usize) -> bool {
        if let Mode::Entry(crate::browse::ARTISTS, i) = self.mode {
            if self.browse.get(i).is_some_and(|e| e.tracks.contains(&t)) {
                return false;
            }
        }
        self.go_entry(crate::browse::ARTISTS, |e| e.tracks.contains(&t))
    }

    /// A new folder, search or view is shown at once. (It used to fade in over 180 ms: that was waiting, and while
    /// fading the whole centre was drawn through an extra layer, ~20 ms a frame.)
    pub fn fade_in(&self) {}

    fn set_tracks(&mut self, mut tracks: Vec<usize>, show_folder: bool) {
        let lib_arc = self.scanner.shared.clone();
        let lib = lib_arc.lib.read().unwrap();
        // the quality filter: what does not pass is not listed (and so never played from here)
        let before = tracks.len();
        if self.cfg.quality.active() {
            tracks.retain(|t| lib.tracks.get(*t).is_some_and(|tr| self.cfg.quality.passes(tr)));
        }
        if let Some(ui) = self.ui() {
            ui.set_qf_hidden((before - tracks.len()) as i32);
            if before > 0 && tracks.is_empty() {
                ui.set_empty_text("Everything here is hidden by the quality filter (the FLAC button by the volume).".into());
            }
        }
        // the same tracks again (a library update while scanning): only the rows that changed, so the cards stay
        // (re-creating them made the hovered card's buttons blink)
        let made = (lib.generation, lib.changed_count, show_folder);
        if tracks == self.view_tracks && self.model.row_count() == tracks.len() && !tracks.is_empty() && self.made == Some(made) {
            // made from the same library already: only the playing mark may have moved (a page shown again)
            if self.made_playing != self.playing {
                for i in [self.made_playing, self.playing].into_iter().flatten() {
                    if let (Some(&r), Some(mut item)) = (self.row_of.get(&i), self.row_of.get(&i).and_then(|r| self.model.row_data(*r))) {
                        item.playing = self.playing == Some(i);
                        self.model.set_row_data(r, item);
                    }
                }
                self.made_playing = self.playing;
            }
            drop(lib);
            self.pending_top = false;
            self.apply_view();
            self.load_visible();
            self.ensure_rows();
            return;
        }
        if tracks == self.view_tracks && self.model.row_count() == tracks.len() && !tracks.is_empty() {
            self.made = Some(made);
            self.made_playing = self.playing;
            for (r, i) in tracks.iter().enumerate() {
                let mut item = make_item(&lib, *i, r + 1, self.playing == Some(*i), show_folder);
                if let Some(old) = self.model.row_data(r) {
                    if old.has_cover && lib.tracks[*i].cover.is_some() {
                        item.cover = old.cover.clone();
                        item.has_cover = true;
                    }
                    item.selected = old.selected;
                    if item_differs(&old, &item) {
                        self.model.set_row_data(r, item);
                        SETS.with(|c| { let mut v = c.get(); v[1] += 1; c.set(v); });
                    }
                }
            }
            drop(lib);
            self.pending_top = false;
            self.apply_view();
            self.load_visible();
            self.ensure_rows();
            return;
        }
        let items: Vec<TrackItem> = tracks.iter().enumerate().map(|(n, i)| make_item(&lib, *i, n + 1, self.playing == Some(*i), show_folder)).collect();
        self.made = Some(made);
        self.made_playing = self.playing;
        drop(lib);
        self.row_of = tracks.iter().enumerate().map(|(r, i)| (*i, r)).collect();
        self.view_tracks = tracks;
        self.selected.clear();
        self.anchor = None;
        self.cursor = None;
        self.apply_view();
        self.with_image.clear();
        self.model.set_vec(items);
        SETS.with(|c| { let mut v = c.get(); v[3] += 1; c.set(v); });
        self.refresh_slots();
        self.top_if_asked();
        self.load_visible();
        self.ensure_rows();
    }

    /// Loads every font the library's names need before they first scroll in: a title in a script the main font lacks
    /// (Japanese, Korean, symbols, ...) made Windows open a big fallback font the first time it was drawn, a frame of
    /// 10-15 ms in the middle of a scroll. One character of each block of characters, measured once in each weight.
    pub fn warm_fonts(&self) {
        let Some(ui) = self.ui() else { return };
        let started = Instant::now();
        let text = {
            let lib = self.scanner.shared.lib.read().unwrap();
            let mut blocks = std::collections::BTreeMap::new();
            for t in &lib.tracks {
                for s in [t.display_title(), t.display_artist()].iter().map(String::as_str).chain(t.album.as_deref()) {
                    for c in s.chars().filter(|c| !c.is_ascii()) {
                        blocks.entry(c as u32 >> 7).or_insert(c);
                    }
                }
            }
            blocks.into_values().collect::<String>()
        };
        if text.is_empty() || ui.get_font_warm() == text.as_str() {
            return;
        }
        ui.set_font_warm(text.as_str().into());
        let _ = ui.get_font_warm_w();
        if std::env::var_os("TVIMP_SNAP_WHEEL").is_some() {
            println!("fonts warmed: {} blocks in {:.1} ms", text.chars().count(), started.elapsed().as_secs_f64() * 1000.0);
        }
    }

    /// Shows a mode: its page's own list comes on screen first.
    fn enter(&mut self, mode: Mode) {
        self.switch_pane(pane_for(&mode));
        let left = matches!(std::mem::replace(&mut self.mode, mode), Mode::Playlist(_));
        if left {
            // the sidebar no longer marks it. Only the mark: callers may hold the library, which a rebuild reads too
            for r in 0..self.playlist_rows.row_count() {
                if let Some(mut row) = self.playlist_rows.row_data(r).filter(|r| r.selected) {
                    row.selected = false;
                    self.playlist_rows.set_row_data(r, row);
                }
            }
        }
        if let Some(ui) = self.ui() {
            ui.set_artist_tab(-1);
            ui.set_wrapped_period(-1);
            ui.set_hero_missing(0);
        }
    }

    /// Wrapped: the listening history of a period summed up (hours, plays, the busiest day and hour; the top artists,
    /// albums and genres as chips; the top tracks as the list). All time adds the plays counted before the history.
    pub fn show_wrapped(&mut self, period: u8, scroll_top: bool) {
        if scroll_top {
            self.remember();
        }
        self.enter(Mode::Wrapped(period));
        let now = crate::stats::now_secs() as i64;
        let since = match period {
            0 => crate::history::period_start(now, false),
            1 => crate::history::period_start(now, true),
            _ => i64::MIN,
        };
        let listens = crate::history::since(since);
        // per file: plays and seconds
        let mut per: HashMap<String, (u64, f64)> = HashMap::new();
        let (mut days, mut hours) = ([0.0f64; 7], [0.0f64; 24]);
        for l in &listens {
            let e = per.entry(l.path.clone()).or_default();
            e.0 += u64::from(l.done);
            e.1 += l.secs;
            let local = l.t + l.tz as i64 * 60;
            days[crate::history::weekday(local)] += l.secs;
            hours[crate::history::civil(local).3 as usize] += l.secs;
        }
        let lib_arc = self.scanner.shared.clone();
        let (artists, _, _, _, _) = self.browse_made(crate::browse::ARTISTS);
        let (albums, _, _, _, _) = self.browse_made(crate::browse::ALBUMS);
        let lib = lib_arc.lib.read().unwrap();
        if period == 2 {
            // the plays counted before the history began (at the track's length)
            for (path, s) in crate::stats::all() {
                let e = per.entry(path.clone()).or_default();
                if u64::from(s.plays) > e.0 {
                    let extra = u64::from(s.plays) - e.0;
                    let len = lib.by_path.get(&path).and_then(|t| lib.tracks[*t].duration).unwrap_or(0.0);
                    e.0 += extra;
                    e.1 += extra as f64 * len;
                }
            }
        }
        let of_track = |t: usize| lib.tracks.get(t).and_then(|x| per.get(&x.path)).copied().unwrap_or((0, 0.0));
        let mut top: Vec<(usize, u64, f64)> =
            per.iter().filter(|(_, v)| v.0 > 0 || v.1 > 0.0).filter_map(|(p, v)| lib.by_path.get(p).map(|t| (*t, v.0, v.1))).collect();
        top.sort_by(|a, b| b.1.cmp(&a.1).then(b.2.total_cmp(&a.2)));
        let total_secs: f64 = per.values().map(|v| v.1).sum();
        let total_plays: u64 = per.values().map(|v| v.0).sum();
        // artists, albums: summed over their tracks (the same entries as their pages)
        let rank = |entries: &[crate::browse::Entry]| {
            let mut v: Vec<(usize, u64, f64)> = entries
                .iter()
                .enumerate()
                .map(|(i, e)| {
                    let (n, s) = e.tracks.iter().map(|t| of_track(*t)).fold((0, 0.0), |a, b| (a.0 + b.0, a.1 + b.1));
                    (i, n, s)
                })
                .filter(|x| x.1 > 0 || x.2 > 60.0)
                .collect();
            v.sort_by(|a, b| b.2.total_cmp(&a.2).then(b.1.cmp(&a.1)));
            v.truncate(10);
            v
        };
        let top_artists = rank(&artists);
        let top_albums = rank(&albums);
        let artist_count = artists.iter().filter(|e| e.tracks.iter().any(|t| of_track(*t).1 > 0.0)).count();
        let mut genres: HashMap<String, (f64, Vec<usize>)> = HashMap::new();
        for (t, _, s) in &top {
            if let Some(g) = lib.tracks[*t].display_genre() {
                let e = genres.entry(g).or_default();
                e.0 += s;
                e.1.push(*t);
            }
        }
        let mut genres: Vec<(String, f64, Vec<usize>)> = genres.into_iter().map(|(g, (s, t))| (g, s, t)).collect();
        genres.sort_by(|a, b| b.1.total_cmp(&a.1));
        genres.truncate(8);
        let hm = |s: f64| {
            let m = (s / 60.0).round() as u64;
            if m >= 60 { format!("{} h {} min", m / 60, m % 60) } else { format!("{m} min") }
        };
        let plays = |n: u64| if n == 1 { "1 play".to_string() } else { format!("{} plays", group(n)) };
        let first_cover = |v: &[usize]| v.iter().take(400).find_map(|t| lib.tracks[*t].cover.clone());
        // the chips: three sections like the search's
        let mut chips: Vec<SubItem> = Vec::new();
        let mut covers: Vec<Option<String>> = Vec::new();
        let mut targets: Vec<Target> = Vec::new();
        let mut secs: Vec<ChipSection> = Vec::new();
        let mut section = |title: &str, items: Vec<(String, String, Option<String>, Option<Target>)>| {
            if items.is_empty() {
                return;
            }
            let sec = secs.len() as i32;
            secs.push(ChipSection { title: title.into(), count: items.len() as i32 });
            for (pos, (name, line, cover, target)) in items.into_iter().enumerate() {
                chips.push(SubItem {
                    folder: targets.len() as i32,
                    art: art_for(&name),
                    name: name.into(),
                    count: line.into(),
                    cover: Image::default(),
                    has_cover: false,
                    sec,
                    pos: pos as i32,
                    playing: false,
                });
                covers.push(cover);
                targets.push(target.unwrap_or(Target::Nothing));
            }
        };
        section(
            "TOP ARTISTS",
            top_artists
                .iter()
                .map(|(i, n, s)| {
                    let e = &artists[*i];
                    (e.name.clone(), format!("{}  \u{00b7}  {}", hm(*s), plays(*n)), first_cover(&e.tracks), Some(Target::Entry(crate::browse::ARTISTS, e.name.clone(), e.sub.clone())))
                })
                .collect(),
        );
        section(
            "TOP ALBUMS",
            top_albums
                .iter()
                .map(|(i, n, s)| {
                    let e = &albums[*i];
                    (e.name.clone(), format!("{}  \u{00b7}  {}", hm(*s), plays(*n)), first_cover(&e.tracks), Some(Target::Entry(crate::browse::ALBUMS, e.name.clone(), e.sub.clone())))
                })
                .collect(),
        );
        section("TOP GENRES", genres.iter().map(|(g, s, t)| (g.clone(), hm(*s), first_cover(t), None)).collect());
        let tracks: Vec<usize> = top.iter().take(200).map(|x| x.0).collect();
        let mosaic: Vec<String> = {
            let mut c: Vec<String> = Vec::new();
            for t in &tracks {
                if let Some(h) = &lib.tracks[*t].cover {
                    if !c.contains(h) {
                        c.push(h.clone());
                        if c.len() == 4 {
                            break;
                        }
                    }
                }
            }
            c
        };
        drop(lib);
        const DAYS: [&str; 7] = ["Mondays", "Tuesdays", "Wednesdays", "Thursdays", "Fridays", "Saturdays", "Sundays"];
        let busiest_day = (0..7).max_by(|a, b| days[*a].total_cmp(&days[*b])).filter(|d| days[*d] > 0.0);
        let busiest_hour = (0..24).max_by(|a, b| hours[*a].total_cmp(&hours[*b])).filter(|h| hours[*h] > 0.0);
        let mut meta = vec![format!("{} listened", hm(total_secs)), plays(total_plays), tracks_n(top.len()), format!("{} artists", group(artist_count as u64))];
        if let (Some(d), Some(h)) = (busiest_day, busiest_hour) {
            meta.push(format!("mostly on {}, around {h}:00", DAYS[d]));
        }
        self.search_targets = targets;
        self.sub_covers = covers;
        self.subs.set_vec(chips);
        if let Some(ui) = self.ui() {
            ui.set_searching(true);
            ui.set_badge_lines(3);
            ui.set_chip_secs(ModelRc::new(VecModel::from(secs)));
            ui.set_hero_kind(4);
            ui.set_nav_active(6);
            ui.set_hero_eyebrow("Wrapped".into());
            let (y, ..) = crate::history::civil(now + crate::history::tz_minutes() as i64 * 60);
            const MONTHS: [&str; 12] = ["January", "February", "March", "April", "May", "June", "July", "August", "September", "October", "November", "December"];
            let (_, m, ..) = crate::history::civil(now + crate::history::tz_minutes() as i64 * 60);
            ui.set_hero_title(match period {
                0 => MONTHS[(m as usize).saturating_sub(1).min(11)].into(),
                1 => y.to_string().into(),
                _ => "All time".into(),
            });
            ui.set_hero_meta(meta.join("  \u{00b7}  ").into());
            ui.set_hero_art(art_for("Wrapped"));
            ui.set_section_label("TOP TRACKS".into());
            ui.set_crumbs(ModelRc::new(VecModel::from(Vec::<SharedString>::new())));
            ui.set_empty_text(
                "Nothing listened in this time yet. TVIMP keeps a history of every listen from now on (history.jsonl in its settings folder, an open format)."
                    .into(),
            );
            ui.set_wrapped_period(period as i32);
            if scroll_top {
                self.pending_top = true;
            }
        }
        // where each lives (the search's rows have that line)
        self.set_tracks(tracks, true);
        self.mosaic = mosaic;
        self.fill_mosaic();
        self.fill_sub_covers();
        self.rebuild_tree();
    }

    /// Home: what to play now. Albums played lately, lists made for you, the newest albums, the artists played
    /// most, and the tracks played lately (from the listening history; a new library shows its newest tracks).
    pub fn show_home(&mut self, scroll_top: bool) {
        if scroll_top {
            self.remember();
        }
        self.enter(Mode::Home);
        let now = crate::stats::now_secs() as i64;
        let tz = crate::history::tz_minutes() as i64 * 60;
        let listens = crate::history::since(now - 60 * 86_400);
        let (albums, _, _, _, _) = self.browse_made(crate::browse::ALBUMS);
        let (artists, _, _, _, _) = self.browse_made(crate::browse::ARTISTS);
        let (smart, _, _, _, _) = self.browse_made(crate::browse::SMART);
        let lib_arc = self.scanner.shared.clone();
        let lib = lib_arc.lib.read().unwrap();
        // the tracks played lately, newest first, each once
        let mut seen = HashSet::new();
        let mut recent: Vec<usize> = Vec::new();
        for l in listens.iter().rev() {
            if let Some(&t) = lib.by_path.get(&l.path) {
                if seen.insert(t) {
                    recent.push(t);
                }
            }
        }
        let album_of: HashMap<usize, usize> = albums.iter().enumerate().flat_map(|(a, e)| e.tracks.iter().map(move |t| (*t, a))).collect();
        let mut jump: Vec<usize> = Vec::new();
        for t in &recent {
            if let Some(a) = album_of.get(t) {
                if !jump.contains(a) {
                    jump.push(*a);
                    if jump.len() == 10 {
                        break;
                    }
                }
            }
        }
        let mut newest: Vec<(i64, usize)> = albums.iter().enumerate().map(|(i, e)| (e.tracks.iter().map(|t| lib.tracks[*t].mtime).max().unwrap_or(0), i)).collect();
        newest.sort_by(|a, b| b.0.cmp(&a.0));
        let stats = crate::stats::all();
        let plays_of = |e: &crate::browse::Entry| -> u64 { e.tracks.iter().map(|t| stats.get(&lib.tracks[*t].path).map_or(0, |s| s.plays as u64)).sum() };
        let mut top_artists: Vec<(u64, usize)> = artists.iter().enumerate().map(|(i, e)| (plays_of(e), i)).filter(|x| x.0 > 0).collect();
        top_artists.sort_by(|a, b| b.0.cmp(&a.0));
        const FOR_YOU: [&str; 8] = ["Liked songs", "Daily mix", "Discover", "On repeat", "Forgotten favourites", "High energy", "Chill", "Focus"];
        let first_cover = |v: &[usize]| v.iter().take(400).find_map(|t| lib.tracks[*t].cover.clone());
        let mut chips: Vec<SubItem> = Vec::new();
        let mut covers: Vec<Option<String>> = Vec::new();
        let mut targets: Vec<Target> = Vec::new();
        let mut secs: Vec<ChipSection> = Vec::new();
        let mut section = |title: &str, items: Vec<(String, String, Option<String>, Target)>| {
            if items.is_empty() {
                return;
            }
            let sec = secs.len() as i32;
            secs.push(ChipSection { title: title.into(), count: items.len() as i32 });
            for (pos, (name, line, cover, target)) in items.into_iter().enumerate() {
                chips.push(SubItem {
                    folder: targets.len() as i32,
                    art: art_for(&name),
                    name: name.into(),
                    count: line.into(),
                    cover: Image::default(),
                    has_cover: false,
                    sec,
                    pos: pos as i32,
                    playing: false,
                });
                covers.push(cover);
                targets.push(target);
            }
        };
        let album_chip = |e: &crate::browse::Entry| (e.name.clone(), e.sub.clone(), first_cover(&e.tracks), Target::Entry(crate::browse::ALBUMS, e.name.clone(), e.sub.clone()));
        section("JUMP BACK IN", jump.iter().map(|a| album_chip(&albums[*a])).collect());
        section(
            "MADE FOR YOU",
            FOR_YOU
                .iter()
                .filter_map(|n| smart.iter().find(|e| e.name == *n))
                .map(|e| (e.name.clone(), e.sub.clone(), first_cover(&e.tracks), Target::Entry(crate::browse::SMART, e.name.clone(), e.sub.clone())))
                .collect(),
        );
        section("NEW IN YOUR LIBRARY", newest.iter().take(10).map(|(_, i)| album_chip(&albums[*i])).collect());
        section(
            "YOUR ARTISTS",
            top_artists
                .iter()
                .take(10)
                .map(|(n, i)| {
                    let e = &artists[*i];
                    let plays = if *n == 1 { "1 play".to_string() } else { format!("{} plays", group(*n)) };
                    (e.name.clone(), plays, first_cover(&e.tracks), Target::Entry(crate::browse::ARTISTS, e.name.clone(), e.sub.clone()))
                })
                .collect(),
        );
        // the tracks: played lately, or (nothing played yet) the newest
        let played = !recent.is_empty();
        let tracks: Vec<usize> = if played {
            recent.into_iter().take(100).collect()
        } else {
            let mut v: Vec<usize> = (0..lib.tracks.len()).filter(|i| !crate::browse::excluded(&lib.tracks[*i].path)).collect();
            v.sort_by_key(|i| std::cmp::Reverse(lib.tracks[*i].mtime));
            v.truncate(100);
            v
        };
        let mosaic: Vec<String> = {
            let mut c: Vec<String> = Vec::new();
            for t in &tracks {
                if let Some(h) = &lib.tracks[*t].cover {
                    if !c.contains(h) {
                        c.push(h.clone());
                        if c.len() == 4 {
                            break;
                        }
                    }
                }
            }
            c
        };
        let total = lib.tracks.len();
        drop(lib);
        let (_, mo, d, h, _) = crate::history::civil(now + tz);
        const DAYS: [&str; 7] = ["Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday", "Sunday"];
        const MONTHS: [&str; 12] = ["January", "February", "March", "April", "May", "June", "July", "August", "September", "October", "November", "December"];
        let greeting = match h {
            5..=11 => "Good morning",
            12..=17 => "Good afternoon",
            18..=22 => "Good evening",
            _ => "Late night",
        };
        self.search_targets = targets;
        self.sub_covers = covers;
        self.subs.set_vec(chips);
        if let Some(ui) = self.ui() {
            ui.set_searching(true);
            ui.set_badge_lines(3);
            ui.set_chip_secs(ModelRc::new(VecModel::from(secs)));
            ui.set_hero_kind(4);
            ui.set_nav_active(7);
            ui.set_hero_eyebrow("Home".into());
            ui.set_hero_title(greeting.into());
            ui.set_hero_meta(
                format!(
                    "{}, {d} {}  \u{00b7}  {}",
                    DAYS[crate::history::weekday(now + tz)],
                    MONTHS[(mo as usize).saturating_sub(1).min(11)],
                    tracks_n(total)
                )
                .into(),
            );
            ui.set_hero_art(art_for("Home"));
            ui.set_section_label(if played { "PLAYED LATELY".into() } else { "NEWEST TRACKS".into() });
            ui.set_crumbs(ModelRc::new(VecModel::from(Vec::<SharedString>::new())));
            ui.set_empty_text("Add a music folder in Settings > Library and this page fills up.".into());
            ui.set_wrapped_period(-1);
            if scroll_top {
                self.pending_top = true;
            }
        }
        self.set_tracks(tracks, true);
        self.mosaic = mosaic;
        self.fill_mosaic();
        self.fill_sub_covers();
        self.rebuild_tree();
    }

    /// The Wrapped page's buttons: a period (0..2), CSV export (10), the history file (11).
    pub fn wrapped_set(&mut self, k: i32) {
        match k {
            0..=2 => {
                self.cfg.wrapped = k as u8;
                self.cfg.save();
                self.show_wrapped(k as u8, false);
            }
            10 => {
                let Some(to) = rfd::FileDialog::new().set_title("Export the listening history").set_file_name("tvimp-history.csv").add_filter("CSV", &["csv"]).save_file() else {
                    return;
                };
                match crate::history::export_csv(&to) {
                    Ok(n) => self.toast(&format!("{n} listens exported")),
                    Err(e) => self.toast(&format!("Could not export: {e}")),
                }
            }
            11 => {
                let f = crate::history::file();
                if f.exists() {
                    let _ = opener::reveal(&f);
                } else {
                    self.toast("No history yet: it starts with the next track you listen to");
                }
            }
            _ => {}
        }
    }

    /// The artist page's tabs: 0 their tracks, 1 their albums.
    pub fn artist_tab(&mut self, tab: i32) {
        let Some((list, i)) = self.artists_ctx.clone() else { return };
        if tab == 1 {
            self.show_artist_albums(true);
        } else {
            self.browse = list;
            self.open_entry_in(crate::browse::ARTISTS, i, true, true);
        }
    }

    /// The artist's albums as cards (in the Albums page's order); a card opens its album.
    pub fn show_artist_albums(&mut self, scroll_top: bool) {
        let Some((list, i)) = self.artists_ctx.clone() else { return };
        let Some(artist) = list.get(i).cloned() else { return };
        if scroll_top {
            self.remember();
        }
        self.enter(Mode::ArtistAlbums(i));
        let (entries, reps, items, _, _) = self.browse_made(crate::browse::ALBUMS);
        let mine: HashSet<usize> = artist.tracks.iter().copied().collect();
        let picks: Vec<usize> = entries.iter().enumerate().filter(|(_, e)| e.tracks.iter().any(|t| mine.contains(t))).map(|(k, _)| k).collect();
        let reps: Vec<usize> = picks.iter().map(|k| reps[*k]).collect();
        let total: usize = picks.iter().map(|k| entries[*k].tracks.len()).sum();
        // a card keeps its place in the whole album list as its id: opening it opens that album
        let items: Vec<TrackItem> = picks
            .iter()
            .enumerate()
            .map(|(n, k)| {
                let mut it = items[*k].clone();
                it.num = n as i32 + 1;
                it.playing = self.card_playing(crate::browse::ALBUMS, &entries[*k], self.playing);
                it
            })
            .collect();
        let covers: Vec<String> = {
            let lib = self.scanner.shared.lib.read().unwrap();
            let mut c: Vec<String> = Vec::new();
            for r in &reps {
                if let Some(h) = &lib.tracks[*r].cover {
                    if !c.contains(h) {
                        c.push(h.clone());
                        if c.len() == 4 {
                            break;
                        }
                    }
                }
            }
            c
        };
        self.browse = entries;
        self.subs.set_vec(Vec::new());
        self.sub_covers.clear();
        if let Some(ui) = self.ui() {
            ui.set_searching(false);
            ui.set_hero_kind(4);
            ui.set_nav_active(3 + crate::browse::ARTISTS as i32);
            ui.set_section_label("ALBUMS".into());
            ui.set_can_sort(false);
            ui.set_badge_lines(3);
            ui.set_hero_eyebrow("Artist".into());
            ui.set_hero_title(artist.name.clone().into());
            ui.set_hero_meta(format!("{}  \u{00b7}  {}", if picks.len() == 1 { "1 album".to_string() } else { format!("{} albums", picks.len()) }, tracks_n(total)).into());
            ui.set_hero_art(art_for(&artist.name));
            ui.set_crumbs(ModelRc::new(VecModel::from(vec![SharedString::from(crate::browse::title(crate::browse::ARTISTS))])));
            ui.set_empty_text("No albums: this artist's tracks carry no album tags.".into());
            ui.set_artist_tab(1);
            if scroll_top {
                self.pending_top = true;
            }
        }
        if reps == self.view_tracks && self.model.row_count() == items.len() {
            for (r, it) in items.into_iter().enumerate() {
                if self.model.row_data(r).is_some_and(|o| item_differs(&o, &it)) {
                    self.model.set_row_data(r, it);
                }
            }
            self.pending_top = false;
            self.apply_view();
        } else {
            self.row_of = reps.iter().enumerate().map(|(r, i)| (*i, r)).collect();
            self.view_tracks = reps;
            self.selected.clear();
            self.anchor = None;
            self.cursor = None;
            self.with_image.clear();
            self.model.set_vec(items);
            self.apply_view();
            self.refresh_slots();
            self.top_if_asked();
        }
        self.load_visible();
        self.ensure_rows();
        self.mosaic = covers;
        self.fill_mosaic();
        self.rebuild_tree();
    }

    /// Puts page `k`'s list on screen, where it was left. The page on screen keeps its list, rows and their pictures
    /// while hidden (a page shown again draws nothing new: one frame instead of 15-35 ms).
    fn switch_pane(&mut self, k: usize) {
        if k == self.cur_pane || k >= PANES || self.pane_saved.len() < PANES {
            return;
        }
        let ui = self.ui();
        let scroll = ui.as_ref().map_or(0.0, |u| u.get_scroll_pos());
        let leaving = PaneState {
            model: self.model.clone(),
            visible: self.visible.clone(),
            slot_shown: self.slot_shown.clone(),
            view_tracks: std::mem::take(&mut self.view_tracks),
            row_of: std::mem::take(&mut self.row_of),
            with_image: std::mem::take(&mut self.with_image),
            rows: self.rows,
            scroll,
            made: self.made.take(),
            made_playing: self.made_playing.take(),
        };
        let old = self.cur_pane;
        self.pane_saved[old] = Some(leaving);
        let st = self.pane_saved[k].take().unwrap_or_else(PaneState::new);
        self.model = st.model;
        self.visible = st.visible;
        self.slot_shown = st.slot_shown;
        self.view_tracks = st.view_tracks;
        self.row_of = st.row_of;
        self.with_image = st.with_image;
        self.rows = st.rows;
        self.made = st.made;
        self.made_playing = st.made_playing;
        self.cur_pane = k;
        self.selected.clear();
        self.anchor = None;
        self.cursor = None;
        if let Some(ui) = ui {
            ui.set_tracks(ModelRc::from(self.model.clone()));
            ui.set_active_pane(k as i32);
            ui.set_scroll_instant(true);
            ui.set_scroll_target(st.scroll);
            ui.set_scroll_pos(st.scroll);
        }
    }

    /// The page on screen takes the shape the window shows now (view, search rows, badge lines, queue rows); only a
    /// real change is set (setting it redraws that page's rows).
    fn sync_pane(&self) {
        let Some(ui) = self.ui() else { return };
        let Some(mut p) = self.pane_shapes.row_data(self.cur_pane) else { return };
        // from the page's mode itself (the window's own values pass through other pages' ones while a page is being
        // shown: the shape flipped twice and the rows were drawn again)
        let view = match self.mode {
            Mode::Queue if self.cfg.view == 0 => 1,
            Mode::Browse(_) | Mode::ArtistAlbums(_) => 0,
            _ => self.cfg.view,
        };
        let lines = match self.mode {
            Mode::Browse(k) if k != crate::browse::ALBUMS => 1,
            _ => 3,
        };
        let want = (view, matches!(self.mode, Mode::Search(_) | Mode::Wrapped(_) | Mode::Home), lines, self.mode == Mode::Queue);
        let _ = &ui;
        if (p.view, p.searching, p.lines, p.queue) != want {
            (p.view, p.searching, p.lines, p.queue) = want;
            self.pane_shapes.set_row_data(self.cur_pane, p);
            SETS.with(|c| { let mut v = c.get(); v[2] += 1; c.set(v); });
        }
    }

    /// The rows on screen have their slots (a page shown the first time has none yet).
    fn ensure_rows(&mut self) {
        let Some(ui) = self.ui() else { return };
        let (first, last) = (ui.get_first_row(), ui.get_last_row());
        self.rows_needed(first, last);
    }

    /// Scrolls to the top if a page asked for it (its list changed).
    fn top_if_asked(&mut self) {
        if std::mem::take(&mut self.pending_top) {
            if let Some(ui) = self.ui() {
                ui.invoke_reset_scroll();
            }
        }
    }

    /// Every row slot shows its row of the current list again (its covers too).
    fn refresh_slots(&mut self) {
        for slot in 0..self.visible.row_count() {
            if let Some(old) = self.visible.row_data(slot) {
                let fresh = self.slot_data(old.r);
                self.visible.set_row_data(slot, fresh);
                SETS.with(|c| { let mut v = c.get(); v[0] += 1; c.set(v); });
            }
        }
    }

    fn update_hero(&mut self) {
        let Some(ui) = self.ui() else { return };
        let Mode::Folder(path) = &self.mode else { return };
        let lib_arc = self.scanner.shared.clone();
        let lib = lib_arc.lib.read().unwrap();
        let Some(&f) = lib.folder_by_path.get(path) else { return };
        let folder = &lib.folders[f];
        let mut all = Vec::new();
        lib.folder_tracks_recursive(f, &mut all);
        let dur: f64 = all.iter().filter_map(|t| lib.tracks[*t].duration).sum();
        let size: u64 = all.iter().map(|t| lib.tracks[*t].size).sum();
        let lossless = all.iter().filter(|t| lib.tracks[**t].lossless).count();
        let mut meta = vec![tracks_n(all.len())];
        if !folder.children.is_empty() {
            let n = folder.children.len();
            meta.push(format!("{n} {}", if n == 1 { "subfolder" } else { "subfolders" }));
        }
        if dur > 0.0 {
            meta.push(fmt_duration(dur));
        }
        meta.push(fmt_size(size));
        if lossless > 0 {
            meta.push(format!("{} lossless", group(lossless as u64)));
        }
        ui.set_hero_kind(0);
        ui.set_nav_active(1);
        ui.set_section_label("TRACKS".into());
        ui.set_can_sort(true);
        ui.set_badge_lines(3);
        // the page's rows take this shape too (it was set after the rows: a folder opened after the Artists page kept
        // their one line of badges, and the cards' third line ran out under them)
        self.sync_pane();
        ui.set_hero_eyebrow(if folder.parent.is_none() { "Library folder".into() } else { "Folder".into() });
        ui.set_hero_title(folder.name.clone().into());
        ui.set_hero_art(art_for(&folder.name));
        ui.set_hero_meta(meta.join("  \u{00b7}  ").into());
        ui.set_hero_pinned(self.cfg.pinned.contains(path));
        // breadcrumbs: root .. this folder (the open folder belongs in the path too)
        let mut crumbs = Vec::new();
        let mut cur = Some(f);
        while let Some(c) = cur {
            crumbs.push(SharedString::from(lib.folders[c].name.as_str()));
            cur = lib.folders[c].parent;
        }
        crumbs.reverse();
        // the last four levels (crumb clicks count from the end, so a cut-off start is fine)
        if crumbs.len() > 4 {
            crumbs.drain(..crumbs.len() - 4);
        }
        ui.set_crumbs(ModelRc::new(VecModel::from(crumbs)));
        // cover mosaic: the first four different covers
        let mut seen = Vec::new();
        for t in all.iter().take(2000) {
            if let Some(c) = &lib.tracks[*t].cover {
                if !seen.contains(c) {
                    seen.push(c.clone());
                    if seen.len() == 4 {
                        break;
                    }
                }
            }
        }
        drop(lib);
        self.mosaic = seen;
        self.fill_mosaic();
    }

    fn fill_mosaic(&self) {
        let Some(ui) = self.ui() else { return };
        // positions stay fixed while the pictures load (no jumping from one cover to a mosaic)
        let loaded: Vec<Option<Image>> = self.mosaic.iter().map(|h| with_covers(|c| c.get(h)).flatten()).collect();
        ui.set_mosaic_total(self.mosaic.len() as i32);
        ui.set_mosaic_ready(ModelRc::new(VecModel::from(loaded.iter().map(Option::is_some).collect::<Vec<_>>())));
        ui.set_mosaic(ModelRc::new(VecModel::from(loaded.into_iter().map(Option::unwrap_or_default).collect::<Vec<_>>())));
    }

    /// Subfolders whose tracks were not read yet get their cover once a track has one.
    fn update_sub_covers(&mut self) {
        if self.sub_covers.iter().all(Option::is_some) {
            return;
        }
        let lib_arc = self.scanner.shared.clone();
        let lib = lib_arc.lib.read().unwrap();
        for i in 0..self.sub_covers.len() {
            if self.sub_covers[i].is_some() {
                continue;
            }
            let Some(s) = self.subs.row_data(i) else { continue };
            let mut all = Vec::new();
            lib.folder_tracks_recursive(s.folder as usize, &mut all);
            self.sub_covers[i] = all.iter().take(400).find_map(|t| lib.tracks[*t].cover.clone());
        }
        drop(lib);
        self.fill_sub_covers();
    }

    fn fill_sub_covers(&self) {
        for (i, c) in self.sub_covers.iter().enumerate() {
            let Some(h) = c else { continue };
            if let Some(img) = with_covers(|cc| cc.get(h)).flatten() {
                if let Some(mut s) = self.subs.row_data(i) {
                    if !s.has_cover {
                        s.cover = img;
                        s.has_cover = true;
                        self.subs.set_row_data(i, s);
                    }
                }
            }
        }
    }

    /// The rows on screen changed: tell Slint which to build, load their covers, free covers far away.
    pub fn rows_needed(&mut self, first: i32, last: i32) {
        let started = Instant::now();
        crate::scroll::trace(12);
        self.rows_needed_inner(first, last);
        crate::scroll::trace(13);
        ROWS_TIME.with(|r| {
            let (t, n, worst) = r.get();
            let e = started.elapsed().as_secs_f64() * 1000.0;
            r.set((t + e, n + 1, worst.max(e)));
        });
    }

    fn rows_needed_inner(&mut self, first: i32, last: i32) {
        crate::shapes::note_scroll();
        // the scroll benchmark: 2048 = rows never change, 4096 = no covers loaded
        let bench = self.ui().map_or(0, |u| u.global::<crate::Bench>().get_off());
        if bench & 2048 != 0 {
            return;
        }
        self.rows = (first, last);
        // a fixed set of row instances that is recycled: row r always sits in slot r % pool, so when scrolling the slot
        // of the row that left gets the row that came (only its data changes). Creating a row instance cost a slow
        // frame each time one scrolled in; the set only grows (a taller window), slots without a row hold HIDE
        const HIDE: i32 = 1 << 24;
        const ALL: i32 = 1 << 16;
        let len = if last >= first { (last - first + 1) as usize } else { 0 };
        if len > self.visible.row_count() {
            // as many slots as the list can ever show at this window size, made once: growing the set one by one
            // while the page header scrolled away re-made every row (9 frames of 13-17 ms at the start of a scroll);
            // new slots are added at the end, the existing ones stay
            let fit = self.ui().map_or(0, |u| u.get_rows_fit().max(0) as usize);
            let want = len.max(fit);
            for _ in self.visible.row_count()..want {
                self.visible.push(self.slot_data(HIDE));
                self.slot_shown.push(ALL);
            }
        }
        // rows of cards that come in off screen show their cards one per frame (`reveal_step`)
        let (vf, vl, cards) = self.ui().map_or((0, -1, false), |u| (u.get_vis_first(), u.get_vis_last(), u.get_view() == 0));
        let pool = self.visible.row_count();
        if pool > 0 {
            let mut want = vec![HIDE; pool];
            if len > 0 {
                for r in first..=last {
                    want[r as usize % pool] = r;
                }
            }
            for (slot, r) in want.into_iter().enumerate() {
                if self.visible.row_data(slot).is_none_or(|d| d.r != r) {
                    // a new row in this slot: its covers come along (only this row redraws)
                    let off_screen = cards && r != HIDE && (r < vf || r > vl);
                    let shown = if off_screen { 0 } else { ALL };
                    if self.slot_shown.row_data(slot) != Some(shown) {
                        self.slot_shown.set_row_data(slot, shown);
                    }
                    let data = self.slot_data(r);
                    self.visible.set_row_data(slot, data);
                    SETS.with(|c| { let mut v = c.get(); v[0] += 1; c.set(v); });
                }
            }
        }
        self.load_visible();
    }

    /// One more card of a row that came in off screen (once per frame); a row that reached the screen shows all at
    /// once. True while some still wait.
    pub fn reveal_step(&mut self) -> bool {
        const ALL: i32 = 1 << 16;
        let Some(ui) = self.ui() else { return false };
        let (vf, vl) = (ui.get_vis_first(), ui.get_vis_last());
        let cols = ui.get_cols().max(1);
        let mut stepped = false;
        let mut waiting = false;
        for slot in 0..self.slot_shown.row_count() {
            let n = self.slot_shown.row_data(slot).unwrap_or(ALL);
            if n >= cols {
                continue;
            }
            let r = self.visible.row_data(slot).map_or(-1, |d| d.r);
            if r >= vf && r <= vl {
                self.slot_shown.set_row_data(slot, ALL);
            } else if !stepped {
                self.slot_shown.set_row_data(slot, n + 1);
                stepped = true;
                waiting |= n + 1 < cols;
            } else {
                waiting = true;
            }
        }
        waiting
    }

    fn visible_track_rows(&self) -> std::ops::Range<usize> {
        let cols = self.ui().map_or(1, |u| u.get_cols().max(1)) as usize;
        let (first, last) = self.rows;
        if last < first {
            return 0..0;
        }
        // a few rows of margin both ways, so covers are ready before they scroll in
        let a = (first.max(0) as usize).saturating_sub(3) * cols;
        let b = ((last.max(0) as usize) + 4) * cols;
        a.min(self.view_tracks.len())..b.min(self.view_tracks.len())
    }

    /// Benchmark: the id of the first row / card on screen.
    pub fn first_row_id(&self) -> Option<i32> {
        self.model.row_data(0).map(|t| t.id)
    }

    /// Benchmark: how the row slots look (columns the window has, covers per slot of the first slots).
    pub fn slots_debug(&self) -> String {
        let cols = self.ui().map_or(0, |u| u.get_cols());
        let lens: Vec<String> = (0..self.visible.row_count().min(4))
            .filter_map(|i| self.visible.row_data(i))
            .map(|d| format!("r{} {:?} w{:?}", d.r, d.has.iter().map(u8::from).collect::<Vec<_>>(), d.covers.iter().map(|c| c.size().width).collect::<Vec<_>>()))
            .collect();
        format!("cols {cols}, pane {}, slots {}, {lens:?}", self.cur_pane, self.visible.row_count())
    }

    /// Whether a card of a page shows that it plays (see `set_playing`).
    fn card_playing(&self, kind: u8, e: &crate::browse::Entry, t: Option<usize>) -> bool {
        let Some(t) = t else { return false };
        match &self.play_source {
            Some((k, name)) if *k == kind => *name == e.name && e.tracks.contains(&t),
            _ => kind != crate::browse::SMART && e.tracks.contains(&t),
        }
    }

    /// Rounded copies of these covers are ready: only the rows showing them ask again (see `shapes::flush_baked`).
    /// The subfolder / search chips showing these covers ask again for their rounded copies.
    fn rebaked_subs(&self, sources: &HashSet<u64>) {
        for i in 0..self.subs.row_count() {
            if let Some(s) = self.subs.row_data(i) {
                if s.has_cover && crate::shapes::source_id(&s.cover).is_some_and(|id| sources.contains(&id)) {
                    self.subs.set_row_data(i, s);
                }
            }
        }
    }

    pub fn rebaked_rows(&self, sources: &HashSet<u64>) {
        // the hidden pages' slots too (shown again, they would keep the unrounded picture)
        let models = std::iter::once(&self.visible).chain(self.pane_saved.iter().flatten().map(|p| &p.visible));
        for visible in models {
            for slot in 0..visible.row_count() {
                let Some(d) = visible.row_data(slot) else { continue };
                let hit = (0..d.covers.row_count()).any(|c| {
                    d.has.row_data(c).unwrap_or(false) && d.covers.row_data(c).and_then(|i| crate::shapes::source_id(&i)).is_some_and(|s| sources.contains(&s))
                });
                if hit {
                    visible.set_row_data(slot, d);
                }
            }
        }
    }

    /// What a row slot shows: the list row `r` (cards: a row of cards) and the covers ready for it. Covers live here,
    /// in the slot, not in the track list: changing the track list made Slint redraw every row on screen.
    fn slot_data(&self, r: i32) -> RowSlot {
        let cols = self.ui().map_or(1, |u| if u.get_view() == 0 { u.get_cols().max(1) } else { 1 }) as usize;
        let smart = self.mode == Mode::Browse(crate::browse::SMART);
        let mut covers = Vec::with_capacity(cols);
        let mut has = Vec::with_capacity(cols);
        let lib = self.scanner.shared.lib.read().unwrap();
        for c in 0..cols {
            let idx = (r.max(0) as usize) * cols + c;
            let img = (r >= 0 && !smart)
                .then(|| self.view_tracks.get(idx))
                .flatten()
                .and_then(|t| lib.tracks.get(*t))
                .and_then(|t| t.cover.as_ref())
                .and_then(|h| with_covers(|cc| cc.get(h)).flatten());
            has.push(img.is_some());
            covers.push(img.unwrap_or_default());
        }
        RowSlot { r, covers: ModelRc::new(VecModel::from(covers)), has: ModelRc::new(VecModel::from(has)) }
    }

    fn load_visible(&mut self) {
        crate::scroll::trace(14);
        self.load_visible_inner();
        crate::scroll::trace(15);
    }

    fn load_visible_inner(&mut self) {
        if self.ui().is_some_and(|u| u.global::<crate::Bench>().get_off() & 4096 != 0) {
            return;
        }
        let smart = self.mode == Mode::Browse(crate::browse::SMART);
        let range = self.visible_track_rows();
        let lib_arc = self.scanner.shared.clone();
        let lib = lib_arc.lib.read().unwrap();
        // ask for the covers a little ahead (they arrive in the background) and analyse what is about to show
        let mut want_probe = Vec::new();
        for row in range {
            let t = self.view_tracks[row];
            let track = &lib.tracks[t];
            if track.stage < STAGE_PROBED {
                want_probe.push(t);
            }
            if !smart {
                if let Some(h) = &track.cover {
                    with_covers(|c| c.get(h));
                }
            }
        }
        drop(lib);
        // the slots whose covers became ready show them
        for slot in 0..self.visible.row_count() {
            let Some(old) = self.visible.row_data(slot) else { continue };
            let fresh = self.slot_data(old.r);
            // another picture too: a folder's cover image can be replaced
            let same_cover = |c: usize| old.covers.row_data(c).zip(fresh.covers.row_data(c)).is_some_and(|(a, b)| same_image(&a, &b));
            let same = old.has.row_count() == fresh.has.row_count()
                && (0..fresh.has.row_count()).all(|c| old.has.row_data(c) == fresh.has.row_data(c) && same_cover(c));
            if !same {
                self.visible.set_row_data(slot, fresh);
                SETS.with(|c| { let mut v = c.get(); v[0] += 1; c.set(v); });
            }
        }
        let lib = lib_arc.lib.read().unwrap();
        drop(lib);
        if !want_probe.is_empty() {
            self.scanner.prioritize(&want_probe);
        }
    }

    fn cover_arrived(&mut self, hash: &str) {
        if self.mosaic.iter().any(|h| h == hash) {
            self.fill_mosaic();
        }
        if self.sub_covers.iter().any(|h| h.as_deref() == Some(hash)) {
            self.fill_sub_covers();
        }
        self.load_visible();
    }

    // ---------------------------------------------------------------- actions

    pub fn set_view(&mut self, v: i32) {
        if self.cfg.view != v {
            self.fade_in();
        }
        self.cfg.view = v;
        self.cfg.save();
        self.apply_view();
        self.load_visible();
    }

    /// The queue is a list where the order matters: it never shows as cards.
    fn apply_view(&self) {
        let v = match self.mode {
            Mode::Queue if self.cfg.view == 0 => 1,
            // a page of albums / artists / lists is always cards
            Mode::Browse(_) | Mode::ArtistAlbums(_) => 0,
            _ => self.cfg.view,
        };
        if let Some(ui) = self.ui() {
            ui.set_view(v);
        }
        self.sync_pane();
    }

    /// Click: select one row; Ctrl: add or remove it; Shift: the range from the last clicked row.
    pub fn select_row(&mut self, row: usize, ctrl: bool, shift: bool) {
        // on a page of cards a click opens the album / artist / list
        if let Mode::Browse(k) = self.mode {
            if !ctrl && !shift {
                self.open_entry(k, row, true);
            }
            return;
        }
        let old = self.selected.clone();
        self.cursor = Some(row);
        if shift {
            let a = self.anchor.unwrap_or(row);
            let (lo, hi) = (a.min(row), a.max(row));
            if !ctrl {
                self.selected.clear();
            }
            self.selected.extend(lo..=hi);
        } else if ctrl {
            if !self.selected.remove(&row) {
                self.selected.insert(row);
            }
            self.anchor = Some(row);
        } else {
            self.selected.clear();
            self.selected.insert(row);
            self.anchor = Some(row);
        }
        for r in old.symmetric_difference(&self.selected.clone()) {
            if let Some(mut item) = self.model.row_data(*r) {
                item.selected = self.selected.contains(r);
                self.model.set_row_data(*r, item);
            }
        }
    }

    pub fn clear_selection(&mut self) {
        let old = std::mem::take(&mut self.selected);
        self.anchor = None;
        self.cursor = None;
        for r in old {
            if let Some(mut item) = self.model.row_data(r) {
                item.selected = false;
                self.model.set_row_data(r, item);
                        SETS.with(|c| { let mut v = c.get(); v[1] += 1; c.set(v); });
            }
        }
    }

    pub fn select_all(&mut self) {
        let n = self.view_tracks.len();
        if n == 0 {
            return;
        }
        self.anchor = Some(0);
        self.select_row(n - 1, false, true);
    }

    /// The keyboard moves the selection: `delta` rows (Shift extends it). Returns false with nothing selected.
    pub fn move_cursor(&mut self, delta: i64, shift: bool) -> bool {
        let Some(cur) = self.cursor else { return false };
        let n = self.view_tracks.len() as i64;
        let row = (cur as i64 + delta).clamp(0, (n - 1).max(0)) as usize;
        if shift && self.anchor.is_none() {
            self.anchor = Some(cur);
        }
        self.select_row(row, false, shift);
        if let Some(ui) = self.ui() {
            ui.invoke_reveal_row(row as i32);
        }
        true
    }

    /// The selected tracks in view order.
    pub fn selected_tracks(&self) -> Vec<usize> {
        self.selected.iter().filter_map(|r| self.view_tracks.get(*r).copied()).collect()
    }

    pub fn cards_view(&self) -> bool {
        self.ui().is_some_and(|u| u.get_view() == 0)
    }

    pub fn columns(&self) -> usize {
        self.ui().map_or(1, |u| u.get_cols().max(1) as usize)
    }

    pub fn has_selection(&self) -> bool {
        !self.selected.is_empty()
    }

    /// What a track menu acts on: the whole selection when the clicked track is in it, else just that track.
    pub fn menu_tracks(&self, t: usize) -> Vec<usize> {
        let in_sel = self.selected.iter().any(|r| self.view_tracks.get(*r) == Some(&t));
        if in_sel && self.selected.len() > 1 {
            self.selected.iter().filter_map(|r| self.view_tracks.get(*r).copied()).collect()
        } else {
            vec![t]
        }
    }

    pub fn cycle_sort(&mut self) {
        self.set_sort(self.sort.next());
    }

    pub fn set_sort(&mut self, s: Sort) {
        self.sort = s;
        self.cfg.sort = s.key().to_string();
        self.cfg.save();
        let mode = self.mode.clone();
        self.show_mode(mode, false);
    }

    /// The sort dropdown under the "sorted by" label.
    pub fn open_sort_menu(&mut self, x: f32, y: f32) {
        let Some(ui) = self.ui() else { return };
        let ic = ui.global::<crate::Icons>();
        // the Albums / Artists pages: their card orders
        if let Mode::Browse(kind) = self.mode {
            let cur = self.card_sort(kind);
            let items: Vec<MenuItem> = CardSort::of(kind)
                .iter()
                .enumerate()
                .map(|(i, s)| MenuItem {
                    id: format!("csort-{i}").into(),
                    text: s.label().into(),
                    icon: if *s == cur { ic.get_check() } else { Image::default() },
                    danger: false,
                    separator: false,
                })
                .collect();
            self.menu_target = Some(MenuTarget::Sort);
            ui.set_menu_items(ModelRc::new(VecModel::from(items)));
            ui.set_menu_x(x - 250.0);
            ui.set_menu_y(y);
            ui.set_menu_open(true);
            return;
        }
        let items: Vec<MenuItem> = Sort::ALL
            .iter()
            .enumerate()
            .map(|(i, s)| MenuItem {
                id: format!("sort-{i}").into(),
                text: s.label().into(),
                icon: if *s == self.sort { ic.get_check() } else { Image::default() },
                danger: false,
                separator: false,
            })
            .collect();
        self.menu_target = Some(MenuTarget::Sort);
        ui.set_menu_items(ModelRc::new(VecModel::from(items)));
        ui.set_menu_x(x - 250.0);
        ui.set_menu_y(y);
        ui.set_menu_open(true);
    }

    pub fn add_root(&mut self) {
        let Some(dir) = rfd::FileDialog::new().set_title("Choose a music folder").pick_folder() else { return };
        if self.cfg.roots.iter().any(|r| dir.starts_with(r)) {
            self.toast("That folder is already in the library");
            return;
        }
        // a parent of existing roots replaces them
        self.cfg.roots.retain(|r| !r.starts_with(&dir));
        self.cfg.roots.push(dir.clone());
        self.cfg.last_folder = Some(dir.clone());
        self.cfg.save();
        self.enter(Mode::Folder(dir));
        if let Some(ui) = self.ui() {
            ui.set_has_library(true);
        }
        self.scanner.rescan(self.cfg.roots.clone());
    }

    pub fn remove_root(&mut self, path: &Path) {
        self.cfg.roots.retain(|r| r != path);
        self.cfg.pinned.retain(|p| !p.starts_with(path));
        self.cfg.save();
        if let Some(ui) = self.ui() {
            ui.set_has_library(!self.cfg.roots.is_empty());
        }
        self.scanner.rescan(self.cfg.roots.clone());
    }

    pub fn toggle_pin(&mut self, path: &Path) {
        if self.cfg.pinned.iter().any(|p| p == path) {
            self.cfg.pinned.retain(|p| p != path);
        } else {
            self.cfg.pinned.push(path.to_path_buf());
        }
        self.cfg.save();
        self.rebuild_tree();
        self.update_hero();
    }

    pub fn toast(&self, text: &str) {
        let Some(ui) = self.ui() else { return };
        ui.set_toast(text.into());
        let weak = self.ui.clone();
        self.toast_timer.start(slint::TimerMode::SingleShot, Duration::from_millis(2600), move || {
            if let Some(ui) = weak.upgrade() {
                ui.set_toast("".into());
            }
        });
    }

    /// Track indices of the current folder including subfolders (for "Play all").
    pub fn folder_all(&self) -> Vec<usize> {
        if let Mode::Browse(_) = self.mode {
            return self.browse.iter().flat_map(|e| e.tracks.iter().copied()).collect();
        }
        if let (Mode::ArtistAlbums(_), Some((list, i))) = (&self.mode, &self.artists_ctx) {
            return list.get(*i).map(|e| e.tracks.clone()).unwrap_or_default();
        }
        let Mode::Folder(p) = &self.mode else { return self.view_tracks.clone() };
        let lib = self.scanner.shared.lib.read().unwrap();
        let Some(&f) = lib.folder_by_path.get(p) else { return Vec::new() };
        let mut all = Vec::new();
        lib.folder_tracks_recursive(f, &mut all);
        if self.cfg.quality.active() {
            all.retain(|t| self.cfg.quality.passes(&lib.tracks[*t]));
        }
        all
    }

    /// A folder in or out of search, albums, artists, smart lists and unboxed parents.
    pub fn toggle_excluded(&mut self, path: &Path) {
        let hide = !self.cfg.excluded.iter().any(|p| p == path);
        if hide {
            // one entry per branch: a hidden parent covers its subfolders
            self.cfg.excluded.retain(|p| !p.starts_with(path));
            self.cfg.excluded.push(path.to_path_buf());
        } else {
            self.cfg.excluded.retain(|p| p != path);
        }
        self.cfg.save();
        crate::browse::set_excluded(self.cfg.excluded.clone());
        let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        self.toast(&if hide { format!("\u{201c}{name}\u{201d} is hidden from search and lists") } else { format!("\u{201c}{name}\u{201d} shows in search and lists again") });
        let mode = self.mode.clone();
        self.restoring = true;
        self.show_mode(mode, false);
        self.restoring = false;
        self.rebuild_tree();
    }

    /// The quality filter box: its chips and state.
    pub fn show_quality(&self) {
        let Some(ui) = self.ui() else { return };
        let q = &self.cfg.quality;
        // the formats the library has, most common first
        let mut counts: HashMap<String, usize> = HashMap::new();
        {
            let lib = self.scanner.shared.lib.read().unwrap();
            for t in &lib.tracks {
                if !t.codec.is_empty() {
                    *counts.entry(t.codec.clone()).or_default() += 1;
                }
            }
        }
        let mut formats: Vec<(String, usize)> = counts.into_iter().collect();
        formats.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        formats.truncate(8);
        for f in &q.formats {
            if !formats.iter().any(|(x, _)| x == f) {
                formats.push((f.clone(), 0));
            }
        }
        let chips: Vec<crate::QfChip> = formats.iter().map(|(f, _)| crate::QfChip { label: f.into(), on: q.formats.contains(f) }).collect();
        self.qf_formats.replace(formats.into_iter().map(|(f, _)| f).collect());
        ui.set_qf_formats(ModelRc::new(VecModel::from(chips)));
        ui.set_qf_on(q.on);
        ui.set_qf_active(q.active());
        ui.set_qf_lossless(q.lossless_only);
        ui.set_qf_bits(QF_BITS.iter().position(|b| *b == q.min_bits).unwrap_or(0) as i32);
        ui.set_qf_rate(QF_RATES.iter().position(|r| *r == q.min_rate).unwrap_or(0) as i32);
        ui.set_qf_summary(q.summary().into());
    }

    /// A change in the box: saved, and the view shows what passes now.
    pub fn quality_changed(&mut self) {
        self.cfg.save();
        self.show_quality();
        let mode = self.mode.clone();
        self.restoring = true;
        self.show_mode(mode, false);
        self.restoring = false;
    }

    /// Marks the playing track in the visible model.
    pub fn set_playing(&mut self, t: Option<usize>) {
        let old = std::mem::replace(&mut self.playing, t);
        if old == t {
            return;
        }
        self.made_playing = t;
        // a page of cards: the card it plays from (a track is in a dozen smart lists at once, so only the one it was
        // started from); on the albums / artists pages also the track's own album or artist
        if let Mode::Browse(kind) = self.mode {
            for (r, e) in self.browse.iter().enumerate() {
                let on = self.card_playing(kind, e, t);
                if let Some(mut item) = self.model.row_data(r) {
                    if item.playing != on {
                        item.playing = on;
                        self.model.set_row_data(r, item);
                        SETS.with(|c| { let mut v = c.get(); v[1] += 1; c.set(v); });
                    }
                }
            }
        } else {
            for i in [old, t].into_iter().flatten() {
                if let Some(&r) = self.row_of.get(&i) {
                    if let Some(mut item) = self.model.row_data(r) {
                        item.playing = Some(i) == t;
                        self.model.set_row_data(r, item);
                        SETS.with(|c| { let mut v = c.get(); v[1] += 1; c.set(v); });
                    }
                }
            }
        }
        // the folder tree and the subfolder tiles show where it plays
        let dir = {
            let lib = self.scanner.shared.lib.read().unwrap();
            t.and_then(|t| lib.tracks.get(t)).and_then(|t| Path::new(&t.path).parent().map(Path::to_path_buf))
        };
        if !matches!(self.mode, Mode::Search(_)) {
            let lib = self.scanner.shared.lib.read().unwrap();
            for r in 0..self.subs.row_count() {
                if let Some(mut s) = self.subs.row_data(r) {
                    let on = dir.as_ref().is_some_and(|d| lib.folders.get(s.folder as usize).is_some_and(|f| d.starts_with(&f.path)));
                    if s.playing != on {
                        s.playing = on;
                        self.subs.set_row_data(r, s);
                    }
                }
            }
        }
        self.rebuild_tree();
    }

    pub fn open_menu(&mut self, target: MenuTarget, x: f32, y: f32) {
        let Some(ui) = self.ui() else { return };
        let item = |id: &str, text: &str, icon: Image, danger: bool| MenuItem { id: id.into(), text: text.into(), icon, danger, separator: false };
        let sep = || MenuItem { id: "".into(), text: "".into(), icon: Image::default(), danger: false, separator: true };
        let ic = ui.global::<crate::Icons>();
        if matches!(target, MenuTarget::Track(_)) && matches!(self.mode, Mode::Browse(_)) {
            return;
        }
        let items = match &target {
            MenuTarget::Track(t) => {
                let n = self.menu_tracks(*t).len();
                let many = n > 1;
                let mut v = vec![
                item("play", &if many { format!("Play {n} tracks") } else { "Play".into() }, ic.get_play(), false),
                item("play-next", "Play next", ic.get_list_ordered(), false),
                item("queue", "Add to queue", ic.get_list_plus(), false),
                item("playlist", "Add to playlist", ic.get_list_music(), false),
                ];
                {
                    let lib = self.scanner.shared.lib.read().unwrap();
                    let all_loved = self.menu_tracks(*t).iter().all(|x| lib.tracks.get(*x).is_some_and(|tr| crate::stats::loved(&tr.path)));
                    v.push(if all_loved {
                        item("unlove", "Remove from Liked songs", ic.get_heart_fill(), false)
                    } else {
                        item("love", "Add to Liked songs", ic.get_heart(), false)
                    });
                }
                v.push(sep());
                if !many {
                    v.push(item("radio", "Start radio", ic.get_radio_tower(), false));
                    v.push(item("go-album", "Go to album", ic.get_album(), false));
                    v.push(item("go-artist", "Go to artist", ic.get_user_round(), false));
                    v.push(sep());
                    v.push(item("props", "Properties and tags", ic.get_info(), false));
                    v.push(item("reveal", "Show in folder", ic.get_external_link(), false));
                    v.push(item("rename", "Rename file", ic.get_pencil(), false));
                }
                if many {
                    v.push(item("props-many", &format!("Edit tags of {n} tracks"), ic.get_pencil(), false));
                }
                v.push(item("move", if many { "Move files to folder" } else { "Move to folder" }, ic.get_folder_input(), false));
                if !many {
                    v.push(item("copy-path", "Copy path", ic.get_copy(), false));
                }
                if matches!(self.mode, Mode::Playlist(_)) {
                    v.push(item("pl-remove", "Remove from this playlist", ic.get_x(), false));
                }
                v.push(sep());
                v.push(item("delete", &format!("Move {}to {}", if many { "files " } else { "" }, crate::sys::BIN), ic.get_trash_2(), true));
                v
            }
            MenuTarget::Folder(f) => {
                let path = self.folder_path(*f as i32).unwrap_or_default();
                let is_root = self.cfg.roots.contains(&path);
                let pinned = self.cfg.pinned.contains(&path);
                let mut v = vec![
                    item("f-play", "Play all", ic.get_play(), false),
                    item("f-shuffle", "Shuffle", ic.get_shuffle(), false),
                    item("f-queue", "Add to queue", ic.get_list_plus(), false),
                    sep(),
                    item("f-pin", if pinned { "Unpin" } else { "Pin" }, if pinned { ic.get_pin_off() } else { ic.get_pin() }, false),
                    if self.cfg.excluded.contains(&path) {
                        item("f-exclude", "Show in search and lists", ic.get_eye(), false)
                    } else {
                        item("f-exclude", "Hide from search and lists", ic.get_eye_off(), false)
                    },
                    item("f-reveal", crate::sys::SHOW_FOLDER, ic.get_external_link(), false),
                    item("f-rescan", "Rescan library", ic.get_refresh_cw(), false),
                ];
                if is_root {
                    v.push(sep());
                    v.push(item("f-remove", "Remove from library", ic.get_x(), true));
                }
                v
            }
            MenuTarget::Sort => return self.open_sort_menu(x, y),
            MenuTarget::Sleep => {
                let (stop_after, sleeping) = crate::player::get().map_or((false, false), |p| {
                    let p = p.borrow();
                    (p.stop_after, ui.get_sleep_label() != "" && !p.stop_after)
                });
                let mut v = vec![item("sl-after", if stop_after { "Keep playing after this track" } else { "Stop after this track" }, ic.get_square(), false), sep()];
                for m in [15, 30, 45, 60, 90] {
                    v.push(item(&format!("sl-{m}"), &format!("Pause in {m} minutes"), ic.get_clock(), false));
                }
                if sleeping {
                    v.push(sep());
                    v.push(item("sl-off", "Turn the sleep timer off", ic.get_x(), false));
                }
                v
            }
            MenuTarget::AddToPlaylist(t) => {
                let t = t.clone();
                return self.open_playlist_menu(t);
            }
        };
        self.menu_target = Some(target);
        ui.set_menu_items(ModelRc::new(VecModel::from(items)));
        ui.set_menu_x(x);
        ui.set_menu_y(y);
        ui.set_menu_open(true);
    }
}

fn sort_tracks(lib: &Library, v: &mut [usize], sort: Sort) {
    let t = &lib.tracks;
    match sort {
        Sort::Name => {} // folder lists are already by file name
        // by the whole path, so unboxed subfolders stay together
        Sort::Natural => v.sort_by(|a, b| crate::library::natural_cmp(&t[*a].path, &t[*b].path)),
        Sort::Quality => v.sort_by(|a, b| t[*b].quality_key().cmp(&t[*a].quality_key())),
        Sort::Title => v.sort_by_cached_key(|i| t[*i].display_title().to_lowercase()),
        Sort::Duration => v.sort_by(|a, b| t[*b].duration.unwrap_or(0.0).total_cmp(&t[*a].duration.unwrap_or(0.0))),
        Sort::Bpm => v.sort_by(|a, b| t[*b].bpm.unwrap_or(0.0).total_cmp(&t[*a].bpm.unwrap_or(0.0))),
        Sort::Loudness => v.sort_by(|a, b| t[*b].lufs.unwrap_or(-99.0).total_cmp(&t[*a].lufs.unwrap_or(-99.0))),
        Sort::Artist => v.sort_by_cached_key(|i| (t[*i].display_artist().to_lowercase(), t[*i].album.clone().unwrap_or_default().to_lowercase(), t[*i].disc_no.unwrap_or(1), t[*i].track_no.unwrap_or(u32::MAX))),
        Sort::Album => v.sort_by_cached_key(|i| (t[*i].album.clone().unwrap_or_default().to_lowercase(), t[*i].disc_no.unwrap_or(1), t[*i].track_no.unwrap_or(u32::MAX))),
        Sort::Year => v.sort_by_cached_key(|i| std::cmp::Reverse(t[*i].year.clone().unwrap_or_default())),
        Sort::Genre => v.sort_by_cached_key(|i| (t[*i].display_genre().is_none(), t[*i].display_genre().unwrap_or_default().to_lowercase())),
        Sort::Energy => v.sort_by(|a, b| crate::browse::energy(&t[*b]).unwrap_or(-1.0).total_cmp(&crate::browse::energy(&t[*a]).unwrap_or(-1.0))),
        Sort::Plays => {
            let stats = crate::stats::all();
            v.sort_by_cached_key(|i| std::cmp::Reverse(stats.get(&t[*i].path).map_or(0, |s| s.plays)));
        }
        Sort::Added => v.sort_by_key(|i| std::cmp::Reverse(t[*i].mtime)),
        Sort::Random => {
            // a new order each time it is picked
            let seed = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(7, |d| d.as_nanos() as u64);
            let mut x = seed | 1;
            for k in (1..v.len()).rev() {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                v.swap(k, (x % (k as u64 + 1)) as usize);
            }
        }
    }
}

fn hsl(h: f64, s: f64, l: f64, alpha: u8) -> slint::Color {
    let c = (1.0 - (2.0 * l - 1.0).abs()) * s;
    let hp = h / 60.0;
    let x = c * (1.0 - (hp % 2.0 - 1.0).abs());
    let (r, g, b) = match hp as u32 {
        0 => (c, x, 0.0),
        1 => (x, c, 0.0),
        2 => (0.0, c, x),
        3 => (0.0, x, c),
        4 => (x, 0.0, c),
        _ => (c, 0.0, x),
    };
    let m = l - c / 2.0;
    let u = |v: f64| ((v + m) * 255.0).round().clamp(0.0, 255.0) as u8;
    slint::Color::from_argb_u8(alpha, u(r), u(g), u(b))
}

fn is_cjk(c: char) -> bool {
    matches!(c as u32, 0x3040..=0x30ff | 0x3400..=0x4dbf | 0x4e00..=0x9fff | 0xac00..=0xd7af | 0xf900..=0xfaff)
}

/// The placeholder cover of a title: its colour (a hash of the title) and its first letters (CJK characters first,
/// they say more than a Latin prefix like "Bgm-").
pub fn art_for(title: &str) -> Art {
    let mut h: u32 = 0x811c_9dc5;
    for c in title.chars() {
        h ^= c as u32;
        h = h.wrapping_mul(0x0100_0193);
    }
    // 24 hues: enough variety, and the painted backgrounds stay few (src/shapes.rs caches them)
    let hue = ((h % 24) * 15) as f64;
    let cjk: String = title.chars().filter(|c| is_cjk(*c)).take(2).collect();
    let initials = if !cjk.is_empty() {
        cjk
    } else {
        title.chars().filter(|c| c.is_alphanumeric()).take(2).collect::<String>().to_uppercase()
    };
    Art { tint: hsl(hue, 0.28, 0.15, 255), glow: hsl(hue, 0.70, 0.45, 140), initials: initials.into(), caption: title.into() }
}

/// An album card's badges from all its tracks: the format (or "FLAC + MP3", "Mixed formats"), the bit depth and
/// sample rate as ranges, each coloured by its worst track (a mixed album should not look better than it is), and
/// the album's loudness. No bitrate: an average over a whole album says little.
fn album_badges(lib: &Library, tracks: &[usize], it: &mut TrackItem) {
    let ts: Vec<&Track> = tracks.iter().filter_map(|t| lib.tracks.get(*t)).collect();
    if ts.is_empty() {
        return;
    }
    let all: Vec<crate::library::Badges> = ts.iter().map(|t| t.badges()).collect();
    let mut codecs: Vec<String> = Vec::new();
    for b in &all {
        if !b.codec.0.is_empty() && !codecs.contains(&b.codec.0) {
            codecs.push(b.codec.0.clone());
        }
    }
    let worst = |f: &dyn Fn(&crate::library::Badges) -> u8| all.iter().map(f).filter(|t| *t > 0).min().unwrap_or(0) as i32;
    it.codec = match codecs.len() {
        0 => SharedString::default(),
        1 => codecs[0].clone().into(),
        2 => format!("{} + {}", codecs[0], codecs[1]).into(),
        _ => "Mixed formats".into(),
    };
    it.codec_t = worst(&|b| b.codec.1);
    let range = |v: Vec<u32>, f: &dyn Fn(u32) -> String| -> String {
        let (Some(lo), Some(hi)) = (v.iter().min(), v.iter().max()) else { return String::new() };
        if lo == hi {
            f(*lo)
        } else {
            format!("{}\u{2013}{}", f(*lo).split(' ').next().unwrap_or(""), f(*hi))
        }
    };
    let bits: Vec<u32> = ts.iter().filter(|t| t.lossless).filter_map(|t| t.bits.map(u32::from)).collect();
    it.bits = range(bits, &|b| format!("{b} bit")).into();
    it.bits_t = worst(&|b| b.bits.1);
    let rates: Vec<u32> = ts.iter().filter_map(|t| t.rate).collect();
    it.rate = range(rates, &crate::library::fmt_rate).into();
    it.rate_t = worst(&|b| b.rate.1);
    it.kbps = SharedString::default();
    it.kbps_t = 0;
    let lufs = crate::browse::lufs_of(lib, tracks);
    it.lufs = lufs.map(|l| format!("{}{:.1} LUFS", if l < 0.0 { "\u{2212}" } else { "" }, l.abs())).unwrap_or_default().into();
    it.lufs_n = lufs.map(|l| format!("{}{:.1}", if l < 0.0 { "\u{2212}" } else { "" }, l.abs())).unwrap_or_default().into();
}

/// "1 track", "2 166 tracks".
pub fn tracks_n(n: usize) -> String {
    if n == 1 {
        "1 track".into()
    } else {
        format!("{} tracks", group(n as u64))
    }
}

pub fn make_item(lib: &Library, i: usize, num: usize, playing: bool, show_folder: bool) -> TrackItem {
    let t: &Track = &lib.tracks[i];
    let b = t.badges();
    TrackItem {
        id: i as i32,
        title: t.display_title().into(),
        artist: t.display_artist().into(),
        genre: t.display_genre().unwrap_or_default().into(),
        folder: if show_folder { lib.folder_label(i).into() } else { SharedString::default() },
        cover: Image::default(),
        has_cover: false,
        art: art_for(&t.display_title()),
        playing,
        selected: false,
        codec: b.codec.0.into(),
        codec_t: b.codec.1 as i32,
        bits: b.bits.0.into(),
        bits_t: b.bits.1 as i32,
        rate: b.rate.0.into(),
        rate_t: b.rate.1 as i32,
        kbps: b.kbps.0.into(),
        kbps_t: b.kbps.1 as i32,
        size: b.size.into(),
        ch: b.channels.into(),
        dur: b.duration.into(),
        lufs: b.lufs.into(),
        bpm: b.bpm.into(),
        lufs_n: t.lufs.map(|l| format!("{}{:.1}", if l < 0.0 { "\u{2212}" } else { "" }, l.abs())).unwrap_or_default().into(),
        bpm_n: t.bpm.map(|b| format!("{}", b.round() as i64)).unwrap_or_default().into(),
        num: num as i32,
        analyzing: t.stage < STAGE_ANALYZED,
    }
}

fn wire(ui: &MainWindow, app: &Rc<RefCell<App>>) {
    let a = Rc::downgrade(app);
    macro_rules! with {
        ($a:expr, |$s:ident| $body:expr) => {{
            let a = $a.clone();
            move || {
                if let Some(app) = a.upgrade() {
                    let mut $s = app.borrow_mut();
                    $body;
                }
            }
        }};
    }
    ui.on_add_root(with!(a, |s| s.add_root()));
    {
        let a = a.clone();
        ui.on_tree_click(move |f| {
            if let Some(app) = a.upgrade() {
                let mut s = app.borrow_mut();
                if let Some(p) = s.folder_path(f) {
                    if let Some(ui) = s.ui() {
                        ui.set_query("".into());
                    }
                    s.show_folder(&p, true);
                }
            }
        });
    }
    {
        let a = a.clone();
        ui.on_pinned_click(move |f| {
            if let Some(app) = a.upgrade() {
                let mut s = app.borrow_mut();
                if let Some(p) = s.folder_path(f) {
                    if let Some(ui) = s.ui() {
                        ui.set_query("".into());
                    }
                    s.show_folder(&p, true);
                }
            }
        });
    }
    {
        let a = a.clone();
        ui.on_qf_toggle(|| {
            if let Some(app) = crate::ui::app() {
                let mut a = app.borrow_mut();
                a.cfg.quality.on = !a.cfg.quality.on;
                a.quality_changed();
            }
        });
        ui.on_qf_format(|i| {
            if let Some(app) = crate::ui::app() {
                let mut a = app.borrow_mut();
                let Some(f) = a.qf_formats.borrow().get(i as usize).cloned() else { return };
                let q = &mut a.cfg.quality;
                if let Some(k) = q.formats.iter().position(|x| *x == f) {
                    q.formats.remove(k);
                } else {
                    q.formats.push(f);
                }
                // picking something turns the filter on
                q.on = true;
                a.quality_changed();
            }
        });
        ui.on_qf_lossless_toggle(|| {
            if let Some(app) = crate::ui::app() {
                let mut a = app.borrow_mut();
                a.cfg.quality.lossless_only = !a.cfg.quality.lossless_only;
                a.cfg.quality.on = true;
                a.quality_changed();
            }
        });
        ui.on_qf_set_bits(|i| {
            if let Some(app) = crate::ui::app() {
                let mut a = app.borrow_mut();
                a.cfg.quality.min_bits = QF_BITS.get(i as usize).copied().unwrap_or(0);
                a.cfg.quality.on = true;
                a.quality_changed();
            }
        });
        ui.on_qf_set_rate(|i| {
            if let Some(app) = crate::ui::app() {
                let mut a = app.borrow_mut();
                a.cfg.quality.min_rate = QF_RATES.get(i as usize).copied().unwrap_or(0);
                a.cfg.quality.on = true;
                a.quality_changed();
            }
        });
        ui.on_qf_refresh(|| {
            if let Some(app) = crate::ui::app() {
                app.borrow().show_quality();
            }
        });
        ui.on_qf_reset(|| {
            if let Some(app) = crate::ui::app() {
                let mut a = app.borrow_mut();
                a.cfg.quality = crate::config::QualityFilter::default();
                a.quality_changed();
            }
        });
        ui.on_card_open(move |id| {
            let Some(app) = crate::ui::app() else { return false };
            let mut s = app.borrow_mut();
            // on the albums / artists / lists pages a card is an entry
            if let Mode::Browse(kind) = s.mode {
                s.open_entry(kind, id as usize, true);
                return true;
            }
            // an artist's albums: a card is its album
            if let Mode::ArtistAlbums(_) = s.mode {
                s.open_entry(crate::browse::ALBUMS, id as usize, true);
                return true;
            }
            s.go_album(id as usize)
        });
        ui.on_wrapped_set(|k| {
            if let Some(app) = crate::ui::app() {
                app.borrow_mut().wrapped_set(k);
            }
        });
        ui.on_artist_tab_set(|tab| {
            if let Some(app) = crate::ui::app() {
                app.borrow_mut().artist_tab(tab);
            }
        });
        ui.on_artist_open(move |id| {
            let Some(app) = crate::ui::app() else { return false };
            if matches!(app.borrow().mode, Mode::Browse(_)) {
                return false;
            }
            let went = app.borrow_mut().go_artist(id as usize);
            went
        });
        ui.on_np_album(|| {
            let Some(t) = crate::player::get().and_then(|p| p.borrow().current) else { return };
            if let Some(app) = crate::ui::app() {
                app.borrow_mut().go_album(t);
            }
        });
        ui.on_np_artist(|| {
            let Some(t) = crate::player::get().and_then(|p| p.borrow().current) else { return };
            if let Some(app) = crate::ui::app() {
                app.borrow_mut().go_artist(t);
            }
        });
        ui.on_open_sub(move |f| {
            if let Some(app) = a.upgrade() {
                // a search chip: an artist, album, folder or lyric line (Wrapped's chips too)
                if matches!(app.borrow().mode, Mode::Search(_) | Mode::Wrapped(_) | Mode::Home) {
                    let lyric = app.borrow_mut().open_target(f as usize);
                    if let Some((t, at)) = lyric {
                        crate::player::play_one_at(t, at);
                    }
                    return;
                }
                let mut s = app.borrow_mut();
                if let Some(p) = s.folder_path(f) {
                    // open the parent in the tree too
                    if let Some(parent) = p.parent() {
                        s.expanded.insert(parent.to_path_buf());
                    }
                    s.show_folder(&p, true);
                }
            }
        });
    }
    {
        let a = a.clone();
        ui.on_tree_toggle(move |f| {
            if let Some(app) = a.upgrade() {
                app.borrow_mut().toggle_folder(f);
            }
        });
    }
    {
        let a = a.clone();
        ui.on_crumb_click(move |i| {
            if let Some(app) = a.upgrade() {
                let mut s = app.borrow_mut();
                // an opened album / artist / list: its crumb goes back to the page of cards
                if let Mode::Entry(k, _) = s.mode {
                    s.show_browse(k, true);
                    return;
                }
                let Mode::Folder(p) = s.mode.clone() else { return };
                // crumbs go root .. this folder: climb (len - 1 - i) levels (the last one is here)
                let n = s.ui().map_or(0, |u| u.get_crumbs().row_count()) as i32;
                if i >= n - 1 {
                    return;
                }
                let mut target = p;
                for _ in 0..(n - 1 - i) {
                    if let Some(parent) = target.parent() {
                        target = parent.to_path_buf();
                    }
                }
                s.show_folder(&target, true);
            }
        });
    }
    {
        let a = a.clone();
        ui.on_search(move |q| {
            if let Some(app) = a.upgrade() {
                app.borrow_mut().show_search(&q, false);
            }
        });
    }
    {
        let a = a.clone();
        ui.on_set_view(move |v| {
            if let Some(app) = a.upgrade() {
                app.borrow_mut().set_view(v);
            }
        });
    }
    ui.on_cycle_sort(with!(a, |s| s.cycle_sort()));
    ui.on_toggle_bg_vis(crate::visual::toggle_bg);
    {
        let a = a.clone();
        ui.on_nav(move |n| {
            let Some(app) = a.upgrade() else { return };
            match n {
                2 => app.borrow_mut().show_queue(true),
                7 => app.borrow_mut().show_home(true),
                6 => {
                    let p = app.borrow().cfg.wrapped.min(2);
                    app.borrow_mut().show_wrapped(p, true);
                }
                3..=5 => app.borrow_mut().show_browse((n - 3) as u8, true),
                _ => {
                    let back = {
                        let s = app.borrow();
                        s.cfg.last_folder.clone().or_else(|| s.cfg.roots.first().cloned()).unwrap_or_default()
                    };
                    if let Some(ui) = app.borrow().ui() {
                        ui.set_query("".into());
                    }
                    app.borrow_mut().show_folder(&back, true);
                }
            }
        });
    }
    {
        let a = a.clone();
        ui.on_playlist_click(move |i| {
            if let Some(app) = a.upgrade() {
                app.borrow_mut().show_playlist(i as usize, true);
            }
        });
    }
    {
        let a = a.clone();
        let weak_import = a.clone();
        ui.on_import_playlist(move || {
            let Some(app) = weak_import.upgrade() else { return };
            let Some(files) = rfd::FileDialog::new()
                .set_title("Import playlists")
                .add_filter("Playlists (Spotify CSV from Exportify, M3U)", &["csv", "m3u8", "m3u"])
                .pick_files()
            else {
                return;
            };
            app.borrow_mut().import_playlists(&files);
        });
        ui.on_new_playlist(move || {
            let weak = a.clone();
            crate::dialogs::prompt("New playlist", "Name", "", "Create", false, move |name| {
                let Some(app) = weak.upgrade() else { return };
                let created = crate::playlists::create(name.trim());
                match created {
                    Ok(pl) => {
                        app.borrow_mut().playlists.push(pl);
                        let i = app.borrow().playlists.len() - 1;
                        app.borrow_mut().show_playlist(i, true);
                    }
                    Err(e) => app.borrow().toast(&format!("Could not create it: {e}")),
                }
            });
        });
    }
    {
        let a = a.clone();
        ui.on_hero_action(move |id| {
            let Some(app) = a.upgrade() else { return };
            let mode = app.borrow().mode.clone();
            match (id.as_str(), mode) {
                ("clear", _) => {
                    if let Some(pb) = crate::player::get() {
                        pb.borrow_mut().clear_upcoming();
                    }
                    app.borrow_mut().show_queue(false);
                }
                ("save-queue", _) => {
                    let paths = crate::player::get().map(|p| p.borrow().order_paths()).unwrap_or_default();
                    if paths.is_empty() {
                        app.borrow().toast("The queue is empty");
                        return;
                    }
                    let tz = crate::history::tz_minutes() as i64 * 60;
                    let (y, mo, d, h, mi) = crate::history::civil(crate::stats::now_secs() as i64 + tz);
                    let suggested = format!("Queue {d}. {mo}. {y} {h}:{mi:02}");
                    let weak = Rc::downgrade(&app);
                    crate::dialogs::prompt("Save the queue as a playlist", "Name", &suggested, "Save", false, move |name| {
                        let Some(app) = weak.upgrade() else { return };
                        let entries = {
                            let a = app.borrow();
                            let lib = a.scanner.shared.lib.read().unwrap();
                            let tracks: Vec<usize> = paths.iter().filter_map(|p| lib.by_path.get(p).copied()).collect();
                            drop(lib);
                            a.playlist_entries(&tracks)
                        };
                        match crate::playlists::create_with(name.trim(), entries) {
                            Ok(pl) => {
                                let msg = format!("Saved as \u{201c}{}\u{201d}", pl.name);
                                app.borrow_mut().playlists.push(pl);
                                app.borrow().rebuild_playlists();
                                app.borrow().toast(&msg);
                            }
                            Err(e) => app.borrow().toast(&format!("Could not save it: {e}")),
                        }
                    });
                }
                ("export", Mode::Playlist(i)) => {
                    let Some(pl) = app.borrow().playlists.get(i).cloned() else { return };
                    let Some(to) = rfd::FileDialog::new()
                        .set_title("Export the playlist")
                        .set_file_name(format!("{}.m3u8", pl.name))
                        .add_filter("Playlist (M3U8)", &["m3u8", "m3u"])
                        .save_file()
                    else {
                        return;
                    };
                    match crate::playlists::export(&pl, &to) {
                        Ok(()) => app.borrow().toast("Playlist exported"),
                        Err(e) => app.borrow().toast(&format!("Could not export it: {e}")),
                    }
                }
                ("missing", Mode::Playlist(i)) => app.borrow().show_missing(i),
                ("reshuffle", _) => {
                    if let Some(pb) = crate::player::get() {
                        pb.borrow_mut().reshuffle_upcoming();
                    }
                    app.borrow_mut().show_queue(false);
                }
                ("rename", Mode::Playlist(i)) => {
                    let old = app.borrow().playlists.get(i).map(|p| p.name.clone()).unwrap_or_default();
                    let weak = Rc::downgrade(&app);
                    crate::dialogs::prompt("Rename playlist", "New name", &old, "Rename", false, move |name| {
                        let Some(app) = weak.upgrade() else { return };
                        let mut s = app.borrow_mut();
                        let Some(pl) = s.playlists.get_mut(i) else { return };
                        let file = crate::playlists::file_for(name.trim());
                        if std::fs::rename(&pl.file, &file).is_ok() {
                            pl.file = file;
                            pl.name = name.trim().to_string();
                        }
                        s.show_playlist(i, false);
                    });
                }
                ("delete", Mode::Playlist(i)) => {
                    let name = app.borrow().playlists.get(i).map(|p| p.name.clone()).unwrap_or_default();
                    let weak = Rc::downgrade(&app);
                    crate::dialogs::confirm("Delete playlist?", &format!("\u{201c}{name}\u{201d} goes away. The music files stay where they are."), "Delete playlist", true, move || {
                        let Some(app) = weak.upgrade() else { return };
                        let file = app.borrow().playlists.get(i).map(|p| p.file.clone());
                        if let Some(f) = file {
                            let _ = std::fs::remove_file(f);
                        }
                        app.borrow_mut().playlists.remove(i);
                        let back = app.borrow().cfg.last_folder.clone().unwrap_or_default();
                        app.borrow_mut().show_folder(&back, true);
                        app.borrow().rebuild_playlists();
                    });
                }
                _ => {}
            }
        });
    }
    {
        let a = a.clone();
        ui.on_sort_menu(move |x, y| {
            if let Some(app) = a.upgrade() {
                app.borrow_mut().open_sort_menu(x, y);
            }
        });
    }
    {
        let a = a.clone();
        ui.on_rows_needed(move |f, l| {
            if let Some(app) = a.upgrade() {
                app.borrow_mut().rows_needed(f, l);
            }
        });
    }
    {
        let a = a.clone();
        ui.on_toggle_pin(move || {
            if let Some(app) = a.upgrade() {
                let mut s = app.borrow_mut();
                if let Mode::Folder(p) = s.mode.clone() {
                    s.toggle_pin(&p);
                }
            }
        });
    }
    {
        let a = a.clone();
        ui.on_toggle_scan_pause(move || {
            if let Some(app) = a.upgrade() {
                let s = app.borrow();
                let p = !s.scanner.shared.paused.load(Ordering::Acquire);
                s.scanner.set_paused(p);
                s.update_scan_card();
            }
        });
    }
    {
        let a = a.clone();
        ui.on_tree_menu(move |f, x, y| {
            if let Some(app) = a.upgrade() {
                app.borrow_mut().open_menu(MenuTarget::Folder(f as usize), x, y);
            }
        });
    }
    {
        let a = a.clone();
        ui.on_track_menu(move |t, x, y| {
            if let Some(app) = a.upgrade() {
                app.borrow_mut().open_menu(MenuTarget::Track(t as usize), x, y);
            }
        });
    }
    {
        let a = a.clone();
        ui.on_toggle_flatten(move || {
            let Some(app) = a.upgrade() else { return };
            let mut s = app.borrow_mut();
            s.cfg.flatten = !s.cfg.flatten;
            s.cfg.save();
            if let Mode::Folder(p) = s.mode.clone() {
                s.show_folder(&p, false);
            }
        });
    }
    {
        let a = a.clone();
        // above the clock button, at the bar's right end (the position comes from the window's own size)
        ui.on_sleep_menu(move |x, y| {
            if let Some(app) = a.upgrade() {
                app.borrow_mut().open_menu(MenuTarget::Sleep, x, y);
            }
        });
    }
    {
        let a = a.clone();
        ui.on_select_row(move |row, ctrl, shift| {
            if let Some(app) = a.upgrade() {
                app.borrow_mut().select_row(row.max(0) as usize, ctrl, shift);
            }
        });
    }
    {
        let a = a.clone();
        ui.on_queue_remove(move |row| {
            let Some(app) = a.upgrade() else { return };
            let at = app.borrow().queue_pos(row.max(0) as usize);
            if let Some(pb) = crate::player::get() {
                pb.borrow_mut().remove_at(at);
            }
            app.borrow_mut().show_queue(false);
        });
    }
    {
        let a = a.clone();
        ui.on_queue_move(move |from, to| {
            let Some(app) = a.upgrade() else { return };
            let (a_pos, b_pos) = {
                let a = app.borrow();
                (a.queue_pos(from.max(0) as usize), a.queue_pos(to.max(0) as usize))
            };
            if let Some(pb) = crate::player::get() {
                pb.borrow_mut().move_in_order(a_pos, b_pos);
            }
            app.borrow_mut().show_queue(false);
        });
    }
    {
        let a = a.clone();
        ui.on_menu_pick(move |id| {
            if let Some(app) = a.upgrade() {
                crate::actions::menu_pick(&app, &id);
            }
        });
    }
    {
        let a = a.clone();
        ui.on_key(move |text, ctrl, shift, alt| {
            let Some(app) = a.upgrade() else { return false };
            crate::shortcuts::handle(&app, &text, ctrl, shift, alt)
        });
    }
}
