//! Lyrics: a `.lrc` file next to the track (same name), else lyrics embedded in its tags (read with ffprobe).
//! Timed lines ("[01:23.45] text") follow the playback; plain text just shows.

use std::cell::RefCell;
use std::path::{Path, PathBuf};

use slint::{ModelRc, SharedString, VecModel};

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Lyrics {
    /// (start in seconds, text); `None` for untimed lyrics.
    pub lines: Vec<(Option<f64>, String)>,
}

impl Lyrics {
    pub fn synced(&self) -> bool {
        self.lines.iter().any(|(t, _)| t.is_some())
    }

    /// The line playing at `secs` (the last one that started), if the lyrics are timed.
    pub fn line_at(&self, secs: f64) -> Option<usize> {
        if !self.synced() {
            return None;
        }
        let mut cur = None;
        for (i, (t, _)) in self.lines.iter().enumerate() {
            match t {
                Some(t) if *t <= secs => cur = Some(i),
                Some(_) => break,
                None => {}
            }
        }
        cur
    }
}

/// "mm:ss", "mm:ss.xx" or "mm:ss:xx" inside the brackets.
fn stamp(s: &str) -> Option<f64> {
    let (m, rest) = s.split_once(':')?;
    let m: f64 = m.trim().parse().ok()?;
    let rest = rest.replacen(':', ".", 1);
    let sec: f64 = rest.trim().parse().ok()?;
    Some(m * 60.0 + sec)
}

pub fn parse(text: &str) -> Lyrics {
    let mut offset = 0.0;
    let mut timed: Vec<(f64, String)> = Vec::new();
    let mut plain: Vec<String> = Vec::new();
    for raw in text.lines() {
        let mut line = raw.trim();
        let mut stamps = Vec::new();
        while let Some(rest) = line.strip_prefix('[') {
            let Some((tag, after)) = rest.split_once(']') else { break };
            if let Some(o) = tag.strip_prefix("offset:") {
                // positive offset: the lyrics come sooner
                offset = o.trim().parse::<f64>().unwrap_or(0.0) / 1000.0;
            } else if let Some(t) = stamp(tag) {
                stamps.push(t);
            } else if tag.contains(':') {
                // [ar:], [ti:], [al:] and other header tags: not lyrics
            } else {
                break;
            }
            line = after.trim_start();
        }
        if stamps.is_empty() {
            if !raw.trim_start().starts_with('[') {
                plain.push(line.to_string());
            }
        } else {
            for t in stamps {
                timed.push((t, line.to_string()));
            }
        }
    }
    if !timed.is_empty() {
        timed.sort_by(|a, b| a.0.total_cmp(&b.0));
        return Lyrics { lines: timed.into_iter().map(|(t, s)| (Some((t - offset).max(0.0)), s)).collect() };
    }
    // untimed: drop leading and trailing empty lines
    while plain.first().is_some_and(|l| l.is_empty()) {
        plain.remove(0);
    }
    while plain.last().is_some_and(|l| l.is_empty()) {
        plain.pop();
    }
    Lyrics { lines: plain.into_iter().map(|s| (None, s)).collect() }
}

/// The lyrics text of a file (its `.lrc`, else its tags), for the search index.
pub fn read_text(path: &Path) -> Option<String> {
    sidecar(path).or_else(|| embedded(path))
}

fn sidecar(path: &Path) -> Option<String> {
    let lrc = path.with_extension("lrc");
    let bytes = std::fs::read(lrc).ok()?;
    let text = String::from_utf8_lossy(&bytes).into_owned();
    Some(text.trim_start_matches('\u{feff}').to_string())
}

/// Lyrics tags from ffprobe (LYRICS, UNSYNCEDLYRICS, lyrics-eng, ...).
fn embedded(path: &Path) -> Option<String> {
    let ffprobe = crate::sys::ffprobe()?;
    let mut cmd = crate::sys::quiet(ffprobe);
    cmd.args(["-v", "quiet", "-print_format", "json", "-show_entries", "format_tags:stream_tags"]).arg(path);
    let out = crate::sys::run_capture(cmd, 4 << 20)?;
    let v: serde_json::Value = serde_json::from_slice(&out).ok()?;
    let mut maps: Vec<&serde_json::Map<String, serde_json::Value>> = Vec::new();
    if let Some(m) = v.pointer("/format/tags").and_then(|t| t.as_object()) {
        maps.push(m);
    }
    if let Some(streams) = v.get("streams").and_then(|s| s.as_array()) {
        maps.extend(streams.iter().filter_map(|s| s.get("tags").and_then(|t| t.as_object())));
    }
    maps.iter()
        .flat_map(|m| m.iter())
        .find(|(k, v)| k.to_lowercase().contains("lyrics") && v.as_str().is_some_and(|s| !s.trim().is_empty()))
        .and_then(|(_, v)| v.as_str().map(str::to_string))
}

thread_local! {
    static CUR: RefCell<(Option<PathBuf>, Lyrics, Option<usize>)> = RefCell::new((None, Lyrics::default(), None));
}

/// A new track: look for its lyrics off the UI thread; the panel shows them when found.
pub fn track_changed(path: &str) {
    let p = PathBuf::from(path);
    CUR.with(|c| *c.borrow_mut() = (Some(p.clone()), Lyrics::default(), None));
    show(&Lyrics::default(), None);
    std::thread::spawn(move || {
        let text = sidecar(&p).or_else(|| embedded(&p));
        let lyr = text.map(|t| parse(&t)).unwrap_or_default();
        let _ = slint::invoke_from_event_loop(move || {
            let still = CUR.with(|c| c.borrow().0.as_deref() == Some(p.as_path()));
            if !still {
                return;
            }
            show(&lyr, None);
            CUR.with(|c| c.borrow_mut().1 = lyr);
        });
    });
}

fn show(l: &Lyrics, line: Option<usize>) {
    let Some(ui) = crate::ui::app().and_then(|a| a.borrow().ui.upgrade()) else { return };
    let lines: Vec<SharedString> = l.lines.iter().map(|(_, s)| SharedString::from(if s.is_empty() { "\u{00a0}" } else { s.as_str() })).collect();
    ui.set_has_lyrics(!lines.is_empty());
    ui.set_lyrics_synced(l.synced());
    ui.set_lyrics(ModelRc::new(VecModel::from(lines)));
    ui.set_lyrics_line(line.map_or(-1, |i| i as i32));
}

/// Snapshots: lyrics from a string, at a given time (no file is read or written).
pub fn preview(text: &str, secs: f64) {
    let l = parse(text);
    let line = l.line_at(secs);
    show(&l, line);
    CUR.with(|c| {
        let mut c = c.borrow_mut();
        c.1 = l;
        c.2 = line;
    });
}

/// Playback moved on: the current line follows.
pub fn tick(secs: f64) {
    let changed = CUR.with(|c| {
        let mut c = c.borrow_mut();
        let line = c.1.line_at(secs);
        (line != c.2).then(|| {
            c.2 = line;
            line
        })
    });
    if let Some(line) = changed {
        if let Some(ui) = crate::ui::app().and_then(|a| a.borrow().ui.upgrade()) {
            ui.set_lyrics_line(line.map_or(-1, |i| i as i32));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timed_lines_sorted_with_offset() {
        let l = parse("[ar:Someone]\n[offset:500]\n[00:10.00]second\n[00:05.50][00:20.00]first and again\nno stamp here");
        assert!(l.synced());
        assert_eq!(l.lines.len(), 3);
        assert_eq!(l.lines[0], (Some(5.0), "first and again".to_string()));
        assert_eq!(l.lines[1].0, Some(9.5));
        assert_eq!(l.line_at(4.0), None);
        assert_eq!(l.line_at(9.6), Some(1));
        assert_eq!(l.line_at(60.0), Some(2));
    }

    #[test]
    fn plain_text_keeps_its_lines() {
        let l = parse("\nOne\n\nTwo\n");
        assert!(!l.synced());
        assert_eq!(l.lines.iter().map(|x| x.1.as_str()).collect::<Vec<_>>(), vec!["One", "", "Two"]);
        assert_eq!(l.line_at(3.0), None);
    }
}
