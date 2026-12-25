//! File operations from the library: rename, move, Recycle Bin (always undoable, always confirmed), copy path.
//! The library is rescanned afterwards (unchanged files come from the cache, so it is quick).

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use crate::ui::App;

pub fn copy_text(text: &str) {
    if let Ok(mut cb) = arboard::Clipboard::new() {
        let _ = cb.set_text(text.to_string());
    }
}

fn rescan(app: &Rc<RefCell<App>>) {
    let a = app.borrow();
    a.scanner.rescan(a.cfg.roots.clone());
}

/// Asks for a new file name (the extension stays).
pub fn rename_dialog(app: &Rc<RefCell<App>>, _t: usize, path: PathBuf) {
    let stem = path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let ext = path.extension().map(|e| format!(".{}", e.to_string_lossy())).unwrap_or_default();
    let weak = Rc::downgrade(app);
    let after = ext.clone();
    crate::dialogs::prompt("Rename file", "The new file name. The extension stays.", &stem, "Rename", false, move |name| {
        let Some(app) = weak.upgrade() else { return };
        let name = name.trim();
        if name.is_empty() || name.contains(['\\', '/', ':', '*', '?', '"', '<', '>', '|']) {
            app.borrow().toast("That name is not allowed");
            return;
        }
        let mut target = path.with_file_name(name);
        if let Some(ext) = path.extension() {
            target.set_extension(ext);
        }
        if target.exists() {
            app.borrow().toast("A file with that name already exists");
            return;
        }
        match std::fs::rename(&path, &target) {
            Ok(()) => {
                crate::player::path_moved(&path, &target);
                app.borrow_mut().playlists_path_moved(&path, &target);
                rescan(&app);
                app.borrow().toast("Renamed");
            }
            Err(e) => app.borrow().toast(&format!("Rename failed: {e}")),
        }
    });
    crate::dialogs::suffix(&after);
}

pub fn move_to(app: &Rc<RefCell<App>>, paths: Vec<PathBuf>) {
    let Some(first) = paths.first() else { return };
    let start = first.parent().map(Path::to_path_buf).unwrap_or_default();
    let Some(dir) = rfd::FileDialog::new().set_title("Move to folder").set_directory(&start).pick_folder() else { return };
    let (mut moved, mut failed) = (0usize, Vec::new());
    for path in &paths {
        let Some(name) = path.file_name() else { continue };
        let target = dir.join(name);
        if target.exists() {
            failed.push(format!("{} (exists there)", name.to_string_lossy()));
            continue;
        }
        let result = std::fs::rename(path, &target).or_else(|_| std::fs::copy(path, &target).and_then(|_| std::fs::remove_file(path)));
        match result {
            Ok(()) => {
                crate::player::path_moved(path, &target);
                app.borrow_mut().playlists_path_moved(path, &target);
                moved += 1;
            }
            Err(e) => failed.push(format!("{} ({e})", name.to_string_lossy())),
        }
    }
    if moved > 0 {
        rescan(app);
    }
    let folder = dir.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let msg = match (moved, failed.len()) {
        (_, 0) if moved == 1 => format!("Moved to {folder}"),
        (_, 0) => format!("{moved} files moved to {folder}"),
        (0, _) => format!("Not moved: {}", failed.join(", ")),
        _ => format!("{moved} moved, not moved: {}", failed.join(", ")),
    };
    app.borrow().toast(&msg);
}

/// Sends one or more files to the Recycle Bin after one confirmation.
pub fn recycle(app: &Rc<RefCell<App>>, paths: Vec<PathBuf>) {
    if paths.is_empty() {
        return;
    }
    let what = if paths.len() == 1 {
        format!("\u{201c}{}\u{201d} goes", paths[0].file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default())
    } else {
        format!("{} files go", paths.len())
    };
    let weak = Rc::downgrade(app);
    crate::dialogs::confirm(
        &format!("Move to {}?", crate::sys::BIN),
        &format!("{what} to the {}. You can restore them from there.", crate::sys::BIN),
        &format!("Move to {}", crate::sys::BIN),
        true,
        move || {
            let Some(app) = weak.upgrade() else { return };
            let errors: Vec<String> = paths.iter().filter_map(|p| to_recycle_bin(p).err()).collect();
            rescan(&app);
            if errors.is_empty() {
                app.borrow().toast(&format!("Moved to the {}", crate::sys::BIN));
            } else {
                app.borrow().toast(&format!("Could not delete {} of them: {}", errors.len(), errors[0]));
            }
        },
    );
}

#[cfg(windows)]
fn to_recycle_bin(path: &Path) -> Result<(), String> {
    use windows::core::PCWSTR;
    use windows::Win32::UI::Shell::{SHFileOperationW, FOF_ALLOWUNDO, FOF_NOCONFIRMATION, FOF_NOERRORUI, FOF_SILENT, FO_DELETE, SHFILEOPSTRUCTW};
    use std::os::windows::ffi::OsStrExt;
    // double-NUL-terminated list of one path
    let mut from: Vec<u16> = path.as_os_str().encode_wide().collect();
    from.push(0);
    from.push(0);
    let mut op = SHFILEOPSTRUCTW {
        wFunc: FO_DELETE,
        pFrom: PCWSTR(from.as_ptr()),
        fFlags: (FOF_ALLOWUNDO | FOF_NOCONFIRMATION | FOF_SILENT | FOF_NOERRORUI).0 as u16,
        ..Default::default()
    };
    let r = unsafe { SHFileOperationW(&mut op) };
    if r != 0 || op.fAnyOperationsAborted.as_bool() {
        return Err(format!("error {r}"));
    }
    Ok(())
}

#[cfg(not(windows))]
fn to_recycle_bin(path: &Path) -> Result<(), String> {
    crate::desktop::trash(path)
}
