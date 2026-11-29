//! Albums, artists and smart lists: pages of cards built from the library, one card per album / artist / list.
//! Opening a card shows its tracks like a folder.

use std::collections::HashMap;
use std::path::Path;

use crate::library::{Library, Track};

#[derive(Debug, Clone)]
pub struct Entry {
    pub name: String,
    /// The second line on the card (artist, number of albums, what the list holds).
    pub sub: String,
    pub tracks: Vec<usize>,
    /// The big word on a smart list's card ("Hype", "Chill"); empty for albums and artists.
    pub word: String,
}

/// The page kinds: 0 albums, 1 artists, 2 smart lists.
pub const ALBUMS: u8 = 0;
pub const ARTISTS: u8 = 1;
pub const SMART: u8 = 2;

/// Folders left out of search and the pages (sample packs and the like); set from the settings.
static EXCLUDED: std::sync::RwLock<Vec<std::path::PathBuf>> = std::sync::RwLock::new(Vec::new());

pub fn set_excluded(v: Vec<std::path::PathBuf>) {
    *EXCLUDED.write().unwrap() = v;
}

/// The file is in a folder left out of search and the pages.
pub fn excluded(path: &str) -> bool {
    let e = EXCLUDED.read().unwrap();
    !e.is_empty() && e.iter().any(|x| Path::new(path).starts_with(x))
}

pub fn excluded_dir(dir: &Path) -> bool {
    let e = EXCLUDED.read().unwrap();
    !e.is_empty() && e.iter().any(|x| dir.starts_with(x))
}

pub fn title(kind: u8) -> &'static str {
    match kind {
        ALBUMS => "Albums",
        ARTISTS => "Artists",
        _ => "Smart lists",
    }
}

fn album_artist(t: &Track) -> String {
    t.album_artist.clone().filter(|a| !a.trim().is_empty()).unwrap_or_else(|| t.display_artist())
}

fn parent(t: &Track) -> &str {
    Path::new(&t.path).parent().and_then(|p| p.to_str()).unwrap_or("")
}

/// Album order inside an album: disc, track number, then file name.
fn album_order(lib: &Library, v: &mut [usize]) {
    v.sort_by(|a, b| {
        let (x, y) = (&lib.tracks[*a], &lib.tracks[*b]);
        (x.disc_no.unwrap_or(1), x.track_no.unwrap_or(u32::MAX), x.file_name()).cmp(&(y.disc_no.unwrap_or(1), y.track_no.unwrap_or(u32::MAX), y.file_name()))
    });
}

/// Tracks with an album tag, grouped by album artist + album (an album is one release, even across disc folders).
pub fn albums(lib: &Library) -> Vec<Entry> {
    let mut groups: HashMap<(String, String), Vec<usize>> = HashMap::new();
    for (i, t) in lib.tracks.iter().enumerate() {
        if excluded(&t.path) {
            continue;
        }
        let Some(album) = t.album.as_deref().map(str::trim).filter(|a| !a.is_empty()) else { continue };
        groups.entry((album_artist(t).to_lowercase(), album.to_lowercase())).or_default().push(i);
    }
    let mut out: Vec<Entry> = groups
        .into_values()
        .map(|mut v| {
            album_order(lib, &mut v);
            let t = &lib.tracks[v[0]];
            Entry { name: t.album.clone().unwrap_or_default().trim().to_string(), sub: album_artist(t), tracks: v, word: String::new() }
        })
        .collect();
    out.sort_by_cached_key(|e| (e.sub.to_lowercase(), e.name.to_lowercase()));
    out
}

pub fn artists(lib: &Library) -> Vec<Entry> {
    let mut groups: HashMap<String, (String, Vec<usize>)> = HashMap::new();
    for (i, t) in lib.tracks.iter().enumerate() {
        if excluded(&t.path) {
            continue;
        }
        let a = album_artist(t);
        if a.trim().is_empty() {
            continue;
        }
        groups.entry(a.to_lowercase()).or_insert_with(|| (a.clone(), Vec::new())).1.push(i);
    }
    let mut out: Vec<Entry> = groups
        .into_values()
        .map(|(name, mut v)| {
            v.sort_by_cached_key(|i| {
                let t = &lib.tracks[*i];
                (t.album.clone().unwrap_or_default().to_lowercase(), t.disc_no.unwrap_or(1), t.track_no.unwrap_or(u32::MAX), t.file_name().to_string())
            });
            let albums = v.iter().filter_map(|i| lib.tracks[*i].album.clone()).collect::<std::collections::HashSet<_>>().len();
            let sub = match albums {
                0 => crate::ui::tracks_n(v.len()),
                1 => format!("1 album, {} tracks", v.len()),
                n => format!("{n} albums, {} tracks", v.len()),
            };
            Entry { name, sub, tracks: v, word: String::new() }
        })
        .collect();
    out.sort_by_cached_key(|e| e.name.to_lowercase());
    out
}

/// How energetic a track is, 0..1, from what TVIMP measures itself: tempo, loudness and the genre's usual feel.
/// (No online data: "popularity" in TVIMP is your own plays.)
pub fn energy(t: &Track) -> Option<f64> {
    let bpm = t.bpm? as f64;
    let lufs = t.lufs? as f64;
    // half-time feels: 70 BPM drum and bass is 140
    let tempo = ((bpm - 60.0) / 120.0).clamp(0.0, 1.0);
    let loud = ((lufs + 20.0) / 14.0).clamp(0.0, 1.0);
    let g = t.display_genre().unwrap_or_default().to_lowercase();
    let lift = if ["metal", "drum", "dnb", "hardstyle", "phonk", "punk", "techno", "trance", "edm", "dubstep", "electro", "dance", "house", "rock"]
        .iter()
        .any(|k| g.contains(k))
    {
        0.12
    } else if ["ambient", "classical", "acoustic", "piano", "lo-fi", "lofi", "chill", "jazz", "soundtrack", "folk", "new age"].iter().any(|k| g.contains(k)) {
        -0.15
    } else {
        0.0
    };
    Some((tempo * 0.55 + loud * 0.45 + lift).clamp(0.0, 1.0))
}

/// The day number, for lists that change once a day (Daily mix, Discover).
fn today() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() / 86_400)
}

/// A shuffle that is the same all day (`seed`), different tomorrow.
fn day_shuffle(v: &mut [usize], seed: u64) {
    let mut x = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
    for i in (1..v.len()).rev() {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        v.swap(i, (x % (i as u64 + 1)) as usize);
    }
}

/// The same song in several files (same title, first artist and length within 2 s, only the quality differs):
/// every copy points at the best one (lossless before lossy, then bit depth, rate, bitrate).
pub struct BestCopies {
    by_song: HashMap<String, Vec<(f64, usize)>>,
}

impl BestCopies {
    pub fn new(lib: &Library) -> BestCopies {
        let mut by_song: HashMap<String, Vec<(f64, usize)>> = HashMap::new();
        for (i, t) in lib.tracks.iter().enumerate() {
            let Some(d) = t.duration else { continue };
            let group = by_song.entry(song_key(t)).or_default();
            match group.iter_mut().find(|(gd, _)| (gd - d).abs() <= 2.0) {
                Some(slot) => {
                    if t.quality_key() > lib.tracks[slot.1].quality_key() {
                        slot.1 = i;
                    }
                }
                None => group.push((d, i)),
            }
        }
        BestCopies { by_song }
    }

    /// The best copy of track `i` (itself when it is the only one).
    pub fn best(&self, lib: &Library, i: usize) -> usize {
        let Some(t) = lib.tracks.get(i) else { return i };
        let Some(d) = t.duration else { return i };
        self.by_song.get(&song_key(t)).and_then(|g| g.iter().find(|(gd, _)| (gd - d).abs() <= 2.0)).map_or(i, |(_, b)| *b)
    }

    /// The list with each song once, as its best copy, in the order the songs first appear.
    pub fn dedupe(&self, lib: &Library, list: &[usize]) -> Vec<usize> {
        let mut seen = std::collections::HashSet::new();
        list.iter().map(|i| self.best(lib, *i)).filter(|b| seen.insert(*b)).collect()
    }
}

fn song_key(t: &Track) -> String {
    format!("{}|{}", t.display_title().to_lowercase().trim(), first_artist(&t.display_artist()))
}

/// The first name of an artist line ("A, B feat. C" -> "a").
fn first_artist(a: &str) -> String {
    let a = a.to_lowercase();
    a.split([',', '&', ';', '/']).next().unwrap_or("").split(" feat").next().unwrap_or("").trim().to_string()
}

/// A sample pack's file by its name: a loop, a kit, a one-shot, a stem.
fn not_a_song(title: &str) -> bool {
    let t = title.to_lowercase();
    let words: Vec<&str> = t.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).collect();
    words.iter().any(|w| ["loop", "loops", "kit", "oneshot", "stem", "stems", "sample", "samples"].contains(w))
        || t.contains("one shot")
        || t.contains("vocal chop")
}

/// Radio from a track: `n` tracks that feel like it (genre, tempo, loudness and energy, era, the same and the
/// genre's other artists), the best matches in a fresh mixed order, liked tracks favoured, tracks skipped more
/// than played left out. The seed is not in it.
pub fn radio(lib: &Library, seed: usize, n: usize, avoid: &std::collections::HashSet<usize>) -> Vec<usize> {
    let Some(s) = lib.tracks.get(seed) else { return Vec::new() };
    let stats = crate::stats::all();
    let st = |t: &Track| stats.get(&t.path).copied().unwrap_or_default();
    let genre = s.display_genre().map(|g| g.to_lowercase());
    let words: Vec<String> = genre.as_deref().unwrap_or("").split(|c: char| !c.is_alphanumeric()).filter(|w| w.len() > 2).map(str::to_string).collect();
    let artist = s.display_artist().to_lowercase();
    let year = |t: &Track| t.year.as_deref().and_then(|y| y.get(..4)).and_then(|y| y.parse::<i32>().ok());
    let (sy, se, sb, sl) = (year(s), energy(s), s.bpm.map(|b| b as f64), s.lufs.map(|l| l as f64));
    let mut scored: Vec<(f64, usize)> = (0..lib.tracks.len())
        .filter(|i| *i != seed && !avoid.contains(i))
        .filter_map(|i| {
            let t = &lib.tracks[i];
            if excluded(&t.path) || t.path == s.path {
                return None;
            }
            let e = st(t);
            if e.skips >= 3 && e.skips > e.plays {
                return None;
            }
            // loops, kits and samples (sample packs) are not songs
            if t.duration.is_some_and(|d| d < 60.0) || not_a_song(&t.display_title()) {
                return None;
            }
            let mut score = if t.display_artist().is_empty() { -1.0 } else { 0.0 };
            let g = t.display_genre().map(|g| g.to_lowercase());
            if g.is_some() && g == genre {
                score += 3.0;
            } else if let Some(g) = &g {
                score += 1.2 * words.iter().filter(|w| g.contains(w.as_str())).count().min(2) as f64;
            }
            let a = t.display_artist().to_lowercase();
            if !artist.is_empty() && a == artist {
                score += 1.5;
            }
            if let (Some(x), Some(y)) = (se, energy(t)) {
                score += 2.0 * (1.0 - (x - y).abs() * 3.0).max(0.0);
            }
            if let (Some(x), Some(y)) = (sb, t.bpm.map(|b| b as f64)) {
                // half and double time count as close
                let r = (y / x).max(x / y);
                let off = (r - 1.0).abs().min((r - 2.0).abs());
                score += 1.5 * (1.0 - off * 6.0).max(0.0);
            }
            if let (Some(x), Some(y)) = (sl, t.lufs.map(|l| l as f64)) {
                score += 0.8 * (1.0 - (x - y).abs() / 6.0).max(0.0);
            }
            if let (Some(x), Some(y)) = (sy, year(t)) {
                score += 1.0 * (1.0 - (x - y).abs() as f64 / 12.0).max(0.0);
            }
            if e.loved > 0 {
                score += 1.0;
            }
            (score > 1.5).then_some((score, i))
        })
        .collect();
    scored.sort_by(|a, b| b.0.total_cmp(&a.0));
    // the best three times as many as needed, mixed: a radio, not a ranking
    let mut pool: Vec<usize> = scored.iter().take(n * 3).map(|(_, i)| *i).collect();
    let seed_mix = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(7, |d| d.as_nanos() as u64);
    day_shuffle(&mut pool, seed_mix);
    // one artist at most a quarter of it; a song in several files once, as its best copy (never the seed's own)
    let copies = BestCopies::new(lib);
    let mut seen: std::collections::HashSet<usize> = std::collections::HashSet::from([copies.best(lib, seed)]);
    let mut per_artist: HashMap<String, usize> = HashMap::new();
    let cap = (n / 4).max(2);
    let mut out = Vec::with_capacity(n);
    for i in pool {
        let i = copies.best(lib, i);
        if !seen.insert(i) {
            continue;
        }
        let a = first_artist(&lib.tracks[i].display_artist());
        let c = per_artist.entry(a).or_default();
        if *c < cap {
            *c += 1;
            out.push(i);
            if out.len() == n {
                break;
            }
        }
    }
    out
}

/// The built-in smart lists (each capped, so a 30 000 track library stays quick). Lists that would be empty are
/// left out, so the page only shows what the library can fill.
pub fn smart(lib: &Library) -> Vec<Entry> {
    let stats = crate::stats::all();
    let st = |t: &Track| stats.get(&t.path).copied().unwrap_or_default();
    let all: Vec<usize> = (0..lib.tracks.len()).filter(|i| !excluded(&lib.tracks[*i].path)).collect();
    let pick = |filter: &dyn Fn(&Track) -> bool| -> Vec<usize> { all.iter().copied().filter(|i| filter(&lib.tracks[*i])).collect() };
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64);
    let days = |n: i64| n * 86_400;
    let en = |i: &usize| energy(&lib.tracks[*i]).unwrap_or(0.5);
    let by_energy = |v: &mut Vec<usize>, desc: bool| {
        v.sort_by(|a, b| if desc { en(b).total_cmp(&en(a)) } else { en(a).total_cmp(&en(b)) });
    };

    let mut hearts = pick(&|t| st(t).loved > 0);
    hearts.sort_by_key(|i| std::cmp::Reverse(st(&lib.tracks[*i]).loved));
    let mut recent_added = all.clone();
    recent_added.sort_by_key(|i| std::cmp::Reverse(lib.tracks[*i].mtime));
    recent_added.truncate(200);
    let mut recent_played = pick(&|t| st(t).last > 0);
    recent_played.sort_by_key(|i| std::cmp::Reverse(st(&lib.tracks[*i]).last));
    recent_played.truncate(200);
    let mut most = pick(&|t| st(t).plays > 0);
    most.sort_by_key(|i| std::cmp::Reverse(st(&lib.tracks[*i]).plays));
    most.truncate(200);
    let mut on_repeat = pick(&|t| st(t).plays >= 3 && now - st(t).last < days(14));
    on_repeat.sort_by_key(|i| std::cmp::Reverse(st(&lib.tracks[*i]).plays));
    on_repeat.truncate(100);
    let mut forgotten = pick(&|t| st(t).plays >= 3 && now - st(t).last > days(60));
    forgotten.sort_by_key(|i| std::cmp::Reverse(st(&lib.tracks[*i]).plays));
    forgotten.truncate(150);
    let mut skipped = pick(&|t| st(t).skips >= 3 && st(t).skips > st(t).plays);
    skipped.sort_by_key(|i| std::cmp::Reverse(st(&lib.tracks[*i]).skips));
    let mut never = pick(&|t| st(t).plays == 0);
    never.sort_by_key(|i| std::cmp::Reverse(lib.tracks[*i].mtime));
    never.truncate(1000);
    let mut discover = pick(&|t| st(t).plays == 0 && st(t).skips == 0);
    day_shuffle(&mut discover, today() ^ 0xd15c);
    discover.truncate(50);

    // by feel (tempo + loudness + genre)
    let mut hype = pick(&|t| energy(t).is_some_and(|e| e >= 0.72));
    by_energy(&mut hype, true);
    hype.truncate(300);
    let mut chill = pick(&|t| energy(t).is_some_and(|e| e <= 0.38));
    by_energy(&mut chill, false);
    chill.truncate(300);
    let mut workout = pick(&|t| t.bpm.is_some_and(|b| (120.0..=150.0).contains(&b)) && t.lufs.is_some_and(|l| l >= -10.0));
    workout.sort_by(|a, b| lib.tracks[*a].bpm.unwrap_or(0.0).total_cmp(&lib.tracks[*b].bpm.unwrap_or(0.0)));
    workout.truncate(300);
    let mut focus = pick(&|t| energy(t).is_some_and(|e| (0.3..=0.55).contains(&e)) && t.duration.is_some_and(|d| d >= 150.0));
    day_shuffle(&mut focus, today() ^ 0xf0c5);
    focus.truncate(200);
    let mut night = pick(&|t| t.bpm.is_some_and(|b| b < 100.0) && t.lufs.is_some_and(|l| l <= -12.0));
    by_energy(&mut night, false);
    night.truncate(200);

    // a daily mix: mostly the genres you play, some of everything else, new every day
    let mut genre_plays: HashMap<String, u32> = HashMap::new();
    for i in &all {
        let t = &lib.tracks[*i];
        if let Some(g) = t.display_genre() {
            *genre_plays.entry(g.to_lowercase()).or_default() += st(t).plays;
        }
    }
    let mut top_genres: Vec<(String, u32)> = genre_plays.into_iter().filter(|(_, n)| *n > 0).collect();
    top_genres.sort_by(|a, b| b.1.cmp(&a.1));
    top_genres.truncate(3);
    let liked = |t: &Track| t.display_genre().is_some_and(|g| top_genres.iter().any(|(x, _)| *x == g.to_lowercase()));
    let mut mix_a = pick(&|t| liked(t) && st(t).skips <= st(t).plays);
    let mut mix_b = pick(&|t| !liked(t) && st(t).skips == 0);
    day_shuffle(&mut mix_a, today());
    day_shuffle(&mut mix_b, today() ^ 0x5eed);
    // little history yet: the rest of the sixty from everything else
    let mut daily: Vec<usize> = mix_a.into_iter().take(45).collect();
    let rest = 60 - daily.len();
    daily.extend(mix_b.into_iter().take(rest));
    day_shuffle(&mut daily, today() ^ 0x77);

    let mut lossless = pick(&|t| t.lossless);
    lossless.sort_by(|a, b| lib.tracks[*b].quality_key().cmp(&lib.tracks[*a].quality_key()));
    let mut hires = pick(&|t| t.lossless && (t.bits.unwrap_or(16) > 16 || t.rate.unwrap_or(44_100) > 48_000));
    hires.sort_by(|a, b| lib.tracks[*b].quality_key().cmp(&lib.tracks[*a].quality_key()));
    let short = pick(&|t| t.duration.is_some_and(|d| d > 20.0 && d < 150.0));
    let long = pick(&|t| t.duration.is_some_and(|d| d > 360.0));
    let no_cover = pick(&|t| t.cover.is_none());
    let untagged = pick(&|t| t.title.as_deref().is_none_or(|x| x.trim().is_empty()));

    let list = |word: &str, name: &str, sub: &str, tracks: Vec<usize>| Entry { name: name.into(), sub: sub.into(), tracks, word: word.into() };
    let mut out = vec![
        list("Liked", "Liked songs", "Tracks you gave a heart, newest first", hearts),
        list("Mix", "Daily mix", "Your genres and a few others, new every day", daily),
        list("Hype", "High energy", "Fast and loud: tempo, loudness and genre", hype),
        list("Chill", "Chill", "Slow and soft", chill),
        list("Run", "Workout", "120 to 150 BPM, loud", workout),
        list("Focus", "Focus", "Even, mid-energy, no short bursts", focus),
        list("Night", "Late night", "Under 100 BPM and quiet", night),
        list("Loop", "On repeat", "Played 3+ times in the last two weeks", on_repeat),
        list("Gold", "Forgotten favourites", "Played 3+ times, then not for two months", forgotten),
        list("Find", "Discover", "Never played: fifty new picks every day", discover),
        list("New", "Recently added", "The newest files", recent_added),
        list("Last", "Recently played", "What you listened to last", recent_played),
        list("Top", "Most played", "Your most played tracks", most),
        list("Fresh", "Never played", "Not played in TVIMP yet", never),
        list("Skip", "Skipped a lot", "Skipped more often than played", skipped),
        list("Pure", "Lossless", "FLAC, ALAC, WAV and others, best first", lossless),
        list("Hi-Res", "Hi-res", "Lossless above 16 bit or 48 kHz", hires),
        list("Short", "Short and sweet", "Under two and a half minutes", short),
        list("Long", "Long listens", "Over six minutes", long),
    ];
    // a list for each big genre and decade
    let mut genres: HashMap<String, (String, Vec<usize>)> = HashMap::new();
    let mut decades: HashMap<u32, Vec<usize>> = HashMap::new();
    for i in &all {
        let t = &lib.tracks[*i];
        if let Some(g) = t.display_genre() {
            genres.entry(g.to_lowercase()).or_insert_with(|| (g.clone(), Vec::new())).1.push(*i);
        }
        if let Some(y) = t.year.as_deref().and_then(|y| y.get(..4)).and_then(|y| y.parse::<u32>().ok()).filter(|y| (1900..2100).contains(y)) {
            decades.entry(y / 10 * 10).or_default().push(*i);
        }
    }
    let mut genres: Vec<(String, Vec<usize>)> = genres.into_values().filter(|(_, v)| v.len() >= 25).collect();
    genres.sort_by(|a, b| b.1.len().cmp(&a.1.len()));
    for (g, mut v) in genres.into_iter().take(8) {
        by_energy(&mut v, true);
        let word: String = g.chars().take(6).collect();
        out.push(list(&word, &format!("{g} mix"), &format!("Every {g} track, most energetic first"), v));
    }
    let mut decades: Vec<(u32, Vec<usize>)> = decades.into_iter().filter(|(_, v)| v.len() >= 20).collect();
    decades.sort_by_key(|(d, _)| std::cmp::Reverse(*d));
    for (d, v) in decades {
        out.push(list(&format!("{}s", d % 100), &format!("The {d}s"), &format!("Released {d} to {}", d + 9), v));
    }
    out.push(list("Bare", "Without a cover", "No embedded or folder picture", no_cover));
    out.push(list("Tags", "Without tags", "No title tag: worth tagging", untagged));
    // a song kept in several files (another quality) is in a list once, as its best copy
    let copies = BestCopies::new(lib);
    for e in &mut out {
        e.tracks = copies.dedupe(lib, &e.tracks);
    }
    out.retain(|e| !e.tracks.is_empty());
    out
}

pub fn build(lib: &Library, kind: u8) -> Vec<Entry> {
    match kind {
        ALBUMS => albums(lib),
        ARTISTS => artists(lib),
        _ => smart(lib),
    }
}

/// The album's loudness (energy average of its tracks, weighted by length) for album-mode normalization; tracks
/// without an album tag use the tracks of their folder as their album.
/// The loudness of these tracks together (energy-averaged by duration): an album card already knows its tracks
/// (looking them up again through the whole library for every card took a third of a second on the Albums page).
pub fn lufs_of(lib: &Library, tracks: &[usize]) -> Option<f64> {
    let (mut energy, mut secs) = (0.0f64, 0.0f64);
    for t in tracks {
        if let Some(x) = lib.tracks.get(*t) {
            if let (Some(l), Some(d)) = (x.lufs, x.duration) {
                energy += d * 10f64.powf(l as f64 / 10.0);
                secs += d;
            }
        }
    }
    (secs > 0.0).then(|| 10.0 * (energy / secs).log10())
}

pub fn album_lufs(lib: &Library, t: usize) -> Option<f64> {
    let tr = lib.tracks.get(t)?;
    let album = tr.album.as_deref().map(|a| a.trim().to_lowercase());
    let artist = album_artist(tr).to_lowercase();
    let folder = parent(tr).to_string();
    let (mut energy, mut secs) = (0.0f64, 0.0f64);
    for x in &lib.tracks {
        let same = match &album {
            Some(a) => x.album.as_deref().map(|b| b.trim().to_lowercase()).as_ref() == Some(a) && album_artist(x).to_lowercase() == artist,
            None => x.album.is_none() && parent(x) == folder,
        };
        if !same {
            continue;
        }
        if let (Some(l), Some(d)) = (x.lufs, x.duration) {
            energy += d * 10f64.powf(l as f64 / 10.0);
            secs += d;
        }
    }
    (secs > 0.0).then(|| 10.0 * (energy / secs).log10())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(path: &str, title: &str, artist: &str, secs: f64, lossless: bool, kbps: u32) -> Track {
        Track {
            path: path.into(),
            title: Some(title.into()),
            artist: Some(artist.into()),
            duration: Some(secs),
            lossless,
            kbps: Some(kbps),
            ..Default::default()
        }
    }

    #[test]
    fn best_copy_wins() {
        let mut lib = Library::default();
        lib.set_tracks(vec![
            t("a/song.mp3", "Song", "Artist", 141.0, false, 128),
            t("b/song.flac", "Song", "Artist, Guest", 141.8, true, 900),
            t("c/song.mp3", "Song", "Artist", 141.2, false, 320),
            // same name, other length: another song (a remix)
            t("d/song-long.mp3", "Song", "Artist", 260.0, false, 128),
            t("e/other.mp3", "Other", "Artist", 141.0, false, 128),
        ]);
        let c = BestCopies::new(&lib);
        assert_eq!(c.best(&lib, 0), 1);
        assert_eq!(c.best(&lib, 2), 1);
        assert_eq!(c.best(&lib, 3), 3);
        assert_eq!(c.dedupe(&lib, &[2, 4, 0, 3, 1]), vec![1, 4, 3]);
    }
}
