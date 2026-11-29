//! Cover thumbnails for the UI: decoded on four background threads, turned into `slint::Image`s on the UI thread and
//! kept in a big LRU (memory is there to keep every page instant). After the library loads, all its
//! covers are read ahead quietly (`preload`), so no page waits for its pictures.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::mpsc::{self, Sender};

use slint::{Image, Rgba8Pixel, SharedPixelBuffer};

/// Thumbnails kept decoded (256 px, ~256 KB each: about 1 GB at most).
const CAPACITY: usize = 4000;

pub struct CoverCache {
    images: HashMap<String, Image>,
    order: VecDeque<String>,
    pending: HashSet<String>,
    missing: HashSet<String>,
    /// read ahead, not asked for by anything on screen: their arrival tells nobody
    quiet: HashSet<String>,
    tx: Sender<String>,
}

/// Called on the UI thread with each hash whose image just arrived.
pub type OnLoaded = fn(&str);

impl CoverCache {
    pub fn new(on_loaded: OnLoaded) -> Self {
        let (tx, rx) = mpsc::channel::<String>();
        let rx = std::sync::Arc::new(std::sync::Mutex::new(rx));
        for n in 0..4 {
            let rx = rx.clone();
            let _ = std::thread::Builder::new().name(format!("cover-{n}")).spawn(move || {
                crate::sys::below_normal_thread();
                loop {
                let hash = match rx.lock().unwrap().recv() {
                    Ok(h) => h,
                    Err(_) => return,
                };
                let path = crate::library::cover::thumb_path(&hash);
                let buf = image::open(&path).ok().map(|img| {
                    let rgba = img.to_rgba8();
                    SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(rgba.as_raw(), rgba.width(), rgba.height())
                });
                let _ = slint::invoke_from_event_loop(move || {
                    crate::scroll::trace(10);
                    // the callback runs after the cache is released (it may ask the cache again)
                    if crate::ui::with_covers(|c| c.arrived(hash.clone(), buf)) == Some(true) {
                        on_loaded(&hash);
                    }
                    crate::scroll::trace(11);
                });
                }
            });
        }
        CoverCache { images: HashMap::new(), order: VecDeque::new(), pending: HashSet::new(), missing: HashSet::new(), quiet: HashSet::new(), tx }
    }

    /// The image when it is loaded; otherwise starts loading it and returns `None`.
    pub fn get(&mut self, hash: &str) -> Option<Image> {
        if let Some(img) = self.images.get(hash) {
            return Some(img.clone());
        }
        // asked for now: its arrival is announced even if it was being read ahead
        self.quiet.remove(hash);
        if !self.pending.contains(hash) && !self.missing.contains(hash) {
            self.pending.insert(hash.to_string());
            let _ = self.tx.send(hash.to_string());
        }
        None
    }

    /// Reads these covers ahead without anyone waiting for them (up to the cache's size).
    pub fn preload<'a>(&mut self, hashes: impl IntoIterator<Item = &'a str>) {
        for h in hashes {
            if self.images.len() + self.pending.len() >= CAPACITY {
                break;
            }
            if self.images.contains_key(h) || self.pending.contains(h) || self.missing.contains(h) {
                continue;
            }
            self.pending.insert(h.to_string());
            self.quiet.insert(h.to_string());
            let _ = self.tx.send(h.to_string());
        }
    }

    fn arrived(&mut self, hash: String, buf: Option<SharedPixelBuffer<Rgba8Pixel>>) -> bool {
        self.pending.remove(&hash);
        let quiet = self.quiet.remove(&hash);
        match buf {
            Some(b) => {
                self.images.insert(hash.clone(), Image::from_rgba8(b));
                self.order.push_back(hash.clone());
                while self.order.len() > CAPACITY {
                    if let Some(old) = self.order.pop_front() {
                        self.images.remove(&old);
                    }
                }
                !quiet
            }
            None => {
                self.missing.insert(hash);
                false
            }
        }
    }
}
