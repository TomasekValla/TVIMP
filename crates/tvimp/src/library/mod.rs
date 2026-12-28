//! The music library: every audio file under the user's library folders, with its metadata (ffprobe), cover
//! thumbnail, loudness (EBU R128) and tempo. Kept in a permanent cache, so only new or changed files are analysed.

pub mod analyze;
pub mod cover;
pub mod probe;
pub mod scanner;

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// File extensions treated as audio.
pub const AUDIO_EXT: &[&str] = &[
    "flac", "mp3", "wav", "m4a", "alac", "aac", "ogg", "oga", "opus", "aif", "aiff", "wv", "ape", "wma", "dsf", "dff",
    "mka", "tta", "mpc",
];

pub fn is_audio(path: &Path) -> bool {
    path.extension().and_then(|e| e.to_str()).is_some_and(|e| AUDIO_EXT.iter().any(|a| a.eq_ignore_ascii_case(e)))
}

/// How far a track got through the analysis.
pub const STAGE_LISTED: u8 = 0;
pub const STAGE_PROBED: u8 = 1;
pub const STAGE_ANALYZED: u8 = 2;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Track {
    pub path: String,
    pub size: u64,
    /// Modification time (seconds since the epoch): a change re-analyses the file.
    pub mtime: i64,
    #[serde(default)]
    pub stage: u8,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub codec: String,
    #[serde(default)]
    pub lossless: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bits: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rate: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channels: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kbps: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artist: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub album: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub album_artist: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub track_no: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disc_no: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub year: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub genre: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub isrc: Option<String>,
    /// MusicBrainz recording id (the "track id" tag of Picard).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mb_recording: Option<String>,
    /// Hash of the cover thumbnail in the covers cache (embedded picture or a cover image in the folder).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cover: Option<String>,
    /// The file has an embedded picture (the full-size one is read from the file when needed).
    #[serde(default)]
    pub embedded_pic: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lufs: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bpm: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl Track {
    /// Whether the cover comes from the folder: no embedded picture, or none that could be read.
    pub fn uses_folder_cover(&self) -> bool {
        !self.embedded_pic || self.cover.is_none()
    }

    /// The folder's image is this one now. Returns whether the cover changed (an embedded picture stays).
    pub fn set_folder_cover(&mut self, hash: Option<String>) -> bool {
        if !self.uses_folder_cover() || self.cover == hash {
            return false;
        }
        // from here on the cover is the folder's, not the unreadable embedded picture
        self.embedded_pic = false;
        self.cover = hash;
        true
    }

    pub fn file_name(&self) -> &str {
        self.path.rsplit(['\\', '/']).next().unwrap_or(&self.path)
    }

    /// The title tag, or the file name without its extension.
    pub fn display_title(&self) -> String {
        if let Some(t) = self.title.as_deref().filter(|t| !t.trim().is_empty()) {
            return t.trim().to_string();
        }
        let f = self.file_name();
        f.rsplit_once('.').map_or(f, |(a, _)| a).to_string()
    }

    /// The artist tag; several artists written as "A;B" (Deezer and others) read "A, B".
    pub fn display_artist(&self) -> String {
        let a = self.artist.as_deref().or(self.album_artist.as_deref()).unwrap_or("").trim();
        a.split(';').map(str::trim).filter(|x| !x.is_empty()).collect::<Vec<_>>().join(", ")
    }

    /// The genre tag in English: services localise genre names (Deezer in Czech writes "Taneční hudba"); the
    /// file keeps its own tag.
    pub fn display_genre(&self) -> Option<String> {
        self.genre.as_deref().map(str::trim).filter(|g| !g.is_empty()).map(english_genre)
    }

    /// Lower-case text the search looks in.
    pub fn haystack(&self) -> String {
        let mut s = String::with_capacity(96);
        for part in [self.title.as_deref(), self.artist.as_deref(), self.album.as_deref(), self.album_artist.as_deref()].into_iter().flatten() {
            s.push_str(part);
            s.push(' ');
        }
        s.push_str(self.file_name());
        s.to_lowercase()
    }

    /// Sort key for "best quality first": lossless before lossy, then bit depth, sample rate, bitrate.
    pub fn quality_key(&self) -> (bool, u16, u32, u32) {
        (self.lossless, self.bits.unwrap_or(0), self.rate.unwrap_or(0), self.kbps.unwrap_or(0))
    }
}

/// Quality tier of a badge: 0 neutral (not a quality value), 1 low, 2 okay, 3 good, 4 excellent.
pub struct Badges {
    pub codec: (String, u8),
    pub bits: (String, u8),
    pub rate: (String, u8),
    pub kbps: (String, u8),
    pub size: String,
    pub channels: String,
    pub duration: String,
    pub lufs: String,
    pub bpm: String,
}

/// Groups thousands with a narrow no-break space ("4 321").
/// Localised genre names some services write into tags, in English (case does not matter).
pub fn english_genre(g: &str) -> String {
    const MAP: &[(&str, &str)] = &[
        ("taneční hudba", "Dance"),
        ("taneční", "Dance"),
        ("elektro", "Electro"),
        ("elektronická hudba", "Electronic"),
        ("elektronika", "Electronic"),
        ("brazilská hudba", "Brazilian"),
        ("brasilialainen musiikki", "Brazilian"),
        ("alternativní hudba", "Alternative"),
        ("alternativa", "Alternative"),
        ("asijská hudba", "Asian"),
        ("filmy/videohry", "Film & Games"),
        ("filmová hudba", "Soundtrack"),
        ("klasická hudba", "Classical"),
        ("lidová hudba", "Folk"),
        ("dětská hudba", "Kids"),
        ("instrumentální", "Instrumental"),
        ("latinskoamerická hudba", "Latin"),
        ("africká hudba", "African"),
        ("ostatní", "Other"),
    ];
    let low = g.to_lowercase();
    MAP.iter().find(|(k, _)| *k == low).map_or_else(|| g.to_string(), |(_, v)| v.to_string())
}

/// Compares names the way people count: "2 - a" before "10 - b" before "1000 - c" (digit runs as numbers, the rest
/// case-insensitive).
pub fn natural_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    let (mut x, mut y) = (a.chars().peekable(), b.chars().peekable());
    loop {
        match (x.peek().copied(), y.peek().copied()) {
            (None, None) => return Ordering::Equal,
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(c), Some(d)) if c.is_ascii_digit() && d.is_ascii_digit() => {
                let mut na = String::new();
                while let Some(c) = x.peek().copied().filter(char::is_ascii_digit) {
                    na.push(c);
                    x.next();
                }
                let mut nb = String::new();
                while let Some(d) = y.peek().copied().filter(char::is_ascii_digit) {
                    nb.push(d);
                    y.next();
                }
                let (ta, tb) = (na.trim_start_matches('0'), nb.trim_start_matches('0'));
                let o = ta.len().cmp(&tb.len()).then_with(|| ta.cmp(tb)).then_with(|| na.len().cmp(&nb.len()));
                if o != Ordering::Equal {
                    return o;
                }
            }
            (Some(c), Some(d)) => {
                let o = c.to_lowercase().cmp(d.to_lowercase());
                if o != Ordering::Equal {
                    return o;
                }
                x.next();
                y.next();
            }
        }
    }
}

pub fn group(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i) % 3 == 0 {
            out.push('\u{202f}');
        }
        out.push(c);
    }
    out
}

pub fn fmt_duration(secs: f64) -> String {
    let s = secs.max(0.0).round() as u64;
    let (h, m, x) = (s / 3600, (s / 60) % 60, s % 60);
    if h > 0 {
        format!("{h}:{m:02}:{x:02}")
    } else {
        format!("{m}:{x:02}")
    }
}

pub fn fmt_size(bytes: u64) -> String {
    let mb = bytes as f64 / 1_048_576.0;
    if mb >= 1024.0 {
        format!("{:.2} GB", mb / 1024.0)
    } else {
        format!("{mb:.2} MB")
    }
}

pub fn fmt_rate(hz: u32) -> String {
    let k = hz as f64 / 1000.0;
    if (k - k.round()).abs() < 1e-9 {
        format!("{} kHz", k.round() as u64)
    } else {
        format!("{k:.1} kHz")
    }
}

impl Track {
    pub fn badges(&self) -> Badges {
        let lossy_tier = |kbps: u32| if kbps >= 256 { 2 } else { 1 };
        let codec_tier = if self.codec.is_empty() {
            0
        } else if self.lossless {
            4
        } else {
            self.kbps.map_or(1, lossy_tier)
        };
        let bits = match self.bits {
            Some(b) if self.lossless => (format!("{b} bit"), if b >= 24 { 4 } else { 3 }),
            _ => (String::new(), 0),
        };
        let rate = match self.rate {
            Some(r) => (fmt_rate(r), if r >= 88_200 { 4 } else if self.lossless { 3 } else if r >= 44_100 { 2 } else { 1 }),
            None => (String::new(), 0),
        };
        let kbps = match self.kbps {
            Some(k) => (
                format!("{} kbps", group(k as u64)),
                if self.lossless {
                    if k >= 2000 {
                        4
                    } else {
                        3
                    }
                } else {
                    lossy_tier(k)
                },
            ),
            None => (String::new(), 0),
        };
        Badges {
            codec: (self.codec.clone(), codec_tier),
            bits,
            rate,
            kbps,
            size: if self.size > 0 { fmt_size(self.size) } else { String::new() },
            channels: self.channels.map(|c| format!("{c} ch")).unwrap_or_default(),
            duration: self.duration.map(fmt_duration).unwrap_or_default(),
            lufs: self.lufs.map(|l| format!("{}{:.1} LUFS", if l < 0.0 { "\u{2212}" } else { "" }, l.abs())).unwrap_or_default(),
            bpm: self.bpm.map(|b| format!("{} BPM", b.round() as i64)).unwrap_or_default(),
        }
    }
}

/// A folder of the library tree.
#[derive(Debug, Clone)]
pub struct Folder {
    pub path: PathBuf,
    pub name: String,
    pub parent: Option<usize>,
    pub children: Vec<usize>,
    /// Tracks directly in this folder (indices into `Library::tracks`).
    pub tracks: Vec<usize>,
    /// Tracks in this folder and all subfolders.
    pub total: usize,
    pub depth: usize,
}

#[derive(Default)]
pub struct Library {
    pub roots: Vec<PathBuf>,
    pub tracks: Vec<Track>,
    /// Lower-case search text, parallel to `tracks`.
    pub hay: Vec<String>,
    pub by_path: HashMap<String, usize>,
    pub folders: Vec<Folder>,
    pub folder_by_path: HashMap<PathBuf, usize>,
    /// Indices of the root folders in `folders`.
    pub root_folders: Vec<usize>,
    /// Bumped whenever the track list is rebuilt (indices change): older worker results are dropped.
    pub generation: u64,
    /// Track indices whose data changed since the UI last looked.
    pub changed: Vec<usize>,
    /// How many track updates there were in all (pages made from the library know whether they are still current).
    pub changed_count: u64,
    /// The track list itself changed (rescan): the UI rebuilds everything.
    pub rebuilt: bool,
    pub dirty_since_save: bool,
    /// Files outside the library folders opened this session (from Explorer): rescans keep them.
    pub extra: Vec<String>,
}

impl Library {
    pub fn counts(&self) -> (usize, usize, usize) {
        let probed = self.tracks.iter().filter(|t| t.stage >= STAGE_PROBED).count();
        let analyzed = self.tracks.iter().filter(|t| t.stage >= STAGE_ANALYZED).count();
        (self.tracks.len(), probed, analyzed)
    }

    /// Replaces the track list and rebuilds the folder tree and the lookups.
    pub fn set_tracks(&mut self, tracks: Vec<Track>) {
        self.tracks = tracks;
        self.hay = self.tracks.iter().map(Track::haystack).collect();
        self.by_path = self.tracks.iter().enumerate().map(|(i, t)| (t.path.clone(), i)).collect();
        self.generation += 1;
        self.rebuilt = true;
        self.changed.clear();
        self.build_tree();
    }

    pub fn update_track(&mut self, i: usize, t: Track) {
        if i < self.tracks.len() {
            self.hay[i] = t.haystack();
            self.tracks[i] = t;
            self.changed.push(i);
            self.changed_count += 1;
            self.dirty_since_save = true;
        }
    }

    /// The image of a folder was read: its tracks without an embedded picture show it. Returns whether any changed
    /// (`rebuilt` is left to the caller).
    pub fn set_folder_cover(&mut self, dir: &Path, hash: &Option<String>) -> bool {
        let mut tracks = self.folder_by_path.get(dir).map(|f| self.folders[*f].tracks.clone()).unwrap_or_default();
        // files from outside the library are in no folder of the tree
        tracks.extend(self.extra.iter().filter(|p| Path::new(p).parent() == Some(dir)).filter_map(|p| self.by_path.get(p)));
        let mut changed = 0;
        for i in tracks {
            // a track that is not read yet finds its cover then
            if self.tracks[i].stage >= STAGE_PROBED && self.tracks[i].set_folder_cover(hash.clone()) {
                changed += 1;
            }
        }
        self.changed_count += changed;
        changed > 0
    }

    fn build_tree(&mut self) {
        self.folders.clear();
        self.folder_by_path.clear();
        self.root_folders.clear();
        let roots = self.roots.clone();
        for root in &roots {
            let idx = self.folders.len();
            let name = root.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| root.to_string_lossy().into_owned());
            self.folders.push(Folder { path: root.clone(), name, parent: None, children: vec![], tracks: vec![], total: 0, depth: 0 });
            self.folder_by_path.insert(root.clone(), idx);
            self.root_folders.push(idx);
        }
        for i in 0..self.tracks.len() {
            let path = PathBuf::from(&self.tracks[i].path);
            let Some(dir) = path.parent() else { continue };
            if let Some(f) = self.ensure_folder(dir) {
                self.folders[f].tracks.push(i);
            }
        }
        // recursive totals (children always come after their parent)
        for f in (0..self.folders.len()).rev() {
            let own = self.folders[f].tracks.len();
            let sub: usize = self.folders[f].children.iter().map(|c| self.folders[*c].total).sum();
            self.folders[f].total = own + sub;
        }
        // children sorted by name, tracks by file name
        let names: Vec<String> = self.folders.iter().map(|f| f.name.to_lowercase()).collect();
        for f in &mut self.folders {
            f.children.sort_by(|a, b| names[*a].cmp(&names[*b]));
        }
        let tracks = &self.tracks;
        for f in &mut self.folders {
            f.tracks.sort_by_cached_key(|t| tracks[*t].file_name().to_lowercase());
        }
    }

    /// The folder for `dir`, created (with its parents up to a root) when missing. `None` outside every root.
    fn ensure_folder(&mut self, dir: &Path) -> Option<usize> {
        if let Some(i) = self.folder_by_path.get(dir) {
            return Some(*i);
        }
        let parent_dir = dir.parent()?;
        if !self.roots.iter().any(|r| dir.starts_with(r)) {
            return None;
        }
        let parent = self.ensure_folder(parent_dir)?;
        let idx = self.folders.len();
        let name = dir.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let depth = self.folders[parent].depth + 1;
        self.folders.push(Folder { path: dir.to_path_buf(), name, parent: Some(parent), children: vec![], tracks: vec![], total: 0, depth });
        self.folders[parent].children.push(idx);
        self.folder_by_path.insert(dir.to_path_buf(), idx);
        Some(idx)
    }

    /// All tracks of a folder and its subfolders, in tree order.
    pub fn folder_tracks_recursive(&self, f: usize, out: &mut Vec<usize>) {
        out.extend_from_slice(&self.folders[f].tracks);
        for c in &self.folders[f].children {
            self.folder_tracks_recursive(*c, out);
        }
    }

    /// The folder a track is in, relative to its library root ("Root / Sub / Folder").
    pub fn folder_label(&self, i: usize) -> String {
        let path = PathBuf::from(&self.tracks[i].path);
        let dir = path.parent().unwrap_or(Path::new(""));
        let root = self.roots.iter().find(|r| dir.starts_with(r));
        match root {
            Some(r) => {
                let base = r.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                let rel = dir.strip_prefix(r).unwrap_or(Path::new(""));
                let mut parts = vec![base];
                parts.extend(rel.components().map(|c| c.as_os_str().to_string_lossy().into_owned()));
                // the end of the path tells which folder it is: the last two levels (and "..." for the rest)
                if parts.len() > 2 {
                    let tail = parts.split_off(parts.len() - 2);
                    format!("\u{2026} / {}", tail.join(" / "))
                } else {
                    parts.join(" / ")
                }
            }
            None => dir.to_string_lossy().into_owned(),
        }
    }
}

/// The permanent cache file: tracks by path.
#[derive(Serialize, Deserialize, Default)]
pub struct CacheFile {
    pub version: u32,
    pub tracks: Vec<Track>,
    /// The cover images of the folders, by folder (absent in caches of 1.2.0 and older).
    #[serde(default)]
    pub folder_covers: HashMap<String, cover::FolderCover>,
}

pub const CACHE_VERSION: u32 = 1;

/// The cache file (empty when there is none, or one of another version).
pub fn load_cache() -> CacheFile {
    let path = crate::paths::cache_dir().join("library.json");
    let file = std::fs::read(path).ok().and_then(|b| serde_json::from_slice::<CacheFile>(&b).ok());
    file.filter(|c| c.version == CACHE_VERSION).unwrap_or_default()
}

pub fn save_cache(tracks: Vec<Track>, folder_covers: HashMap<String, cover::FolderCover>) {
    let file = CacheFile { version: CACHE_VERSION, tracks, folder_covers };
    if let Ok(bytes) = serde_json::to_vec(&file) {
        let _ = crate::paths::write_atomic(&crate::paths::cache_dir().join("library.json"), &bytes);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quality_order() {
        let mk = |lossless, bits, rate, kbps| Track { lossless, bits, rate: Some(rate), kbps: Some(kbps), ..Default::default() };
        let mut v = [mk(false, None, 44100, 320), mk(true, Some(16), 44100, 900), mk(true, Some(24), 192000, 4000), mk(true, Some(24), 48000, 1900), mk(false, None, 44100, 128)];
        v.sort_by_key(|t| std::cmp::Reverse(t.quality_key()));
        let order: Vec<_> = v.iter().map(|t| (t.lossless, t.bits, t.rate, t.kbps)).collect();
        assert_eq!(order[0], (true, Some(24), Some(192000), Some(4000)));
        assert_eq!(order[1], (true, Some(24), Some(48000), Some(1900)));
        assert_eq!(order[2], (true, Some(16), Some(44100), Some(900)));
        assert_eq!(order[3].3, Some(320));
        assert_eq!(order[4].3, Some(128));
    }

    #[test]
    fn formatting() {
        assert_eq!(group(4321), "4\u{202f}321");
        assert_eq!(group(999), "999");
        assert_eq!(fmt_duration(203.4), "3:23");
        assert_eq!(fmt_duration(3725.0), "1:02:05");
        assert_eq!(fmt_rate(44100), "44.1 kHz");
        assert_eq!(fmt_rate(192000), "192 kHz");
    }
}
