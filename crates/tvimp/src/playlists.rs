//! Saved playlists: plain `.m3u8` files in the config folder (other players open them too). Tracks are kept by path.

use std::path::{Path, PathBuf};

#[derive(Debug, Clone)]
pub struct Playlist {
    pub name: String,
    pub file: PathBuf,
    pub paths: Vec<String>,
}

pub fn load_all() -> Vec<Playlist> {
    let dir = crate::paths::playlists_dir();
    let mut v: Vec<Playlist> = std::fs::read_dir(&dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|e| e.to_str()).is_some_and(|e| e.eq_ignore_ascii_case("m3u8") || e.eq_ignore_ascii_case("m3u")))
        .filter_map(|p| read(&p))
        .collect();
    v.sort_by_key(|p| p.name.to_lowercase());
    v
}

pub fn read(file: &Path) -> Option<Playlist> {
    let text = std::fs::read_to_string(file).ok()?;
    let text = text.trim_start_matches('\u{feff}');
    let name = file.file_stem()?.to_string_lossy().into_owned();
    let base = file.parent().map(Path::to_path_buf).unwrap_or_default();
    let paths = text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .map(|l| {
            let p = PathBuf::from(l);
            if p.is_absolute() { p } else { base.join(p) }.to_string_lossy().into_owned()
        })
        .collect();
    Some(Playlist { name, file: file.to_path_buf(), paths })
}

pub fn save(p: &Playlist) -> std::io::Result<()> {
    let mut s = String::from("#EXTM3U\n");
    for path in &p.paths {
        s.push_str(path);
        s.push('\n');
    }
    crate::paths::write_atomic(&p.file, s.as_bytes())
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

/// Saves tracks (by path) as a new playlist.
pub fn create_with(name: &str, paths: Vec<String>) -> std::io::Result<Playlist> {
    let mut p = create(&free_name(name))?;
    p.paths = paths;
    save(&p)?;
    Ok(p)
}

/// An `.m3u` / `.m3u8` from anywhere becomes a TVIMP playlist (a copy; relative paths are resolved).
pub fn import(file: &Path) -> std::io::Result<Playlist> {
    let src = read(file).ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidData, "not a readable playlist"))?;
    create_with(&src.name, src.paths)
}

/// Writes a playlist where the user wants it (plain M3U8, absolute paths: any player opens it).
pub fn export(p: &Playlist, to: &Path) -> std::io::Result<()> {
    let mut s = String::from("#EXTM3U\n");
    for path in &p.paths {
        s.push_str(path);
        s.push('\n');
    }
    std::fs::write(to, s)
}

pub fn create(name: &str) -> std::io::Result<Playlist> {
    let file = file_for(name);
    if file.exists() {
        return Err(std::io::Error::new(std::io::ErrorKind::AlreadyExists, "a playlist with that name exists"));
    }
    let p = Playlist { name: name.trim().to_string(), file, paths: Vec::new() };
    save(&p)?;
    Ok(p)
}

/// "Add to playlist" from a context menu: a dropdown of the playlists plus "New playlist".
pub fn add_tracks_dialog(tracks: &[usize]) {
    let Some(app) = crate::ui::app() else { return };
    app.borrow_mut().open_playlist_menu(tracks.to_vec());
}
