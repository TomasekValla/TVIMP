//! "Properties and tags": the file's details and its editable tags, for one track or many at once (a field that
//! differs between them stays empty and keeps each file's own value unless something is typed into it). Tags are
//! written with ffmpeg (streams copied, nothing re-encoded) into a temporary file next to the original, which then
//! replaces it.

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use slint::{ComponentHandle, Model, ModelRc, VecModel};

use crate::library::Track;
use crate::ui::App;
use crate::{PropField, PropInfo};

thread_local! {
    static EDIT: RefCell<Option<Edit>> = const { RefCell::new(None) };
}

struct Edit {
    paths: Vec<PathBuf>,
    /// (ffmpeg metadata key, original value, the files differ in it)
    keys: Vec<(&'static str, String, bool)>,
    fields: Rc<VecModel<PropField>>,
}

fn field(key: &str, label: &str, value: Option<String>) -> PropField {
    PropField { key: key.into(), label: label.into(), value: value.unwrap_or_default().into(), hint: Default::default() }
}

fn info(label: &str, value: String) -> Option<PropInfo> {
    (!value.trim().is_empty()).then(|| PropInfo { label: label.into(), value: value.into() })
}

pub fn open(app: &Rc<RefCell<App>>, t: usize) {
    let track: Option<Track> = {
        let a = app.borrow();
        let lib = a.scanner.shared.lib.read().unwrap();
        lib.tracks.get(t).cloned()
    };
    let Some(tr) = track else { return };
    let Some(ui) = app.borrow().ui.upgrade() else { return };
    let num = |v: Option<u32>| v.map(|n| n.to_string());
    let fields = vec![
        PropField { hint: "Empty: the file name shows".to_string().into(), ..field("title", "Title", tr.title.clone()) },
        field("artist", "Artist", tr.artist.clone()),
        field("album", "Album", tr.album.clone()),
        field("album_artist", "Album artist", tr.album_artist.clone()),
        field("genre", "Genre", tr.genre.clone()),
        field("date", "Year", tr.year.clone()),
        field("track", "Track", num(tr.track_no)),
        field("disc", "Disc", num(tr.disc_no)),
    ];
    let keys = fields.iter().map(|f| (key_static(&f.key), f.value.to_string(), false)).collect();
    let b = tr.badges();
    let format = [b.codec.0.clone(), b.bits.0.clone(), b.rate.0.clone(), tr.channels.map(|c| format!("{c} ch")).unwrap_or_default()]
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("  \u{00b7}  ");
    let p = Path::new(&tr.path);
    let infos: Vec<PropInfo> = [
        info("File", p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()),
        info("Folder", p.parent().map(|d| d.to_string_lossy().into_owned()).unwrap_or_default()),
        info("Format", format),
        info("Bitrate", tr.kbps.map(|k| format!("{k} kbps")).unwrap_or_default()),
        info("Size", crate::library::fmt_size(tr.size)),
        info("Length", tr.duration.map(crate::library::fmt_duration).unwrap_or_default()),
        info("Loudness", tr.lufs.map(|l| format!("{l:.1} LUFS")).unwrap_or_default()),
        info("Tempo", tr.bpm.map(|v| format!("{v:.0} BPM")).unwrap_or_default()),
        info("ISRC", tr.isrc.clone().unwrap_or_default()),
        info("MusicBrainz", tr.mb_recording.clone().unwrap_or_default()),
    ]
    .into_iter()
    .flatten()
    .collect();
    let model = Rc::new(VecModel::from(fields));
    ui.set_props_title(tr.display_title().into());
    ui.set_props_fields(ModelRc::from(model.clone()));
    ui.set_props_info(ModelRc::new(VecModel::from(infos)));
    ui.set_props_busy(false);
    ui.set_props_open(true);
    EDIT.with(|e| *e.borrow_mut() = Some(Edit { paths: vec![PathBuf::from(&tr.path)], keys, fields: model }));
}

/// Tags of several tracks at once: the fields they share (no title or track number, those belong to each file).
pub fn open_many(app: &Rc<RefCell<App>>, tracks: &[usize]) {
    let list: Vec<Track> = {
        let a = app.borrow();
        let lib = a.scanner.shared.lib.read().unwrap();
        tracks.iter().filter_map(|t| lib.tracks.get(*t).cloned()).collect()
    };
    if list.len() < 2 {
        if let Some(t) = tracks.first() {
            open(app, *t);
        }
        return;
    }
    let Some(ui) = app.borrow().ui.upgrade() else { return };
    // the value all of them have, or None when they differ
    let common = |get: &dyn Fn(&Track) -> Option<String>| -> Option<String> {
        let first = get(&list[0]).unwrap_or_default();
        list.iter().all(|t| get(t).unwrap_or_default() == first).then_some(first)
    };
    let num = |v: Option<u32>| v.map(|n| n.to_string());
    let specs: [(&str, &str, Option<String>); 6] = [
        ("artist", "Artist", common(&|t| t.artist.clone())),
        ("album", "Album", common(&|t| t.album.clone())),
        ("album_artist", "Album artist", common(&|t| t.album_artist.clone())),
        ("genre", "Genre", common(&|t| t.genre.clone())),
        ("date", "Year", common(&|t| t.year.clone())),
        ("disc", "Disc", common(&|t| num(t.disc_no))),
    ];
    let mut keys = Vec::new();
    let mut fields = Vec::new();
    for (key, label, value) in specs {
        let mixed = value.is_none();
        keys.push((key_static(key), value.clone().unwrap_or_default(), mixed));
        let mut f = field(key, label, value);
        if mixed {
            f.hint = "Mixed: type one value for all".to_string().into();
        }
        fields.push(f);
    }
    let folders: std::collections::HashSet<&Path> = list.iter().filter_map(|t| Path::new(&t.path).parent()).collect();
    let infos: Vec<PropInfo> = [
        info("Files", list.len().to_string()),
        info("Folders", if folders.len() == 1 { folders.iter().next().map(|d| d.to_string_lossy().into_owned()).unwrap_or_default() } else { format!("{} folders", folders.len()) }),
        info("Size", crate::library::fmt_size(list.iter().map(|t| t.size).sum())),
        info("Length", crate::library::fmt_duration(list.iter().filter_map(|t| t.duration).sum())),
    ]
    .into_iter()
    .flatten()
    .collect();
    let model = Rc::new(VecModel::from(fields));
    ui.set_props_title(format!("{} tracks", list.len()).into());
    ui.set_props_fields(ModelRc::from(model.clone()));
    ui.set_props_info(ModelRc::new(VecModel::from(infos)));
    ui.set_props_busy(false);
    ui.set_props_open(true);
    let paths = list.iter().map(|t| PathBuf::from(&t.path)).collect();
    EDIT.with(|e| *e.borrow_mut() = Some(Edit { paths, keys, fields: model }));
}

fn key_static(k: &str) -> &'static str {
    match k {
        "title" => "title",
        "artist" => "artist",
        "album" => "album",
        "album_artist" => "album_artist",
        "genre" => "genre",
        "date" => "date",
        "track" => "track",
        _ => "disc",
    }
}

pub fn wire(ui: &crate::MainWindow) {
    ui.on_props_edit(|i, text| {
        EDIT.with(|e| {
            if let Some(ed) = e.borrow().as_ref() {
                if let Some(mut f) = ed.fields.row_data(i as usize) {
                    f.value = text;
                    ed.fields.set_row_data(i as usize, f);
                }
            }
        });
    });
    ui.on_props_close(|| {
        if let Some(ui) = crate::ui::app().and_then(|a| a.borrow().ui.upgrade()) {
            ui.set_props_open(false);
        }
        EDIT.with(|e| *e.borrow_mut() = None);
    });
    ui.on_props_save(save);
}

fn save() {
    let Some((paths, changes)) = EDIT.with(|e| {
        let e = e.borrow();
        let ed = e.as_ref()?;
        let values: Vec<String> = (0..ed.keys.len()).map(|i| ed.fields.row_data(i).map(|f| f.value.to_string()).unwrap_or_default()).collect();
        let changes = diff(&ed.keys, &values);
        Some((ed.paths.clone(), changes))
    }) else {
        return;
    };
    let Some(app) = crate::ui::app() else { return };
    let Some(ui) = app.borrow().ui.upgrade() else { return };
    if changes.is_empty() {
        ui.set_props_open(false);
        return;
    }
    let Some(ffmpeg) = crate::sys::ffmpeg().cloned() else {
        app.borrow().toast("ffmpeg was not found, so tags cannot be written");
        return;
    };
    ui.set_props_busy(true);
    let weak = ui.as_weak();
    std::thread::spawn(move || {
        let n = paths.len();
        let mut failed: Vec<String> = Vec::new();
        for path in &paths {
            if let Err(e) = write_tags(&ffmpeg, path, &changes) {
                failed.push(format!("{}: {e}", path.file_name().map(|f| f.to_string_lossy().into_owned()).unwrap_or_default()));
            }
        }
        let result = match failed.len() {
            0 => Ok(n),
            f if f == n && n == 1 => Err(failed.remove(0).split_once(": ").map(|(_, e)| e.to_string()).unwrap_or_default()),
            f => Err(format!("{f} of {n} files kept their old tags ({})", failed[0])),
        };
        let _ = slint::invoke_from_event_loop(move || {
            let Some(ui) = weak.upgrade() else { return };
            ui.set_props_busy(false);
            let Some(app) = crate::ui::app() else { return };
            match result {
                Ok(n) => {
                    ui.set_props_open(false);
                    let a = app.borrow();
                    a.scanner.rescan(a.cfg.roots.clone());
                    a.toast(&if n == 1 { "Tags saved".to_string() } else { format!("Tags saved in {n} files") });
                }
                Err(e) => app.borrow().toast(&format!("Tags not saved: {e}")),
            }
        });
    });
}

/// What to write: the fields whose text changed. A field the files differ in changes only when something was typed
/// into it (left empty, each file keeps its own value).
fn diff(keys: &[(&'static str, String, bool)], values: &[String]) -> Vec<(&'static str, String)> {
    keys.iter()
        .zip(values)
        .filter_map(|((k, old, mixed), new)| {
            let new = new.trim().to_string();
            let changed = if *mixed { !new.is_empty() } else { new != old.trim() };
            changed.then_some((*k, new))
        })
        .collect()
}

/// Copies every stream into a temporary file with the new tags, then puts it in place of the original.
fn write_tags(ffmpeg: &Path, path: &Path, changes: &[(&str, String)]) -> Result<(), String> {
    let ext = path.extension().map(|e| e.to_string_lossy().into_owned()).unwrap_or_default();
    let stem = path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let tmp = path.with_file_name(format!("{stem}.tvimp-tags.{ext}"));
    let mut cmd = crate::sys::quiet(ffmpeg);
    cmd.args(["-hide_banner", "-loglevel", "error", "-y", "-i"]).arg(path).args(["-map", "0", "-c", "copy", "-map_metadata", "0"]);
    for (k, v) in changes {
        cmd.arg("-metadata").arg(format!("{k}={v}"));
    }
    if ext.eq_ignore_ascii_case("mp3") {
        cmd.args(["-id3v2_version", "3"]);
    }
    cmd.arg(&tmp);
    let out = cmd.output().map_err(|e| e.to_string())?;
    if !out.status.success() {
        let _ = std::fs::remove_file(&tmp);
        let err = String::from_utf8_lossy(&out.stderr).lines().last().unwrap_or("ffmpeg failed").to_string();
        return Err(err);
    }
    // the new file must hold about as much audio as the old one before it replaces it
    let (old, new) = (std::fs::metadata(path).map(|m| m.len()).unwrap_or(0), std::fs::metadata(&tmp).map(|m| m.len()).unwrap_or(0));
    if new < old / 2 {
        let _ = std::fs::remove_file(&tmp);
        return Err("the rewritten file came out too small, the original was kept".into());
    }
    std::fs::rename(&tmp, path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        e.to_string()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mixed_fields_change_only_when_typed() {
        let keys = vec![("artist", "A".to_string(), false), ("album", String::new(), true), ("genre", String::new(), true), ("date", "2020".to_string(), false)];
        let values = vec!["A".to_string(), "".to_string(), "Phonk".to_string(), "".to_string()];
        assert_eq!(diff(&keys, &values), vec![("genre", "Phonk".to_string()), ("date", String::new())]);
    }

    /// A tag written into two files with the real ffmpeg (skipped when it is not installed).
    #[test]
    fn writes_tags_into_files() {
        let (Some(ffmpeg), Some(ffprobe)) = (crate::sys::ffmpeg().cloned(), crate::sys::ffprobe().cloned()) else { return };
        let dir = std::env::temp_dir().join(format!("tvimp-tags-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        for name in ["a.flac", "b.flac"] {
            let p = dir.join(name);
            let ok = std::process::Command::new(&ffmpeg)
                .args(["-hide_banner", "-loglevel", "error", "-y", "-f", "lavfi", "-i", "sine=frequency=440:duration=1", "-metadata", "album=Old"])
                .arg(&p)
                .status()
                .is_ok_and(|s| s.success());
            assert!(ok, "make {name}");
            write_tags(&ffmpeg, &p, &[("album", "New album".to_string()), ("genre", "Test".to_string())]).unwrap();
            let out = std::process::Command::new(&ffprobe).args(["-v", "error", "-show_entries", "format_tags", "-of", "default=nw=1"]).arg(&p).output().unwrap();
            let text = String::from_utf8_lossy(&out.stdout).to_lowercase();
            assert!(text.contains("album=new album") && text.contains("genre=test"), "{text}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
