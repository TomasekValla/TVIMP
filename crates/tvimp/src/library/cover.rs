//! Cover art: the embedded picture (through ffmpeg) or a cover image in the folder, turned into a small square JPEG
//! thumbnail in the covers cache. Thumbnails are named by a hash of the picture's bytes, so an album whose tracks
//! all embed the same picture stores it once.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// Thumbnail edge in pixels (cards in a 2560 px wide window are ~210 px wide).
pub const THUMB: u32 = 256;

const FOLDER_NAMES: &[&str] = &["cover", "folder", "front", "albumart", "album", "albumartsmall", "thumb"];
const IMAGE_EXT: &[&str] = &["jpg", "jpeg", "png", "webp", "bmp"];

/// 64-bit FNV-1a, as hex.
pub fn hash_hex(bytes: &[u8]) -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in bytes {
        h ^= *b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{h:016x}")
}

pub fn thumb_path(hash: &str) -> PathBuf {
    crate::paths::covers_dir().join(format!("{hash}.jpg"))
}

/// The embedded picture's bytes (stream `index`), straight out of the file.
pub fn embedded_bytes(path: &Path, index: Option<usize>) -> Option<Vec<u8>> {
    let exe = crate::sys::ffmpeg()?;
    let mut cmd = crate::sys::quiet(exe);
    let map = index.map_or("0:v:0".to_string(), |i| format!("0:{i}"));
    cmd.args(["-v", "error", "-nostdin", "-i"]).arg(path).args(["-map", &map, "-c", "copy", "-frames:v", "1", "-f", "image2pipe", "-"]);
    crate::sys::run_capture(cmd, 40 << 20).filter(|b| b.len() > 64)
}

/// Thumbnail for these picture bytes, created when missing. Returns its hash.
pub fn thumbnail(bytes: &[u8]) -> Option<String> {
    let hash = hash_hex(bytes);
    let out = thumb_path(&hash);
    if out.is_file() {
        return Some(hash);
    }
    let img = image::load_from_memory(bytes).ok()?;
    let sq = square(img, THUMB);
    let mut buf = std::io::Cursor::new(Vec::new());
    let enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut buf, 84);
    sq.to_rgb8().write_with_encoder(enc).ok()?;
    crate::paths::write_atomic(&out, buf.get_ref()).ok()?;
    Some(hash)
}

/// Centre-cropped square of `size` px.
pub fn square(img: image::DynamicImage, size: u32) -> image::DynamicImage {
    let (w, h) = (img.width(), img.height());
    let s = w.min(h).max(1);
    let cropped = img.crop_imm((w - s) / 2, (h - s) / 2, s, s);
    if s > size {
        cropped.resize_exact(size, size, image::imageops::FilterType::Triangle)
    } else {
        cropped
    }
}

/// Cover images found in folders (`cover.jpg`, `folder.png`, ...), by folder; `None` = the folder has none.
#[derive(Default)]
pub struct FolderCovers(Mutex<HashMap<PathBuf, Option<String>>>);

impl FolderCovers {
    pub fn get(&self, dir: &Path) -> Option<String> {
        if let Some(v) = self.0.lock().unwrap().get(dir) {
            return v.clone();
        }
        let found = find_folder_image(dir).and_then(|p| std::fs::read(p).ok()).and_then(|b| thumbnail(&b));
        self.0.lock().unwrap().insert(dir.to_path_buf(), found.clone());
        found
    }
}

pub fn find_folder_image(dir: &Path) -> Option<PathBuf> {
    let entries = std::fs::read_dir(dir).ok()?;
    let mut best: Option<(usize, PathBuf)> = None;
    for e in entries.flatten() {
        let p = e.path();
        let (Some(stem), Some(ext)) = (p.file_stem().and_then(|s| s.to_str()), p.extension().and_then(|s| s.to_str())) else { continue };
        if !IMAGE_EXT.iter().any(|x| x.eq_ignore_ascii_case(ext)) {
            continue;
        }
        let stem = stem.to_ascii_lowercase();
        if let Some(rank) = FOLDER_NAMES.iter().position(|n| stem == *n || stem.starts_with(&format!("{n}_")) || stem.starts_with(&format!("{n} "))) {
            if best.as_ref().is_none_or(|(r, _)| rank < *r) {
                best = Some((rank, p));
            }
        }
    }
    best.map(|(_, p)| p)
}

/// A bigger cover for the now-playing views: the embedded picture or the folder image, decoded and scaled to `size`.
pub fn large(track_path: &Path, embedded: bool, size: u32) -> Option<image::RgbaImage> {
    let bytes = if embedded { embedded_bytes(track_path, None) } else { None };
    let bytes = bytes.or_else(|| track_path.parent().and_then(find_folder_image).and_then(|p| std::fs::read(p).ok()))?;
    let img = image::load_from_memory(&bytes).ok()?;
    Some(square(img, size).to_rgba8())
}
