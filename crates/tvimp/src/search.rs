//! Search: every word of the query somewhere in a track (any order; case, accents and punctuation ignored), ranked
//! by where it matched (title over artist over album over the rest). Besides tracks it finds the artists, albums
//! and folders the query names and lines of lyrics that contain it. When nothing matches exactly, near spellings of
//! the words are tried ("radiohed" finds Radiohead), then tracks that match most of the words.
//!
//! A few prefixes narrow a word to one field: `artist:`, `album:`, `title:`, `genre:`, `year:` (also a range,
//! `year:1990-1999`), `folder:` and `format:`. Words like `flac`, `lossless`, `hires`, `24bit` or `96khz` match the
//! file's format.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

use crate::browse::{self, Entry};
use crate::library::{Library, Track};

/// Lower case without accents; punctuation becomes a space ("Sigur Rós – Ágætis" -> "sigur ros agaetis").
pub fn fold(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut space = true;
    for c in s.chars() {
        if c == '\'' || c == '\u{2019}' || c == '`' {
            continue; // "don't" -> "dont"
        }
        if c == '&' {
            if !space {
                out.push(' ');
            }
            out.push_str("and ");
            space = true;
            continue;
        }
        for l in c.to_lowercase() {
            let plain = plain_letter(l);
            if !plain.is_empty() {
                out.push_str(plain);
                space = false;
            } else if l.is_alphanumeric() {
                out.push(l);
                space = false;
            } else if !space {
                out.push(' ');
                space = true;
            }
        }
    }
    while out.ends_with(' ') {
        out.pop();
    }
    out
}

/// Latin letters with accents as plain ones (no Unicode tables needed for the common ones).
fn plain_letter(c: char) -> &'static str {
    match c {
        'à' | 'á' | 'â' | 'ã' | 'ä' | 'å' | 'ā' | 'ă' | 'ą' => "a",
        'ç' | 'ć' | 'ĉ' | 'ċ' | 'č' => "c",
        'ď' | 'đ' | 'ð' => "d",
        'è' | 'é' | 'ê' | 'ë' | 'ē' | 'ĕ' | 'ė' | 'ę' | 'ě' => "e",
        'ĝ' | 'ğ' | 'ġ' | 'ģ' => "g",
        'ĥ' | 'ħ' => "h",
        'ì' | 'í' | 'î' | 'ï' | 'ĩ' | 'ī' | 'ĭ' | 'į' | 'ı' => "i",
        'ĵ' => "j",
        'ķ' => "k",
        'ĺ' | 'ļ' | 'ľ' | 'ŀ' | 'ł' => "l",
        'ñ' | 'ń' | 'ņ' | 'ň' => "n",
        'ò' | 'ó' | 'ô' | 'õ' | 'ö' | 'ø' | 'ō' | 'ŏ' | 'ő' => "o",
        'ŕ' | 'ŗ' | 'ř' => "r",
        'ś' | 'ŝ' | 'ş' | 'š' | 'ș' => "s",
        'ţ' | 'ť' | 'ŧ' | 'ț' => "t",
        'ù' | 'ú' | 'û' | 'ü' | 'ũ' | 'ū' | 'ŭ' | 'ů' | 'ű' | 'ų' => "u",
        'ŵ' => "w",
        'ý' | 'ÿ' | 'ŷ' => "y",
        'ź' | 'ż' | 'ž' => "z",
        'ß' => "ss",
        'æ' => "ae",
        'œ' => "oe",
        'þ' => "th",
        _ => "",
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Field {
    Title,
    Artist,
    Album,
    Genre,
    Year,
    Folder,
    File,
    Format,
}

const FIELDS: [(Field, f64); 8] =
    [(Field::Title, 10.0), (Field::Artist, 8.0), (Field::Album, 6.0), (Field::Year, 4.0), (Field::Genre, 3.0), (Field::Folder, 3.0), (Field::File, 2.0), (Field::Format, 2.0)];

/// One word of the query: what it must match, and where.
#[derive(Clone, Debug)]
struct Word {
    /// The folded word and, after a near-spelling pass, the words it may also be.
    alts: Vec<String>,
    only: Option<Field>,
    /// `year:1990-1999`
    years: Option<(u32, u32)>,
}

fn parse(q: &str) -> Vec<Word> {
    let mut out = Vec::new();
    for raw in q.split_whitespace() {
        let (only, rest) = match raw.split_once(':') {
            Some((k, v)) if !v.is_empty() => match k.to_lowercase().as_str() {
                "artist" | "by" => (Some(Field::Artist), v),
                "album" => (Some(Field::Album), v),
                "title" | "song" => (Some(Field::Title), v),
                "genre" => (Some(Field::Genre), v),
                "year" => (Some(Field::Year), v),
                "folder" | "in" => (Some(Field::Folder), v),
                "format" | "codec" => (Some(Field::Format), v),
                _ => (None, raw),
            },
            _ => (None, raw),
        };
        let years = (only == Some(Field::Year))
            .then(|| rest.split_once('-'))
            .flatten()
            .and_then(|(a, b)| Some((a.trim().parse::<u32>().ok()?, b.trim().parse::<u32>().ok()?)));
        let f = if years.is_some() { rest.to_string() } else { fold(rest) };
        // a word that folds into several ("ac/dc" -> "ac dc") becomes several words
        for part in f.split(' ').filter(|p| !p.is_empty()) {
            out.push(Word { alts: vec![part.to_string()], only, years });
            if years.is_some() {
                break;
            }
        }
    }
    out
}

/// A track's searchable text, folded once per search.
struct Doc {
    fields: [String; 8],
    year: Option<u32>,
}

fn format_words(t: &Track) -> String {
    let mut s = fold(&t.codec);
    s.push_str(if t.lossless { " lossless" } else { " lossy" });
    let hires = t.lossless && (t.bits.unwrap_or(16) > 16 || t.rate.unwrap_or(44_100) > 48_000);
    if hires {
        s.push_str(" hires");
    }
    if let Some(b) = t.bits {
        s.push_str(&format!(" {b}bit"));
    }
    if let Some(r) = t.rate {
        let k = r as f64 / 1000.0;
        s.push_str(&format!(" {}khz", if k.fract() == 0.0 { format!("{k}") } else { format!("{k:.1}") }));
    }
    if let Some(ext) = Path::new(&t.path).extension().and_then(|e| e.to_str()) {
        s.push(' ');
        s.push_str(&ext.to_lowercase());
    }
    s
}

fn doc(t: &Track) -> Doc {
    let path = Path::new(&t.path);
    let dir = path.parent();
    let folder = [dir.and_then(|d| d.file_name()), dir.and_then(|d| d.parent()).and_then(|d| d.file_name())]
        .iter()
        .flatten()
        .map(|n| n.to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join(" ");
    let mut artist = t.display_artist();
    if let Some(aa) = t.album_artist.as_deref().filter(|a| !a.trim().is_empty()) {
        artist.push(' ');
        artist.push_str(aa);
    }
    let stem = path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    Doc {
        fields: [
            fold(&t.display_title()),
            fold(&artist),
            fold(t.album.as_deref().unwrap_or("")),
            fold(&t.display_genre().unwrap_or_default()),
            t.year.clone().unwrap_or_default(),
            fold(&folder),
            fold(&stem),
            format_words(t),
        ],
        year: t.year.as_deref().and_then(|y| y.get(..4)).and_then(|y| y.parse().ok()),
    }
}

fn slot(f: Field) -> usize {
    match f {
        Field::Title => 0,
        Field::Artist => 1,
        Field::Album => 2,
        Field::Genre => 3,
        Field::Year => 4,
        Field::Folder => 5,
        Field::File => 6,
        Field::Format => 7,
    }
}

/// How well `w` fits `text`: a whole word 1.2, the start of a word 1.0, inside a word 0.45 (3+ letters only).
fn fit(text: &str, w: &str) -> f64 {
    if w.is_empty() || text.is_empty() {
        return 0.0;
    }
    let mut best: f64 = 0.0;
    for word in text.split(' ') {
        if word == w {
            return 1.2;
        }
        if word.starts_with(w) {
            best = best.max(1.0);
        } else if w.chars().count() >= 3 && word.contains(w) {
            best = best.max(0.45);
        }
    }
    best
}

/// The best score of one query word over a document (0 = not found).
fn word_score(d: &Doc, w: &Word) -> f64 {
    if let Some((a, b)) = w.years {
        return if d.year.is_some_and(|y| (a.min(b)..=a.max(b)).contains(&y)) { 4.0 } else { 0.0 };
    }
    let mut best: f64 = 0.0;
    for (i, alt) in w.alts.iter().enumerate() {
        // a near spelling counts a bit less than what was typed
        let penalty = if i == 0 { 1.0 } else { 0.7 };
        for (f, weight) in FIELDS {
            if w.only.is_some_and(|o| o != f) {
                continue;
            }
            let m = fit(&d.fields[slot(f)], alt);
            best = best.max(m * weight * penalty);
        }
    }
    best
}

/// What a search found. `close` = nothing matched exactly; these are the nearest things.
#[derive(Default)]
pub struct Found {
    pub tracks: Vec<usize>,
    pub artists: Vec<Entry>,
    pub albums: Vec<Entry>,
    pub folders: Vec<usize>,
    pub lyrics: Vec<LyricHit>,
    pub close: bool,
    /// The query with near spellings put in ("radiohead"), when they were used.
    pub meant: Option<String>,
}

pub struct LyricHit {
    pub track: usize,
    pub line: String,
    pub at: Option<f64>,
}

fn rank_tracks(lib: &Library, docs: &[Doc], words: &[Word], need: usize, phrase: &str) -> Vec<(usize, f64)> {
    let mut hits: Vec<(usize, f64)> = Vec::new();
    for (i, d) in docs.iter().enumerate() {
        if crate::browse::excluded(&lib.tracks[i].path) {
            continue;
        }
        let mut total = 0.0;
        let mut matched = 0;
        for w in words {
            let s = word_score(d, w);
            if s > 0.0 {
                matched += 1;
                total += s;
            }
        }
        if matched < need {
            continue;
        }
        // the whole query as typed, in one field
        if words.len() > 1 && !phrase.is_empty() {
            if d.fields[0].contains(phrase) {
                total += 8.0;
            } else if d.fields[1].contains(phrase) {
                total += 6.0;
            } else if d.fields[2].contains(phrase) {
                total += 4.0;
            }
        }
        if d.fields[0] == phrase {
            total += 10.0;
        } else if !phrase.is_empty() && d.fields[0].starts_with(phrase) {
            total += 4.0;
        }
        hits.push((i, total));
    }
    hits.sort_by(|(a, sa), (b, sb)| {
        sb.partial_cmp(sa)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| lib.tracks[*b].quality_key().cmp(&lib.tracks[*a].quality_key()))
            .then_with(|| docs[*a].fields[0].cmp(&docs[*b].fields[0]))
    });
    hits
}

/// Entries (artists / albums) whose name (and for albums the artist) holds every word, at least one in the name.
fn rank_entries(entries: Vec<Entry>, words: &[Word], phrase: &str, limit: usize, field: Field) -> (Vec<Entry>, bool) {
    // (the bool: one is named exactly)
    let mut scored: Vec<(f64, Entry)> = Vec::new();
    let mut exact = false;
    for e in entries {
        let (name, sub) = (fold(&e.name), fold(&e.sub));
        let mut total = 0.0;
        let mut in_name = false;
        let mut ok = true;
        for w in words {
            if w.only.is_some_and(|o| o != field && !(field == Field::Album && o == Field::Artist)) || w.years.is_some() {
                ok = false;
                break;
            }
            let best = w.alts.iter().map(|a| fit(&name, a)).fold(0.0, f64::max);
            let side = if field == Field::Album { w.alts.iter().map(|a| fit(&sub, a)).fold(0.0, f64::max) * 0.6 } else { 0.0 };
            if best <= 0.0 && side <= 0.0 {
                ok = false;
                break;
            }
            in_name |= best > 0.0;
            total += best.max(side);
        }
        if !ok || !in_name {
            continue;
        }
        if name == phrase {
            total += 10.0;
            exact = true;
        } else if name.starts_with(phrase) {
            total += 3.0;
        }
        scored.push((total, e));
    }
    scored.sort_by(|(a, x), (b, y)| b.partial_cmp(a).unwrap_or(std::cmp::Ordering::Equal).then_with(|| y.tracks.len().cmp(&x.tracks.len())));
    scored.truncate(limit);
    (scored.into_iter().map(|(_, e)| e).collect(), exact)
}

fn rank_folders(lib: &Library, words: &[Word], phrase: &str, limit: usize) -> Vec<usize> {
    if words.iter().any(|w| w.only.is_some_and(|o| o != Field::Folder) || w.years.is_some()) {
        return Vec::new();
    }
    let mut scored: Vec<(f64, usize)> = Vec::new();
    for (i, f) in lib.folders.iter().enumerate() {
        if crate::browse::excluded_dir(&f.path) {
            continue;
        }
        if f.total == 0 || f.parent.is_none() {
            continue;
        }
        let name = fold(&f.name);
        let mut total = 0.0;
        let mut ok = true;
        for w in words {
            let s = w.alts.iter().map(|a| fit(&name, a)).fold(0.0, f64::max);
            if s <= 0.0 {
                ok = false;
                break;
            }
            total += s;
        }
        if ok {
            if name == phrase {
                total += 5.0;
            }
            scored.push((total, i));
        }
    }
    scored.sort_by(|(a, x), (b, y)| b.partial_cmp(a).unwrap_or(std::cmp::Ordering::Equal).then_with(|| lib.folders[*y].total.cmp(&lib.folders[*x].total)));
    scored.truncate(limit);
    scored.into_iter().map(|(_, i)| i).collect()
}

/// Edit distance with swaps of neighbours ("teh" -> "the" is 1), stopping early above `max`.
fn distance(a: &[char], b: &[char], max: usize) -> usize {
    let (n, m) = (a.len(), b.len());
    if n.abs_diff(m) > max {
        return max + 1;
    }
    let mut prev2 = vec![0usize; m + 1];
    let mut prev: Vec<usize> = (0..=m).collect();
    let mut cur = vec![0usize; m + 1];
    for i in 1..=n {
        cur[0] = i;
        let mut row_min = cur[0];
        for j in 1..=m {
            let cost = usize::from(a[i - 1] != b[j - 1]);
            let mut v = (prev[j] + 1).min(cur[j - 1] + 1).min(prev[j - 1] + cost);
            if i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
                v = v.min(prev2[j - 2] + 1);
            }
            cur[j] = v;
            row_min = row_min.min(v);
        }
        if row_min > max {
            return max + 1;
        }
        std::mem::swap(&mut prev2, &mut prev);
        std::mem::swap(&mut prev, &mut cur);
    }
    prev[m]
}

/// Words of the library a typed word may have meant: the same up to 1 typo (short words) / 2 (long ones), also as
/// the start of a longer word ("radiohe" while typing). Best first, at most three.
fn near_words(vocab: &HashMap<String, u32>, w: &str) -> Vec<String> {
    let wc: Vec<char> = w.chars().collect();
    if wc.len() < 3 || wc.iter().all(char::is_ascii_digit) {
        return Vec::new();
    }
    let max = if wc.len() <= 4 { 1 } else if wc.len() <= 8 { 2 } else { 3 };
    let mut found: Vec<(usize, u32, &String)> = Vec::new();
    for (v, n) in vocab {
        let vc: Vec<char> = v.chars().collect();
        let mut d = distance(&wc, &vc, max);
        if d > max && vc.len() > wc.len() {
            d = distance(&wc, &vc[..wc.len()], max.min(1)) + 1;
        }
        if d <= max && v != w {
            found.push((d, *n, v));
        }
    }
    found.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| b.1.cmp(&a.1)));
    found.into_iter().take(3).map(|(_, _, v)| v.clone()).collect()
}

pub fn run(lib: &Library, query: &str) -> Found {
    let mut words = parse(query);
    if words.is_empty() {
        return Found::default();
    }
    let docs: Vec<Doc> = lib.tracks.iter().map(doc).collect();
    let mut phrase = words.iter().filter(|w| w.years.is_none()).map(|w| w.alts[0].clone()).collect::<Vec<_>>().join(" ");
    let mut found = Found::default();
    let mut tracks = rank_tracks(lib, &docs, &words, words.len(), &phrase);
    let artists_all = browse::artists(lib);
    let albums_all = browse::albums(lib);
    let (mut artists, _) = rank_entries(artists_all.clone(), &words, &phrase, 8, Field::Artist);
    let (mut albums, _) = rank_entries(albums_all.clone(), &words, &phrase, 12, Field::Album);
    let mut folders = rank_folders(lib, &words, &phrase, 8);
    found.lyrics = lyric_hits(lib, &phrase, 8);
    if tracks.is_empty() && artists.is_empty() && albums.is_empty() && folders.is_empty() && found.lyrics.is_empty() {
        // nothing as typed: near spellings of each word
        found.close = true;
        let mut vocab: HashMap<String, u32> = HashMap::new();
        for d in &docs {
            for f in &d.fields[..6] {
                for w in f.split(' ').filter(|w| w.chars().count() >= 3) {
                    *vocab.entry(w.to_string()).or_default() += 1;
                }
            }
        }
        let mut changed = false;
        for w in words.iter_mut().filter(|w| w.years.is_none()) {
            let near = near_words(&vocab, &w.alts[0]);
            changed |= !near.is_empty();
            w.alts.extend(near);
        }
        if changed {
            let meant: Vec<String> = words.iter().filter(|w| w.years.is_none()).map(|w| w.alts.get(1).unwrap_or(&w.alts[0]).clone()).collect();
            found.meant = Some(meant.join(" "));
            phrase = meant.join(" ");
        }
        tracks = rank_tracks(lib, &docs, &words, words.len(), &phrase);
        (artists, _) = rank_entries(artists_all, &words, &phrase, 8, Field::Artist);
        (albums, _) = rank_entries(albums_all, &words, &phrase, 12, Field::Album);
        folders = rank_folders(lib, &words, &phrase, 8);
        // still nothing: tracks with most of the words
        if tracks.is_empty() && artists.is_empty() && albums.is_empty() && folders.is_empty() && words.len() > 1 {
            tracks = rank_tracks(lib, &docs, &words, words.len().div_ceil(2), &phrase);
            tracks.truncate(200);
        }
    }
    found.tracks = tracks.into_iter().map(|(i, _)| i).take(5000).collect();
    // related: the artists and albums of the best few tracks join their sections (after the named ones)
    let top: Vec<usize> = found.tracks.iter().take(12).copied().collect();
    let related = |all: Vec<Entry>, have: &mut Vec<Entry>, limit: usize| {
        let mut scored: Vec<(usize, Entry)> = all
            .into_iter()
            .filter(|e| !have.iter().any(|h| h.name == e.name && h.sub == e.sub))
            .filter_map(|e| {
                let n = top.iter().filter(|t| e.tracks.contains(t)).count();
                (n > 0).then_some((n, e))
            })
            .collect();
        scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.tracks.len().cmp(&a.1.tracks.len())));
        for (_, e) in scored {
            if have.len() >= limit {
                break;
            }
            have.push(e);
        }
    };
    if !top.is_empty() {
        let mut artists = artists;
        let mut albums = albums;
        related(browse::artists(lib), &mut artists, 6);
        related(browse::albums(lib), &mut albums, 8);
        found.artists = artists;
        found.albums = albums;
    } else {
        found.artists = artists;
        found.albums = albums;
    }
    found.folders = folders;
    found
}

// ---------------------------------------------------------------- lyrics index

struct LyricDoc {
    path: String,
    /// (start, the line as written, folded)
    lines: Vec<(Option<f64>, String, String)>,
}

#[derive(serde::Serialize, serde::Deserialize, Default)]
struct LyricCache {
    /// path -> (modification time, lyrics text; empty = the file has none)
    files: HashMap<String, (i64, String)>,
}

static INDEX: Mutex<Vec<LyricDoc>> = Mutex::new(Vec::new());
static BUILDING: AtomicBool = AtomicBool::new(false);
static INDEXED: Mutex<usize> = Mutex::new(0);

fn cache_file() -> std::path::PathBuf {
    crate::paths::cache_dir().join("lyrics.json")
}

fn to_doc(path: &str, text: &str) -> Option<LyricDoc> {
    if text.trim().is_empty() {
        return None;
    }
    let l = crate::lyrics::parse(text);
    let lines: Vec<(Option<f64>, String, String)> =
        l.lines.into_iter().filter(|(_, s)| !s.trim().is_empty()).map(|(t, s)| (t, s.trim().to_string(), fold(&s))).collect();
    (!lines.is_empty()).then(|| LyricDoc { path: path.to_string(), lines })
}

/// Reads the lyrics of every track once (a `.lrc` beside it, else its tags) on a background thread and keeps them
/// (`lyrics.json` in the cache), so lyric lines can be searched. Later calls only read new or changed files.
pub fn ensure_lyrics(lib: &Library, done: impl FnOnce() + Send + 'static) {
    if lib.tracks.is_empty() || *INDEXED.lock().unwrap() == lib.tracks.len() || BUILDING.swap(true, Ordering::AcqRel) {
        return;
    }
    let files: Vec<(String, i64)> = lib.tracks.iter().map(|t| (t.path.clone(), t.mtime)).collect();
    std::thread::spawn(move || {
        let mut cache: LyricCache = std::fs::read(cache_file()).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
        let wanted: HashSet<&str> = files.iter().map(|(p, _)| p.as_str()).collect();
        cache.files.retain(|p, _| wanted.contains(p.as_str()));
        let mut fresh = 0;
        for (path, mtime) in &files {
            if cache.files.get(path).is_some_and(|(m, _)| m == mtime) {
                continue;
            }
            let text = crate::lyrics::read_text(Path::new(path)).unwrap_or_default();
            cache.files.insert(path.clone(), (*mtime, text));
            fresh += 1;
            if fresh % 400 == 0 {
                let _ = std::fs::write(cache_file(), serde_json::to_vec(&cache).unwrap_or_default());
            }
        }
        if fresh > 0 {
            let _ = std::fs::write(cache_file(), serde_json::to_vec(&cache).unwrap_or_default());
        }
        let docs: Vec<LyricDoc> = cache.files.iter().filter_map(|(p, (_, t))| to_doc(p, t)).collect();
        *INDEX.lock().unwrap() = docs;
        *INDEXED.lock().unwrap() = files.len();
        BUILDING.store(false, Ordering::Release);
        done();
    });
}

/// Lines of lyrics that contain the whole query (4+ letters), one per track.
fn lyric_hits(lib: &Library, phrase: &str, limit: usize) -> Vec<LyricHit> {
    if phrase.chars().count() < 4 {
        return Vec::new();
    }
    let index = INDEX.lock().unwrap();
    if index.is_empty() {
        return Vec::new();
    }
    let by_path: HashMap<&str, usize> = lib.tracks.iter().enumerate().map(|(i, t)| (t.path.as_str(), i)).collect();
    let mut out = Vec::new();
    for d in index.iter() {
        let Some(&track) = by_path.get(d.path.as_str()) else { continue };
        if crate::browse::excluded(&d.path) {
            continue;
        }
        if let Some((at, line, _)) = d.lines.iter().find(|(_, _, f)| f.contains(phrase)) {
            out.push(LyricHit { track, line: line.clone(), at: *at });
        }
    }
    // the best copy of a song first
    out.sort_by(|a, b| lib.tracks[b.track].quality_key().cmp(&lib.tracks[a.track].quality_key()));
    out.truncate(limit);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folding() {
        assert_eq!(fold("Sigur Rós – Ágætis Byrjun"), "sigur ros agaetis byrjun");
        assert_eq!(fold("Dvořák: Symfonie č. 9"), "dvorak symfonie c 9");
        assert_eq!(fold("AC/DC"), "ac dc");
        assert_eq!(fold("Don't Stop"), "dont stop");
        assert_eq!(fold("Simon & Garfunkel"), "simon and garfunkel");
    }

    #[test]
    fn fits() {
        assert_eq!(fit("paranoid android", "android"), 1.2);
        assert_eq!(fit("paranoid android", "andr"), 1.0);
        assert_eq!(fit("paranoid android", "droid"), 0.45);
        assert_eq!(fit("paranoid android", "xy"), 0.0);
    }

    #[test]
    fn typos() {
        let d = |a: &str, b: &str| distance(&a.chars().collect::<Vec<_>>(), &b.chars().collect::<Vec<_>>(), 3);
        assert_eq!(d("radiohed", "radiohead"), 1);
        assert_eq!(d("teh", "the"), 1);
        assert_eq!(d("beatles", "beatles"), 0);
        let mut vocab = HashMap::new();
        vocab.insert("radiohead".to_string(), 10);
        vocab.insert("radio".to_string(), 3);
        assert_eq!(near_words(&vocab, "radiohed").first().map(String::as_str), Some("radiohead"));
    }

    #[test]
    fn prefixes() {
        let w = parse("artist:Björk year:1990-1999 flac");
        assert_eq!(w.len(), 3);
        assert_eq!(w[0].only, Some(Field::Artist));
        assert_eq!(w[0].alts[0], "bjork");
        assert_eq!(w[1].years, Some((1990, 1999)));
        assert_eq!(w[2].only, None);
    }
}
