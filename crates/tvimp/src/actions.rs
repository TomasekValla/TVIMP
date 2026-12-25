//! Context-menu actions on tracks and folders, including the file operations (show in Explorer, rename, move,
//! Recycle Bin).

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;

use crate::ui::{App, MenuTarget};

fn track_path(app: &App, t: usize) -> Option<PathBuf> {
    let lib = app.scanner.shared.lib.read().unwrap();
    lib.tracks.get(t).map(|x| PathBuf::from(&x.path))
}

pub fn menu_pick(app: &Rc<RefCell<App>>, id: &str) {
    let target = app.borrow().menu_target.clone();
    match target {
        Some(MenuTarget::Track(t)) => track_action(app, t, id),
        Some(MenuTarget::Folder(f)) => folder_action(app, f, id),
        Some(MenuTarget::AddToPlaylist(tracks)) => {
            if id == "pl-new" {
                let weak = Rc::downgrade(app);
                crate::dialogs::prompt("New playlist", "Name", "", "Create", false, move |name| {
                    let Some(app) = weak.upgrade() else { return };
                    match crate::playlists::create(name.trim()) {
                        Ok(pl) => {
                            app.borrow_mut().playlists.push(pl);
                            let i = app.borrow().playlists.len() - 1;
                            app.borrow_mut().add_to_playlist(i, &tracks);
                        }
                        Err(e) => app.borrow().toast(&format!("Could not create it: {e}")),
                    }
                });
            } else if let Some(i) = id.strip_prefix("pl-").and_then(|n| n.parse::<usize>().ok()) {
                app.borrow_mut().add_to_playlist(i, &tracks);
            }
        }
        Some(MenuTarget::Sleep) => {
            if let Some(pb) = crate::player::get() {
                let mut p = pb.borrow_mut();
                match id {
                    "sl-after" => {
                        let on = !p.stop_after;
                        p.set_stop_after(on);
                    }
                    "sl-off" => p.set_sleep(0),
                    _ => {
                        if let Some(m) = id.strip_prefix("sl-").and_then(|m| m.parse::<u64>().ok()) {
                            p.set_sleep(m);
                        }
                    }
                }
            }
        }
        Some(MenuTarget::Sort) => {
            if let Some(i) = id.strip_prefix("csort-").and_then(|n| n.parse::<usize>().ok()) {
                let kind = match app.borrow().mode {
                    crate::ui::Mode::Browse(k) => Some(k),
                    _ => None,
                };
                if let Some(k) = kind {
                    if let Some(s) = crate::ui::CardSort::of(k).get(i) {
                        app.borrow_mut().set_card_sort(k, *s);
                    }
                }
            }
            if let Some(i) = id.strip_prefix("sort-").and_then(|n| n.parse::<usize>().ok()) {
                if let Some(s) = crate::ui::Sort::ALL.get(i) {
                    app.borrow_mut().set_sort(*s);
                }
            }
        }
        None => {}
    }
}

fn track_action(app: &Rc<RefCell<App>>, t: usize, id: &str) {
    let path = track_path(&app.borrow(), t);
    // the selection when the clicked track is part of it
    let all = app.borrow().menu_tracks(t);
    let paths: Vec<PathBuf> = {
        let a = app.borrow();
        all.iter().filter_map(|x| track_path(&a, *x)).collect()
    };
    let n = all.len();
    match id {
        "play" => {
            if n > 1 {
                if let Some(pb) = crate::player::get() {
                    pb.borrow_mut().play_list(all.clone(), 0, Some(false));
                }
            } else {
                crate::player::play_from_view(t);
            }
        }
        "play-next" | "queue" => {
            if let Some(pb) = crate::player::get() {
                pb.borrow_mut().enqueue(&all, id == "play-next");
            }
            let what = if n > 1 { format!("{n} tracks") } else { "It".to_string() };
            app.borrow().toast(&if id == "play-next" { format!("{what} play next") } else { format!("{what} added to the queue") });
        }
        "love" | "unlove" => {
            for p in &paths {
                crate::stats::set_loved(&p.to_string_lossy(), id == "love");
            }
            crate::player::love_changed();
            let what = if n > 1 { format!("{n} tracks") } else { "It".to_string() };
            app.borrow().toast(&if id == "love" { format!("{what} added to Liked songs") } else { format!("{what} removed from Liked songs") });
        }
        "radio" => crate::player::start_radio(t),
        "props" => crate::tags::open(app, t),
        "props-many" => crate::tags::open_many(app, &all),
        "go-album" => {
            app.borrow_mut().go_album(t);
        }
        "go-artist" => {
            if !app.borrow_mut().go_artist(t) {
                app.borrow().toast("No artist tag on this track");
            }
        }
        "reveal" => {
            if let Some(p) = path {
                let _ = opener::reveal(&p);
            }
        }
        "copy-path" => {
            if let Some(p) = path {
                crate::fileops::copy_text(&p.to_string_lossy());
                app.borrow().toast("Path copied");
            }
        }
        "rename" => {
            if let Some(p) = path {
                crate::fileops::rename_dialog(app, t, p);
            }
        }
        "move" => crate::fileops::move_to(app, paths),
        "delete" => crate::fileops::recycle(app, paths),
        "playlist" => crate::playlists::add_tracks_dialog(&all),
        "pl-remove" => {
            let mode = app.borrow().mode.clone();
            if let crate::ui::Mode::Playlist(i) = mode {
                let mut a = app.borrow_mut();
                if let Some(pl) = a.playlists.get_mut(i) {
                    for p in &paths {
                        let p = p.to_string_lossy();
                        if let Some(k) = pl.entries.iter().position(|x| x.path == p) {
                            pl.entries.remove(k);
                        }
                    }
                    let _ = crate::playlists::save(pl);
                }
                a.show_playlist(i, false);
            }
        }
        _ => {}
    }
}

fn folder_action(app: &Rc<RefCell<App>>, f: usize, id: &str) {
    let (path, all) = {
        let a = app.borrow();
        let lib = a.scanner.shared.lib.read().unwrap();
        let Some(folder) = lib.folders.get(f) else { return };
        let mut all = Vec::new();
        lib.folder_tracks_recursive(f, &mut all);
        (folder.path.clone(), all)
    };
    match id {
        "f-play" | "f-shuffle" => {
            if let Some(pb) = crate::player::get() {
                pb.borrow_mut().play_list(all, 0, (id == "f-shuffle").then_some(true));
            }
        }
        "f-queue" => {
            if let Some(pb) = crate::player::get() {
                pb.borrow_mut().enqueue(&all, false);
            }
        }
        "f-pin" => app.borrow_mut().toggle_pin(&path),
        "f-exclude" => app.borrow_mut().toggle_excluded(&path),
        "f-reveal" => {
            let _ = opener::open(&path);
        }
        "f-rescan" => {
            let a = app.borrow();
            a.scanner.rescan(a.cfg.roots.clone());
        }
        "f-remove" => app.borrow_mut().remove_root(&path),
        _ => {}
    }
}
