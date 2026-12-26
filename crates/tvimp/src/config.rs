//! Settings, saved as JSON in the config folder. Every field has a default, so older files keep loading.

use std::collections::HashMap;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// The library folders (the left panel's roots).
    pub roots: Vec<PathBuf>,
    pub pinned: Vec<PathBuf>,
    /// Folders open in the tree.
    pub expanded: Vec<PathBuf>,
    pub last_folder: Option<PathBuf>,
    /// 0 cards, 1 list, 2 compact
    pub view: i32,
    pub volume: f64,
    pub shuffle: bool,
    /// 0 off, 1 all, 2 one
    pub repeat: i32,
    pub normalize: bool,
    pub target_lufs: f64,
    pub gapless: bool,
    pub crossfade_secs: f64,
    /// Crossfade only between tracks of different albums (albums stay gapless).
    pub crossfade_smart: bool,
    pub bit_perfect: bool,
    pub exclusive: bool,
    pub release_on_pause: bool,
    /// Bit-perfect: silence before the music after the device opened, ms (0 = none), for DACs that fade in.
    pub settle_ms: u32,
    pub device: Option<String>,
    pub bg_visualizer: bool,
    /// Light mode: nothing moves by itself (for slow computers and long battery life).
    pub light: bool,
    /// Full-screen player: a still cover instead of the spinning disc.
    pub still_cover: bool,
    pub discord: bool,
    /// The Application ID of the user's own Discord application named TVIMP (Discord shows that name).
    pub discord_app_id: String,
    /// Look the cover up online for Discord (iTunes search: artist + album leave the PC).
    pub discord_covers: bool,
    pub lastfm: bool,
    pub lastfm_key: String,
    pub lastfm_secret: String,
    pub lastfm_session: String,
    pub lastfm_user: String,
    /// Action -> key binding ("Ctrl+K"); missing actions use the defaults.
    pub shortcuts: Vec<(String, String)>,
    /// The sound deck + EQ for all tracks, and the tracks that have their own (by path).
    pub sound: Option<crate::sound::Profile>,
    pub track_sound: HashMap<String, crate::sound::Profile>,
    /// Preamp, headphone profile, dynamics (for every track).
    pub tone: crate::tone::Tone,
    /// What TVIMP last wrote to sound.json (a hash): anything else there is an edit from outside.
    pub sound_file_seen: u64,
    /// The window's place and size when it is not maximized (`window.rs`).
    pub window: Option<(i32, i32, u32, u32)>,
    pub maximized: bool,
    /// Where playback was when the app closed (the queue by path, the play order, the place in it, the time).
    pub resume: Option<Resume>,
    /// Normalization per album (the album's loudness, so its quiet and loud tracks keep their difference).
    pub norm_album: bool,
    /// The full-screen disc swells with the bass.
    pub disc_pulse: bool,
    /// Folders list every track of their subfolders too (as if there were no subfolders).
    pub flatten: bool,
    /// The track order of folders ("name", "natural", "quality", ...).
    pub sort: String,
    /// The card order of the Albums and Artists pages ("name", "tracks", "quality", ...).
    pub album_sort: String,
    pub artist_sort: String,
    /// The Wrapped page's period: 0 this month, 1 this year, 2 all time.
    pub wrapped: u8,
    /// Look for a new TVIMP on GitHub at start.
    pub update_check: bool,
    /// The queue ran out: a radio from its last track continues.
    pub autoplay: bool,
    /// Closing the window keeps TVIMP in the tray (the icon shows while this is on).
    pub close_to_tray: bool,
    /// The window stays above other windows.
    pub on_top: bool,
    /// Only tracks of this quality show and play (off by default).
    pub quality: QualityFilter,
    /// Folders left out of search, albums, artists, smart lists and unboxed parents (still open on their own).
    pub excluded: Vec<PathBuf>,
}

/// "Only FLAC", "only 96 kHz and up", ...: tracks below it are hidden from the lists and never played.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct QualityFilter {
    pub on: bool,
    /// Codec names as the badges show them ("FLAC", "MP3"); empty = any format.
    pub formats: Vec<String>,
    pub lossless_only: bool,
    /// 0 = any.
    pub min_bits: u16,
    pub min_rate: u32,
}

impl QualityFilter {
    pub fn active(&self) -> bool {
        self.on && (!self.formats.is_empty() || self.lossless_only || self.min_bits > 0 || self.min_rate > 0)
    }

    pub fn passes(&self, t: &crate::library::Track) -> bool {
        if !self.active() {
            return true;
        }
        if !self.formats.is_empty() && !self.formats.iter().any(|f| f.eq_ignore_ascii_case(&t.codec)) {
            return false;
        }
        if self.lossless_only && !t.lossless {
            return false;
        }
        // a lossy file has no bit depth: a minimum bit depth leaves it out
        if self.min_bits > 0 && (!t.lossless || t.bits.unwrap_or(0) < self.min_bits) {
            return false;
        }
        if self.min_rate > 0 && t.rate.unwrap_or(0) < self.min_rate {
            return false;
        }
        true
    }

    /// For the button: "FLAC · 24 bit+ · 96 kHz+".
    pub fn summary(&self) -> String {
        let mut parts: Vec<String> = Vec::new();
        if !self.formats.is_empty() {
            parts.push(self.formats.join(" / "));
        } else if self.lossless_only {
            parts.push("Lossless".into());
        }
        if self.min_bits > 0 {
            parts.push(format!("{} bit+", self.min_bits));
        }
        if self.min_rate > 0 {
            parts.push(format!("{}+", crate::library::fmt_rate(self.min_rate)));
        }
        parts.join("  \u{00b7}  ")
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Resume {
    pub paths: Vec<String>,
    pub order: Vec<usize>,
    pub pos: usize,
    pub secs: f64,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            resume: None,
            norm_album: false,
            disc_pulse: true,
            flatten: false,
            sort: String::new(),
            album_sort: String::new(),
            artist_sort: String::new(),
            wrapped: 1,
            quality: QualityFilter::default(),
            excluded: Vec::new(),
            roots: Vec::new(),
            pinned: Vec::new(),
            expanded: Vec::new(),
            last_folder: None,
            view: 0,
            volume: 1.0,
            shuffle: false,
            repeat: 0,
            normalize: true,
            target_lufs: -14.0,
            gapless: true,
            crossfade_secs: 0.0,
            crossfade_smart: true,
            bit_perfect: false,
            exclusive: true,
            release_on_pause: true,
            settle_ms: 0,
            device: None,
            bg_visualizer: false,
            light: false,
            still_cover: false,
            discord: false,
            discord_app_id: String::new(),
            discord_covers: true,
            lastfm: false,
            lastfm_key: String::new(),
            lastfm_secret: String::new(),
            lastfm_session: String::new(),
            lastfm_user: String::new(),
            shortcuts: Vec::new(),
            sound: None,
            track_sound: HashMap::new(),
            tone: Default::default(),
            sound_file_seen: 0,
            window: None,
            maximized: false,
            close_to_tray: false,
            autoplay: false,
            update_check: true,
            on_top: false,
        }
    }
}

fn path() -> PathBuf {
    crate::paths::config_dir().join("settings.json")
}

impl Config {
    pub fn load() -> Config {
        let Ok(bytes) = std::fs::read(path()) else { return Config::default() };
        // editors may add a UTF-8 BOM
        let body = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&bytes);
        match serde_json::from_slice(body) {
            Ok(c) => c,
            Err(_) => {
                // keep the unreadable file instead of overwriting it with defaults on the next save
                let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
                let _ = std::fs::rename(path(), path().with_file_name(format!("settings.broken-{stamp}.json")));
                Config::default()
            }
        }
    }

    pub fn save(&self) {
        if let Ok(b) = serde_json::to_vec_pretty(self) {
            let _ = crate::paths::write_atomic(&path(), &b);
        }
    }
}
