//! Where TVIMP keeps its files. Config (settings, playlists) roams; the library cache (metadata, cover thumbnails)
//! is machine-local. `TVIMP_CONFIG_DIR` / `TVIMP_CACHE_DIR` override both (throw-away test runs).

use std::path::PathBuf;
use std::sync::OnceLock;

fn dirs() -> Option<&'static directories::ProjectDirs> {
    static D: OnceLock<Option<directories::ProjectDirs>> = OnceLock::new();
    D.get_or_init(|| directories::ProjectDirs::from("", "TomasekValla", "TVIMP")).as_ref()
}

pub fn config_dir() -> PathBuf {
    let p = std::env::var_os("TVIMP_CONFIG_DIR")
        .map(PathBuf::from)
        .or_else(|| dirs().map(|d| d.config_dir().to_path_buf()))
        .unwrap_or_else(|| PathBuf::from("tvimp-config"));
    let _ = std::fs::create_dir_all(&p);
    p
}

pub fn cache_dir() -> PathBuf {
    let p = std::env::var_os("TVIMP_CACHE_DIR")
        .map(PathBuf::from)
        // unit tests never touch the cache of an installed TVIMP
        .or_else(|| cfg!(test).then(|| std::env::temp_dir().join(format!("tvimp-test-cache-{}", std::process::id()))))
        .or_else(|| dirs().map(|d| d.cache_dir().to_path_buf()))
        .unwrap_or_else(|| PathBuf::from("tvimp-cache"));
    let _ = std::fs::create_dir_all(&p);
    p
}

pub fn covers_dir() -> PathBuf {
    let p = cache_dir().join("covers");
    let _ = std::fs::create_dir_all(&p);
    p
}

pub fn playlists_dir() -> PathBuf {
    let p = config_dir().join("playlists");
    let _ = std::fs::create_dir_all(&p);
    p
}

/// Writes a file atomically: a temporary sibling first, then a rename over the old one.
pub fn write_atomic(path: &std::path::Path, data: &[u8]) -> std::io::Result<()> {
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, data)?;
    std::fs::rename(&tmp, path)
}
