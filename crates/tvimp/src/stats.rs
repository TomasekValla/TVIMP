//! Play history: how often and when each track was played or skipped, by path, in `stats.json` in the config folder.
//! A play counts once a track got through half its length or four minutes (the usual scrobbling rule).

use std::cell::RefCell;
use std::collections::HashMap;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
pub struct Entry {
    #[serde(default)]
    pub plays: u32,
    #[serde(default)]
    pub skips: u32,
    /// Last play, seconds since the epoch (0 = never).
    #[serde(default)]
    pub last: i64,
    /// In Liked songs since (seconds since the epoch; 0 = not liked).
    #[serde(default, skip_serializing_if = "is_zero")]
    pub loved: i64,
}

fn is_zero(v: &i64) -> bool {
    *v == 0
}

thread_local! {
    static STATS: RefCell<Option<HashMap<String, Entry>>> = const { RefCell::new(None) };
}

fn file() -> std::path::PathBuf {
    crate::paths::config_dir().join("stats.json")
}

fn with<R>(f: impl FnOnce(&mut HashMap<String, Entry>) -> R) -> R {
    STATS.with(|s| {
        let mut s = s.borrow_mut();
        let map = s.get_or_insert_with(|| {
            std::fs::read_to_string(file())
                .ok()
                .and_then(|t| serde_json::from_str(t.trim_start_matches('\u{feff}')).ok())
                .unwrap_or_default()
        });
        f(map)
    })
}

/// Seconds since 1970.
pub fn now_secs() -> u64 {
    now().max(0) as u64
}

fn now() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)
}

pub fn get(path: &str) -> Entry {
    with(|m| m.get(path).copied().unwrap_or_default())
}

/// Every path with its entry (for the smart lists).
pub fn all() -> HashMap<String, Entry> {
    with(|m| m.clone())
}

pub fn played(path: &str) {
    with(|m| {
        let e = m.entry(path.to_string()).or_default();
        e.plays += 1;
        e.last = now();
    });
    save();
}

pub fn loved(path: &str) -> bool {
    with(|m| m.get(path).is_some_and(|e| e.loved > 0))
}

/// Puts the track into Liked songs (or takes it out).
pub fn set_loved(path: &str, on: bool) {
    with(|m| {
        let e = m.entry(path.to_string()).or_default();
        e.loved = if on { now().max(1) } else { 0 };
    });
    save();
}

pub fn skipped(path: &str) {
    with(|m| m.entry(path.to_string()).or_default().skips += 1);
}

/// A file was renamed or moved: its history goes with it.
pub fn moved(from: &str, to: &str) {
    with(|m| {
        if let Some(e) = m.remove(from) {
            m.insert(to.to_string(), e);
        }
    });
}

pub fn save() {
    let data = with(|m| serde_json::to_vec(m).ok());
    if let Some(d) = data {
        let _ = crate::paths::write_atomic(&file(), &d);
    }
}
