//! Cover art: the embedded picture (through ffmpeg) or a cover image in the folder, turned into a small square JPEG
//! thumbnail in the covers cache. Thumbnails are named by a hash of the picture's bytes, so an album whose tracks
//! all embed the same picture stores it once.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::UNIX_EPOCH;

use serde::{Deserialize, Serialize};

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

/// Which file a folder's cover image is; another name, size or time means it has to be read again.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FolderImage {
    pub name: String,
    pub size: u64,
    /// Modification time (nanoseconds since the epoch).
    pub mtime: i64,
}

impl FolderImage {
    pub fn of(path: &Path) -> Option<FolderImage> {
        let md = std::fs::metadata(path).ok()?;
        let mtime = md.modified().ok().and_then(|m| m.duration_since(UNIX_EPOCH).ok()).map_or(0, |d| d.as_nanos() as i64);
        Some(FolderImage { name: path.file_name()?.to_string_lossy().into_owned(), size: md.len(), mtime })
    }
}

/// A folder image that was read, with the hash of its thumbnail (`None`: not a picture).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FolderCover {
    pub image: FolderImage,
    pub hash: Option<String>,
}

/// The cover images of the folders (`cover.jpg`, `folder.png`, ...). Each listing says which image a folder has now;
/// the thumbnails made from them are kept (in the cache file too), so only a new or changed image is read.
#[derive(Default)]
pub struct FolderCovers(Mutex<State>);

#[derive(Default)]
struct State {
    /// By folder, as last listed; `None` = the folder has no image.
    listed: HashMap<PathBuf, Option<FolderImage>>,
    read: HashMap<PathBuf, FolderCover>,
}

impl State {
    /// The thumbnail of the folder's image as listed, or `None` when it has to be read first.
    fn known(&self, dir: &Path) -> Option<Option<String>> {
        match self.listed.get(dir)? {
            None => Some(None),
            Some(image) => self.read.get(dir).filter(|r| r.image == *image).map(|r| r.hash.clone()),
        }
    }
}

impl FolderCovers {
    /// What earlier runs read (from the cache file).
    pub fn restore(&self, saved: HashMap<String, FolderCover>) {
        self.0.lock().unwrap().read = saved.into_iter().map(|(d, c)| (d.into(), c)).collect();
    }

    pub fn to_save(&self) -> HashMap<String, FolderCover> {
        self.0.lock().unwrap().read.iter().map(|(d, c)| (d.to_string_lossy().into_owned(), c.clone())).collect()
    }

    /// The folders were listed: these images are in them now.
    pub fn set_listed(&self, listed: HashMap<PathBuf, Option<FolderImage>>) {
        let mut s = self.0.lock().unwrap();
        s.read.retain(|dir, _| listed.get(dir).is_some_and(Option::is_some));
        s.listed = listed;
    }

    /// See `State::known`: never touches the disk.
    pub fn known(&self, dir: &Path) -> Option<Option<String>> {
        self.0.lock().unwrap().known(dir)
    }

    /// The image the folder's cover was made from, when there is one.
    pub fn in_use(&self, dir: &Path) -> Option<FolderImage> {
        self.0.lock().unwrap().read.get(dir).map(|r| r.image.clone())
    }

    /// The thumbnail of the folder's image, read now when it is new or changed.
    pub fn get(&self, dir: &Path) -> Option<String> {
        let image = {
            let s = self.0.lock().unwrap();
            if let Some(hash) = s.known(dir) {
                return hash;
            }
            s.listed.get(dir).cloned()
        };
        // a folder outside the library is not listed
        let image = image.unwrap_or_else(|| {
            let found = find_folder_image(dir).and_then(|p| FolderImage::of(&p));
            self.0.lock().unwrap().listed.insert(dir.to_path_buf(), found.clone());
            found
        })?;
        let bytes = std::fs::read(dir.join(&image.name));
        let mut s = self.0.lock().unwrap();
        let cover = match bytes {
            Ok(b) => {
                drop(s);
                let hash = thumbnail(&b);
                s = self.0.lock().unwrap();
                FolderCover { image, hash }
            }
            // not readable right now (another program writes it): the cover stays, and a size and time that never match
            // have the image read again at the next listing
            Err(_) => FolderCover { image: FolderImage { size: 0, mtime: 0, ..image }, hash: s.read.get(dir).and_then(|r| r.hash.clone()) },
        };
        let hash = cover.hash.clone();
        s.read.insert(dir.to_path_buf(), cover);
        hash
    }
}

/// How well a file name fits a folder's cover image (0 = best); `None` = it is not one.
pub fn image_rank(path: &Path) -> Option<usize> {
    let (stem, ext) = (path.file_stem()?.to_str()?, path.extension()?.to_str()?);
    if !IMAGE_EXT.iter().any(|x| x.eq_ignore_ascii_case(ext)) {
        return None;
    }
    let stem = stem.to_ascii_lowercase();
    FOLDER_NAMES.iter().position(|n| stem.strip_prefix(n).is_some_and(|rest| rest.is_empty() || rest.starts_with(['_', ' '])))
}

pub fn find_folder_image(dir: &Path) -> Option<PathBuf> {
    let entries = std::fs::read_dir(dir).ok()?;
    // the first of the best (`min_by_key` keeps the first)
    entries.flatten().filter_map(|e| image_rank(&e.path()).map(|r| (r, e.path()))).min_by_key(|(r, _)| *r).map(|(_, p)| p)
}

/// A bigger cover for the now-playing views: the embedded picture or the folder image, decoded and scaled to `size`.
pub fn large(track_path: &Path, embedded: bool, size: u32) -> Option<image::RgbaImage> {
    let bytes = if embedded { embedded_bytes(track_path, None) } else { None };
    let bytes = bytes.or_else(|| track_path.parent().and_then(find_folder_image).and_then(|p| std::fs::read(p).ok()))?;
    let img = image::load_from_memory(&bytes).ok()?;
    Some(square(img, size).to_rgba8())
}
