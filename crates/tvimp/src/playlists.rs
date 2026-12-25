//! Saved playlists: plain `.m3u8` files in the config folder (other players open them too).
//!
//! A line of its own before each path keeps what the song is (ISRC, title, artist, length), so a renamed or moved file
//! is found again. Songs of an imported playlist that the library does not have stay in the file without a path: not
//! shown, but they join the playlist once the library gets them. Other players skip these lines (comments).

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::library::{Library, Track, STAGE_PROBED};
use crate::search::fold;

/// One place in a playlist.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Entry {
    /// The file; empty while the library has none for this song.
    #[serde(skip)]
    pub path: String,
    /// Its id in the service the playlist came from; empty for tracks added in TVIMP.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub id: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub isrc: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub title: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub artist: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub album: String,
    pub secs: f64,
}

impl Entry {
    pub fn of(t: &Track) -> Entry {
        let mut e = Entry { path: t.path.clone(), ..Entry::default() };
        e.describe(t);
        e
    }

    /// What the file says it is (the id stays).
    fn describe(&mut self, t: &Track) {
        self.isrc = t.isrc.as_deref().map(clean_isrc).unwrap_or_default();
        self.title = t.display_title();
        self.artist = t.artist.clone().or_else(|| t.album_artist.clone()).unwrap_or_default();
        self.album = t.album.clone().unwrap_or_default();
        self.secs = t.duration.unwrap_or(0.0);
    }

    /// The first artist and the title, cut to one line of a small window.
    pub fn short_label(&self) -> String {
        const MAX: usize = 58;
        let first = Entry { artist: self.artist.split([';', ',']).next().unwrap_or("").into(), title: self.title.clone(), ..Entry::default() }.label();
        if first.chars().count() <= MAX {
            return first;
        }
        let cut: String = first.chars().take(MAX - 1).collect();
        format!("{}\u{2026}", cut.trim_end())
    }

    /// "Artist - Title", for lists people read.
    pub fn label(&self) -> String {
        let artist = self.artist.split(';').map(str::trim).filter(|a| !a.is_empty()).collect::<Vec<_>>().join(", ");
        if artist.is_empty() {
            self.title.clone()
        } else {
            format!("{artist} - {}", self.title)
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct Playlist {
    pub name: String,
    pub file: PathBuf,
    /// The name it was imported under: importing that playlist again updates this one, also when it was renamed here.
    pub from: String,
    pub entries: Vec<Entry>,
}

impl Playlist {
    /// The library's tracks in the playlist's order.
    pub fn tracks(&self, lib: &Library) -> Vec<usize> {
        self.entries.iter().filter_map(|e| lib.by_path.get(&e.path).copied()).collect()
    }

    /// Imported songs the library does not have.
    pub fn missing<'a>(&'a self, lib: &'a Library) -> impl Iterator<Item = &'a Entry> {
        self.entries.iter().filter(|e| !e.id.is_empty() && !lib.by_path.contains_key(&e.path))
    }
}

const INFO: &str = "#TVIMP:";
const MISSING: &str = "#TVIMP-MISSING:";
const FROM: &str = "#TVIMP-FROM:";

pub fn load_all() -> Vec<Playlist> {
    let dir = crate::paths::playlists_dir();
    let mut v: Vec<Playlist> = std::fs::read_dir(&dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| is_m3u(p))
        .filter_map(|p| read(&p))
        .collect();
    v.sort_by_key(|p| p.name.to_lowercase());
    v
}

fn has_ext(p: &Path, any: &[&str]) -> bool {
    p.extension().and_then(|e| e.to_str()).is_some_and(|e| any.iter().any(|a| e.eq_ignore_ascii_case(a)))
}

pub fn is_m3u(p: &Path) -> bool {
    has_ext(p, &["m3u8", "m3u"])
}

/// A table of songs, as Exportify makes from a Spotify playlist.
pub fn is_csv(p: &Path) -> bool {
    has_ext(p, &["csv"])
}

pub fn read(file: &Path) -> Option<Playlist> {
    let text = std::fs::read_to_string(file).ok()?;
    let name = file.file_stem()?.to_string_lossy().into_owned();
    let base = file.parent().map(Path::to_path_buf).unwrap_or_default();
    let (from, entries) = parse_m3u(&text, &base);
    Some(Playlist { name, file: file.to_path_buf(), from, entries })
}

fn parse_m3u(text: &str, base: &Path) -> (String, Vec<Entry>) {
    let mut from = String::new();
    let mut entries = Vec::new();
    let mut next = Entry::default();
    for l in text.trim_start_matches('\u{feff}').lines().map(str::trim).filter(|l| !l.is_empty()) {
        if let Some(json) = l.strip_prefix(INFO) {
            next = serde_json::from_str(json).unwrap_or_default();
        } else if let Some(json) = l.strip_prefix(MISSING) {
            entries.extend(serde_json::from_str::<Entry>(json).ok().filter(|e| !e.title.is_empty()));
        } else if let Some(n) = l.strip_prefix(FROM) {
            from = n.trim().to_string();
        } else if let Some(info) = l.strip_prefix("#EXTINF:") {
            // "123,Artist - Title": what other players write; our own line says it better
            if next.title.is_empty() {
                if let Some((secs, name)) = info.split_once(',') {
                    let (artist, title) = name.split_once(" - ").unwrap_or(("", name));
                    let secs = secs.split_whitespace().next().and_then(|s| s.parse::<f64>().ok()).unwrap_or(0.0).max(0.0);
                    next = Entry { title: title.trim().into(), artist: artist.trim().into(), secs, ..Entry::default() };
                }
            }
        } else if !l.starts_with('#') {
            let p = PathBuf::from(l);
            next.path = if p.is_absolute() { p } else { base.join(p) }.to_string_lossy().into_owned();
            entries.push(std::mem::take(&mut next));
        }
    }
    (from, entries)
}

/// The playlist as M3U8. `own`: with TVIMP's lines (else only what any player reads, and only files that are there).
fn write_m3u(p: &Playlist, own: bool) -> String {
    let mut s = String::from("#EXTM3U\n");
    if own && !p.from.is_empty() {
        s.push_str(&format!("{FROM}{}\n", p.from));
    }
    for e in &p.entries {
        let json = serde_json::to_string(e).unwrap_or_default();
        if e.path.is_empty() {
            if own {
                s.push_str(&format!("{MISSING}{json}\n"));
            }
            continue;
        }
        if !e.title.is_empty() {
            let one_line: String = e.label().chars().map(|c| if c.is_control() { ' ' } else { c }).collect();
            s.push_str(&format!("#EXTINF:{},{one_line}\n", if e.secs > 0.0 { e.secs.round() as i64 } else { -1 }));
            if own {
                s.push_str(&format!("{INFO}{json}\n"));
            }
        }
        s.push_str(&e.path);
        s.push('\n');
    }
    s
}

pub fn save(p: &Playlist) -> std::io::Result<()> {
    crate::paths::write_atomic(&p.file, write_m3u(p, true).as_bytes())
}

/// A file name for a new playlist (characters Windows does not allow are replaced).
pub fn file_for(name: &str) -> PathBuf {
    let clean: String = name.chars().map(|c| if r#"\/:*?"<>|"#.contains(c) { '_' } else { c }).collect();
    crate::paths::playlists_dir().join(format!("{}.m3u8", clean.trim()))
}

/// A name no playlist has yet ("Mix", "Mix 2", "Mix 3", ...).
pub fn free_name(name: &str) -> String {
    let name = name.trim();
    let name = if name.is_empty() { "Playlist" } else { name };
    if !file_for(name).exists() {
        return name.to_string();
    }
    (2..).map(|n| format!("{name} {n}")).find(|n| !file_for(n).exists()).unwrap_or_default()
}

/// Saves tracks as a new playlist.
pub fn create_with(name: &str, entries: Vec<Entry>) -> std::io::Result<Playlist> {
    let mut p = create(&free_name(name))?;
    p.entries = entries;
    save(&p)?;
    Ok(p)
}

/// Writes a playlist where the user wants it (plain M3U8, absolute paths: any player opens it).
pub fn export(p: &Playlist, to: &Path) -> std::io::Result<()> {
    std::fs::write(to, write_m3u(p, false))
}

pub fn create(name: &str) -> std::io::Result<Playlist> {
    let file = file_for(name);
    if file.exists() {
        return Err(std::io::Error::new(std::io::ErrorKind::AlreadyExists, "a playlist with that name exists"));
    }
    let p = Playlist { name: name.trim().to_string(), file, ..Playlist::default() };
    save(&p)?;
    Ok(p)
}

/// "Add to playlist" from a context menu: a dropdown of the playlists plus "New playlist".
pub fn add_tracks_dialog(tracks: &[usize]) {
    let Some(app) = crate::ui::app() else { return };
    app.borrow_mut().open_playlist_menu(tracks.to_vec());
}

// ---------------------------------------------------------------- import

/// What an import made.
pub struct Imported {
    /// Its place in the list of playlists.
    pub at: usize,
    pub updated: bool,
}

/// An `.m3u` / `.m3u8` from anywhere becomes a TVIMP playlist (a copy; relative paths are resolved), a `.csv` the
/// playlist it lists. A CSV imported before updates its playlist; tracks added to it in TVIMP stay, at the end.
pub fn import(file: &Path, all: &mut Vec<Playlist>, lib: &Library) -> std::io::Result<Imported> {
    let bad = |m: &str| std::io::Error::new(std::io::ErrorKind::InvalidData, m.to_string());
    if !is_csv(file) {
        let src = read(file).ok_or_else(|| bad("not a readable playlist"))?;
        let mut p = create_with(&src.name, src.entries)?;
        if settle_one(&mut p, lib, &mut None) {
            save(&p)?;
        }
        all.push(p);
        return Ok(Imported { at: all.len() - 1, updated: false });
    }
    let text = String::from_utf8_lossy(&std::fs::read(file)?).into_owned();
    let entries = parse_csv(&text).ok_or_else(|| bad("no songs in that table"))?;
    let name = csv_name(&file.file_stem().unwrap_or_default().to_string_lossy());
    let old = all.iter().position(|p| p.from == name);
    let at = match old {
        Some(i) => {
            all[i].entries = merge(&all[i].entries, entries);
            i
        }
        None => {
            let mut p = create(&free_name(&name))?;
            p.from = name;
            p.entries = entries;
            all.push(p);
            all.len() - 1
        }
    };
    settle_one(&mut all[at], lib, &mut None);
    save(&all[at])?;
    Ok(Imported { at, updated: old.is_some() })
}

/// The new list of an imported playlist: its songs keep the files they had, tracks added here go to the end.
fn merge(old: &[Entry], mut new: Vec<Entry>) -> Vec<Entry> {
    // a song can be in a playlist twice, with a file for each
    let mut had: HashMap<&str, VecDeque<&str>> = HashMap::new();
    for e in old.iter().filter(|e| !e.id.is_empty()) {
        had.entry(&e.id).or_default().push_back(&e.path);
    }
    for e in &mut new {
        e.path = had.get_mut(e.id.as_str()).and_then(VecDeque::pop_front).unwrap_or_default().to_string();
    }
    new.extend(old.iter().filter(|e| e.id.is_empty()).cloned());
    new
}

/// The playlist's name from an export's file name: "My_Mix (1)" is the browser's second download of "My Mix".
fn csv_name(stem: &str) -> String {
    let mut s = stem.trim();
    if let Some((a, n)) = s.strip_suffix(')').and_then(|x| x.rsplit_once('(')) {
        if !n.is_empty() && n.len() <= 2 && n.chars().all(|c| c.is_ascii_digit()) && !a.trim().is_empty() {
            s = a.trim();
        }
    }
    if s.contains(' ') { s.to_string() } else { s.replace('_', " ").trim().to_string() }
}

/// The songs of a CSV export (Exportify and similar tables: the columns are found by their names).
fn parse_csv(text: &str) -> Option<Vec<Entry>> {
    let text = text.trim_start_matches('\u{feff}');
    let head = text.lines().next()?;
    // a table saved again by a spreadsheet may have semicolons or tabs between its columns
    let sep = [',', ';', '\t'].into_iter().max_by_key(|s| (head.matches(*s).count(), *s == ','))?;
    let mut rows = csv_rows(text, sep).into_iter();
    let head: Vec<String> = rows.next()?.iter().map(|h| h.trim().to_lowercase()).collect();
    let col = |names: &[&str]| names.iter().find_map(|n| head.iter().position(|h| h == n));
    let title = col(&["track name", "title", "name", "track"])?;
    let artist = col(&["artist name(s)", "artist name", "artists", "artist"])?;
    let id = col(&["track uri", "spotify uri", "track id", "spotify id", "spotify - id"]);
    let isrc = col(&["isrc"]);
    let album = col(&["album name", "album"]);
    let ms = col(&["duration (ms)", "track duration (ms)", "duration_ms"]);
    let entries: Vec<Entry> = rows
        .filter_map(|r| {
            let get = |c: Option<usize>| c.and_then(|c| r.get(c)).map(|s| s.trim().to_string()).unwrap_or_default();
            let mut e = Entry {
                path: String::new(),
                id: get(id),
                isrc: clean_isrc(&get(isrc)),
                title: get(Some(title)),
                artist: get(Some(artist)),
                album: get(album),
                secs: get(ms).parse::<f64>().unwrap_or(0.0) / 1000.0,
            };
            if e.title.is_empty() {
                return None;
            }
            if e.id.is_empty() {
                e.id = format!("csv:{}|{}", fold(&e.artist), fold(&e.title));
            }
            Some(e)
        })
        .collect();
    (!entries.is_empty()).then_some(entries)
}

/// CSV as spreadsheets read it: quoted fields may hold separators, line breaks and doubled quotes.
fn csv_rows(text: &str, sep: char) -> Vec<Vec<String>> {
    let mut rows = Vec::new();
    let mut row: Vec<String> = Vec::new();
    let mut field = String::new();
    let mut quoted = false;
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '"' if quoted && chars.peek() == Some(&'"') => {
                chars.next();
                field.push('"');
            }
            '"' if quoted => quoted = false,
            '"' if field.is_empty() => quoted = true,
            _ if quoted => field.push(c),
            '\r' => {}
            '\n' => {
                row.push(std::mem::take(&mut field));
                rows.push(std::mem::take(&mut row));
            }
            c if c == sep => row.push(std::mem::take(&mut field)),
            c => field.push(c),
        }
    }
    if !field.is_empty() || !row.is_empty() {
        row.push(field);
        rows.push(row);
    }
    rows
}

// ---------------------------------------------------------------- finding the files

fn clean_isrc(s: &str) -> String {
    s.chars().filter(char::is_ascii_alphanumeric).collect::<String>().to_uppercase()
}

/// The library by recording code and by title, to find a song's file.
pub struct Finder {
    by_isrc: HashMap<String, Vec<usize>>,
    by_title: HashMap<String, Vec<usize>>,
}

impl Finder {
    pub fn new(lib: &Library) -> Finder {
        let mut f = Finder { by_isrc: HashMap::new(), by_title: HashMap::new() };
        for (i, t) in lib.tracks.iter().enumerate() {
            if let Some(c) = t.isrc.as_deref().map(clean_isrc).filter(|c| !c.is_empty()) {
                f.by_isrc.entry(c).or_default().push(i);
            }
            let title = fold(&t.display_title());
            if !title.is_empty() {
                f.by_title.entry(title).or_default().push(i);
            }
        }
        f
    }

    /// The best file for a song: the same recording (ISRC), else the same title, artist and length. Among several,
    /// one of the right length that the playlist does not have yet, in the best quality, from the same album.
    pub fn find(&self, lib: &Library, e: &Entry, used: &HashSet<usize>) -> Option<usize> {
        let near = |t: &Track| e.secs > 0.0 && t.duration.is_some_and(|d| (d - e.secs).abs() <= 3.0);
        let mut found = self.by_isrc.get(&e.isrc).cloned().unwrap_or_default();
        if found.is_empty() {
            let title = fold(&e.title);
            found.extend(self.by_title.get(&title).into_iter().flatten().filter(|i| near(&lib.tracks[**i]) && same_artist(&e.artist, &lib.tracks[**i])));
            if found.is_empty() {
                // a file without tags, named "Artist - Title"
                let named = fold(&e.label());
                found.extend(self.by_title.get(&named).into_iter().flatten().filter(|i| lib.tracks[**i].title.is_none() && near(&lib.tracks[**i])));
            }
        }
        let album = fold(&e.album);
        let key = |i: &usize| {
            let t = &lib.tracks[*i];
            let (lossless, bits, rate, kbps) = t.quality_key();
            (near(t), !used.contains(i), (lossless, bits, rate, if lossless { 0 } else { kbps }), fold(t.album.as_deref().unwrap_or("")) == album)
        };
        // of equal ones the first (max_by_key takes the last)
        found.into_iter().rev().max_by_key(key)
    }
}

/// One of the song's artists is among the file's (services and tags list them differently).
fn same_artist(artists: &str, t: &Track) -> bool {
    let have = format!(" {} {} ", fold(t.artist.as_deref().unwrap_or("")), fold(t.album_artist.as_deref().unwrap_or("")));
    artists.split([';', ',']).map(fold).any(|a| !a.is_empty() && have.contains(&format!(" {a} ")))
}

/// Finds the files of the entries the library does not know (new, renamed or moved files) and notes what the known
/// ones are. Says whether anything changed; entries without a file are left as they are, never dropped.
pub fn settle_one(p: &mut Playlist, lib: &Library, finder: &mut Option<Finder>) -> bool {
    let mut changed = false;
    let mut lost = Vec::new();
    let mut used = HashSet::new();
    for (n, e) in p.entries.iter_mut().enumerate() {
        match lib.by_path.get(&e.path).map(|i| (*i, &lib.tracks[*i])) {
            // a renumbered folder can give a song's old file name to another song
            Some((_, t)) if !e.isrc.is_empty() && t.isrc.as_deref().is_some_and(|c| clean_isrc(c) != e.isrc) => lost.push(n),
            Some((i, t)) => {
                used.insert(i);
                if e.title.is_empty() && t.stage >= STAGE_PROBED {
                    e.describe(t);
                    changed = true;
                }
            }
            None if !e.title.is_empty() => lost.push(n),
            None => {}
        }
    }
    if lost.is_empty() || lib.tracks.is_empty() {
        return changed;
    }
    let finder = finder.get_or_insert_with(|| Finder::new(lib));
    for n in lost {
        let e = &mut p.entries[n];
        if let Some(i) = finder.find(lib, e, &used) {
            used.insert(i);
            if e.path != lib.tracks[i].path {
                e.path = lib.tracks[i].path.clone();
                changed = true;
            }
        }
    }
    changed
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A file with a whole path on this system.
    fn at(name: &str) -> String {
        format!("{}{name}", if cfg!(windows) { "C:\\m\\" } else { "/m/" })
    }

    fn track(path: &str, isrc: &str, title: &str, artist: &str, secs: f64, bits: u16) -> Track {
        Track {
            path: path.into(),
            stage: STAGE_PROBED,
            lossless: bits > 0,
            bits: (bits > 0).then_some(bits),
            duration: Some(secs),
            title: (!title.is_empty()).then(|| title.into()),
            artist: (!artist.is_empty()).then(|| artist.into()),
            isrc: (!isrc.is_empty()).then(|| isrc.into()),
            ..Track::default()
        }
    }

    fn lib(tracks: Vec<Track>) -> Library {
        let mut l = Library::default();
        l.set_tracks(tracks);
        l
    }

    const CSV: &str = "\u{feff}Track URI,ISRC,Track Name,Album Name,Artist Name(s),Release Date,Duration (ms)\r\n\
        spotify:track:1,AA1230000001,\"One, two \"\"three\"\"\",First,\"Ann;Bob\",2020,100000\r\n\
        spotify:track:2,AA1230000002,Second,First,Ann,2020,200000\r\n\
        spotify:track:3,AA1230000003,Nowhere,First,Ann,2020,300000\r\n";

    #[test]
    fn csv_table() {
        let e = parse_csv(CSV).unwrap();
        assert_eq!(e.len(), 3);
        assert_eq!((e[0].title.as_str(), e[0].artist.as_str(), e[0].secs), ("One, two \"three\"", "Ann;Bob", 100.0));
        assert_eq!(e[2].isrc, "AA1230000003");
        // saved again by a spreadsheet, with a line break inside a field
        let e = parse_csv("Title;Artist;Duration (ms)\n\"A\nB\";Ann;1000\n;Nobody;1\n").unwrap();
        assert_eq!((e.len(), e[0].title.as_str()), (1, "A\nB"));
        assert!(!e[0].id.is_empty());
        assert!(parse_csv("Date,Amount\n1,2\n").is_none());
        assert!(parse_csv("").is_none());
    }

    #[test]
    fn names_of_exports() {
        for (file, name) in [("Mix", "Mix"), ("Mix (1)", "Mix"), ("Mix(12)", "Mix"), ("My_Long_Mix", "My Long Mix"), ("Best of (1999)", "Best of (1999)"), ("a_b c", "a_b c"), ("(1)", "(1)")] {
            assert_eq!(csv_name(file), name);
        }
    }

    #[test]
    fn finds_the_right_file() {
        let l = lib(vec![
            track(&at("a.mp3"), "AA1230000001", "One", "Ann", 100.0, 0),
            track(&at("a.flac"), "aa-123-00-00001", "One", "Ann", 100.5, 24),
            track(&at("a short.flac"), "AA1230000001", "One", "Ann", 60.0, 24),
            track(&at("b.flac"), "", "S\u{e9}cond!", "Bob, Ann", 201.0, 16),
            track(&at("b live.flac"), "", "Second", "Ann", 260.0, 16),
            track(&at("b other.flac"), "", "Second", "Annabel", 200.0, 16),
            track(&at("Ann - Third.mp3"), "", "", "", 50.0, 0),
        ]);
        let f = Finder::new(&l);
        let e = |isrc: &str, title: &str, secs| Entry { isrc: isrc.into(), title: title.into(), artist: "Ann".into(), secs, ..Entry::default() };
        let none = HashSet::new();
        assert_eq!(f.find(&l, &e("AA1230000001", "x", 100.0), &none), Some(1), "best quality of the right length");
        assert_eq!(f.find(&l, &e("AA1230000001", "x", 100.0), &HashSet::from([1])), Some(0), "the other copy for the second time");
        assert_eq!(f.find(&l, &e("ZZ", "Second", 200.0), &none), Some(3), "by title, artist and length");
        assert_eq!(f.find(&l, &e("", "Third", 51.0), &none), Some(6), "a file without tags by its name");
        assert_eq!(f.find(&l, &e("", "Third", 0.0), &none), None, "no length, no guess");
        assert_eq!(f.find(&l, &e("", "Fourth", 100.0), &none), None);
    }

    #[test]
    fn missing_songs_wait_and_renamed_files_are_found() {
        let mut l = lib(vec![track(&at("1 - One.flac"), "AA1230000001", "One", "Ann", 100.0, 16), track(&at("2 - Second.flac"), "", "Second", "Ann", 200.0, 16)]);
        let mut p = Playlist { entries: parse_csv(CSV).unwrap(), from: "Mix".into(), ..Playlist::default() };
        assert!(settle_one(&mut p, &l, &mut None));
        assert_eq!(p.tracks(&l), [0, 1]);
        assert_eq!(p.missing(&l).map(|e| e.label()).collect::<Vec<_>>(), ["Ann - Nowhere"]);
        assert!(!settle_one(&mut p, &l, &mut None), "nothing new: nothing to save");

        // written and read again: the same, the missing song too
        let text = write_m3u(&p, true);
        let (from, back) = parse_m3u(&text, Path::new(&at("")));
        assert_eq!((from.as_str(), &back), ("Mix", &p.entries));
        let plain = write_m3u(&p, false);
        assert!(!plain.contains("TVIMP") && !plain.contains("Nowhere") && plain.contains(&format!("#EXTINF:200,Ann - Second\n{}\n", at("2 - Second.flac"))));

        // an unread library (a drive is away) takes nothing out
        assert!(!settle_one(&mut p, &lib(vec![]), &mut None));
        assert_eq!(p.entries, back);

        // the folder numbered anew, and song 3 arrived under the number song 2 had
        l.set_tracks(vec![
            track(&at("2 - One.flac"), "AA1230000001", "One", "Ann", 100.0, 16),
            track(&at("3 - Second.flac"), "", "Second", "Ann", 200.0, 16),
            track(&at("1 - One.flac"), "AA1230000003", "Nowhere", "Ann", 300.0, 16),
        ]);
        assert!(settle_one(&mut p, &l, &mut None));
        assert_eq!(p.tracks(&l), [0, 1, 2]);
        assert_eq!(p.missing(&l).count(), 0);
    }

    #[test]
    fn importing_again_updates() {
        let csv = parse_csv(CSV).unwrap();
        let mut old = csv[..2].to_vec();
        old[1].path = at("second.flac");
        old.push(Entry { path: at("mine.flac"), title: "Mine".into(), ..Entry::default() });
        // the same song twice keeps both files
        let twice: Vec<Entry> = ["a", "b"].map(|p| Entry { path: p.into(), ..csv[0].clone() }).into();
        assert_eq!(merge(&twice, vec![csv[0].clone(), csv[0].clone()]), twice);
        let new = merge(&old, csv[1..].to_vec());
        assert_eq!(new.iter().map(|e| (e.title.as_str(), e.path.as_str())).collect::<Vec<_>>(), [("Second", at("second.flac").as_str()), ("Nowhere", ""), ("Mine", at("mine.flac").as_str())]);
    }

    #[test]
    fn labels() {
        let e = Entry { artist: "Ann;Bob".into(), title: "x".repeat(80), ..Entry::default() };
        assert!(e.label().starts_with("Ann, Bob - xxx"));
        assert!(e.short_label().starts_with("Ann - xxx") && e.short_label().chars().count() == 58);
    }

    #[test]
    fn playlists_of_other_players() {
        let (_, e) = parse_m3u("#EXTM3U\n#EXTINF:123,Ann - Song - Remix\nsub/a.mp3\n\n# a note\nb.mp3\n", Path::new("base"));
        assert_eq!((e.len(), e[0].artist.as_str(), e[0].title.as_str(), e[0].secs), (2, "Ann", "Song - Remix", 123.0));
        assert!(e[1].title.is_empty() && e[1].path.ends_with("b.mp3"));
    }
}
