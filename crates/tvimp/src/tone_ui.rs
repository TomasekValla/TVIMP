//! The preamp, headphone and dynamics cards (ui/tone.slint): shows the tone and turns clicks into changes. Edits of
//! a profile go straight to its file, a moment after the last one.

use std::cell::{Cell, RefCell};
use std::time::Duration;

use slint::{ComponentHandle, Model, ModelRc, VecModel};
use tvimp_audio::dsp::{Band, EqKind, Meters, Params, MAX_CORRECTION};

use crate::audio_eq as eqm;
use crate::sound;
use crate::tone::{self, Profile, Tone};
use crate::{Deck, HpChip, HpFilter, HpLine, MainWindow, ToneNum, ToneUi};

const LEV_PRESETS: [(f64, f64); 3] = [(35.0, 6.0), (60.0, 9.0), (90.0, 14.0)];
/// threshold, ratio, knee, attack, release, make-up
const COMP_PRESETS: [[f64; 6]; 3] = [[-20.0, 1.8, 10.0, 20.0, 220.0, 2.0], [-24.0, 2.5, 8.0, 12.0, 180.0, 4.0], [-30.0, 4.0, 6.0, 6.0, 140.0, 8.0]];
const COMP_RANGE: [(f64, f64); 6] = [(-60.0, 0.0), (1.0, 20.0), (0.0, 30.0), (0.1, 200.0), (10.0, 2000.0), (0.0, 24.0)];

thread_local! {
    static WIDTH: Cell<f32> = const { Cell::new(560.0) };
    static SAVE: RefCell<Option<slint::Timer>> = const { RefCell::new(None) };
    /// The shape menu was opened for this filter (the EQ's bands use the same menu).
    static MENU_ROW: Cell<Option<usize>> = const { Cell::new(None) };
}

fn window() -> Option<MainWindow> {
    crate::ui::app().and_then(|a| a.borrow().ui.upgrade())
}

fn trim(v: f64, digits: usize) -> String {
    let s = format!("{v:.digits$}");
    let s = if s.contains('.') { s.trim_end_matches('0').trim_end_matches('.').to_string() } else { s };
    if s == "-0" { "0".into() } else { s }
}

fn signed(v: f64) -> String {
    let s = trim(v, 2);
    if v > 0.0 && s != "0" { format!("+{s}") } else { s.replace('-', "\u{2212}") }
}

fn signed1(v: f64) -> String {
    signed((v * 10.0).round() / 10.0)
}

fn number(t: &str) -> Option<f64> {
    let t = t.trim().replace('\u{2212}', "-").replace(',', ".").replace(' ', "").to_lowercase();
    let (t, k) = match t.strip_suffix("khz").or(t.strip_suffix('k')) {
        Some(x) => (x.to_string(), 1000.0),
        None => (t.trim_end_matches(|c: char| c.is_alphabetic() || c == '%').to_string(), 1.0),
    };
    t.parse::<f64>().ok().filter(|v| v.is_finite()).map(|v| v * k)
}

fn set_model<T: Clone + PartialEq + 'static>(current: ModelRc<T>, rows: Vec<T>, set: impl FnOnce(ModelRc<T>)) {
    if let Some(vm) = current.as_any().downcast_ref::<VecModel<T>>().filter(|vm| vm.row_count() == rows.len()) {
        // row by row: a new model would rebuild the rows and take the focus from a field
        for (i, r) in rows.into_iter().enumerate() {
            if vm.row_data(i).as_ref() != Some(&r) {
                vm.set_row_data(i, r);
            }
        }
        return;
    }
    set(ModelRc::new(VecModel::from(rows)));
}

fn active(list: &[Profile], t: &Tone) -> Option<Profile> {
    tone::find(list, &t.hp_profile).cloned()
}

/// Everything in the cards, from the settings and the profiles.
pub fn show() {
    let Some(ui) = window() else { return };
    let u = ui.global::<ToneUi>();
    let t = sound::tone_now();
    let (list, bad) = sound::profiles();
    let hp = active(&list, &t);
    let rate = sound::rate();
    let mut p = sound::state().map(|s| s.params(&list, rate)).unwrap_or_default();

    u.set_preamp_auto(t.preamp_auto);
    u.set_preamp_db(if t.preamp_auto { p.preamp_db } else { t.preamp_db } as f32);
    u.set_preamp_text(format!("{} dB", signed1(if t.preamp_auto { p.preamp_db } else { t.preamp_db })).into());
    let peak = tvimp_audio::dsp::tone_peak_db(&p, rate);
    let own = if t.preamp_auto { 0.0 } else { p.preamp_db - t.preamp_db };
    let missing = peak + p.preamp_db;
    let mut note = if t.preamp_auto {
        if peak < 0.05 { "Nothing is boosted, so nothing needs room. It follows by itself.".to_string() } else { format!("Makes room for the highest boost ({} dB) by itself.", signed1(peak)) }
    } else if missing > 0.05 {
        format!("The EQ boosts up to {} dB: at full volume loud peaks can hit the limiter. Auto makes exactly enough room.", signed1(peak))
    } else if peak > 0.05 {
        format!("Enough room for the highest boost ({} dB).", signed1(peak))
    } else {
        "Turns the music down before the EQ, so boosts have room.".to_string()
    };
    if own.abs() > 0.005 {
        note.push_str(&format!(" With the headphone profile's own preamp it is {} dB.", signed1(p.preamp_db)));
    }
    u.set_preamp_warn(!t.preamp_auto && missing > 0.05);
    u.set_preamp_note(note.into());

    u.set_hp_on(t.hp_on);
    u.set_hp_chosen(hp.is_some());
    u.set_hp_lines(ModelRc::new(VecModel::from(lines(&list, hp.as_ref().map(|h| h.id.as_str())))));
    u.set_hp_problem(
        if !bad.is_empty() {
            bad.join("\n")
        } else if hp.is_none() && !t.hp_profile.is_empty() {
            format!("The profile \"{}\" is no longer in the folder.", t.hp_profile)
        } else {
            String::new()
        }
        .into(),
    );
    if let Some(h) = &hp {
        u.set_hp_name(h.name.clone().into());
        u.set_hp_note(h.note.clone().into());
        u.set_hp_preamp(h.preamp.map_or("auto".to_string(), signed).into());
        let rows = h
            .filters
            .iter()
            .map(|b| HpFilter {
                on: b.on,
                kind: eqm::TYPES.iter().find(|x| x.0 == b.kind).map_or("", |x| x.1).into(),
                icon: eqm::icon(b.kind).into(),
                freq: trim(b.freq, 1).into(),
                gain: if tone::has_gain(b.kind) { signed(b.gain) } else { "\u{2013}".into() }.into(),
                q: trim(b.q, 3).into(),
                has_gain: tone::has_gain(b.kind),
            })
            .collect();
        set_model(u.get_hp_filters(), rows, |m| u.set_hp_filters(m));
    }

    u.set_lev_on(t.lev_on);
    u.set_lev_preset(LEV_PRESETS.iter().position(|x| *x == (t.lev_strength, t.lev_range)).map_or(-1, |i| i as i32));
    let num = |label: &str, unit: &str, v: f64| ToneNum { label: label.into(), unit: unit.into(), value: trim(v, 1).replace('-', "\u{2212}").into() };
    set_model(u.get_lev_nums(), vec![num("STRENGTH", "%", t.lev_strength), num("AT MOST", "dB", t.lev_range)], |m| u.set_lev_nums(m));
    u.set_comp_on(t.comp_on);
    let c = [t.comp_threshold, t.comp_ratio, t.comp_knee, t.comp_attack, t.comp_release, t.comp_makeup];
    u.set_comp_preset(COMP_PRESETS.iter().position(|x| *x == c).map_or(-1, |i| i as i32));
    let labels = [("THRESHOLD", "dB"), ("RATIO", ": 1"), ("KNEE", "dB"), ("ATTACK", "ms"), ("RELEASE", "ms"), ("MAKE-UP", "dB")];
    set_model(u.get_comp_nums(), labels.iter().zip(c).map(|((l, un), v)| num(l, un, v)).collect(), |m| u.set_comp_nums(m));
    if !t.lev_on {
        u.set_lev_now("".into());
    }
    if !t.comp_on {
        u.set_comp_now("".into());
    }

    crate::dyn_graph::update();

    // the profile's own curve in the EQ graph, and the white line with it
    let d = ui.global::<Deck>();
    p.eq_bypass = true;
    let shown = t.hp_on && hp.as_ref().is_some_and(|h| h.filters.iter().any(|b| b.on));
    sound::show_correction(&d, if shown { Some(curve(&p, rate)) } else { None });
}

fn curve(p: &Params, rate: f64) -> Vec<f64> {
    (0..eqm::POINTS).map(|k| tvimp_audio::dsp::tone_response_db(p, eqm::freq_at(k), rate)).collect()
}

/// The profile chips in rows as wide as the card (about 6.9 px a letter plus the chip's padding).
fn lines(list: &[Profile], active: Option<&str>) -> Vec<HpLine> {
    let room = WIDTH.get() - 40.0;
    let mut out: Vec<Vec<HpChip>> = Vec::new();
    let mut used = 0.0;
    for (i, p) in list.iter().enumerate() {
        let mut name = p.name.clone();
        if name.chars().count() > 34 {
            name = format!("{}\u{2026}", name.chars().take(33).collect::<String>().trim_end());
        }
        let w = 34.0 + 6.9 * name.chars().count() as f32;
        if out.is_empty() || used + w > room {
            out.push(Vec::new());
            used = 0.0;
        }
        used += w;
        out.last_mut().unwrap().push(HpChip { index: i as i32, name: name.into(), active: active == Some(p.id.as_str()) });
    }
    out.into_iter().map(|c| HpLine { chips: ModelRc::new(VecModel::from(c)) }).collect()
}

/// What the dynamics do right now (asked a few times a second while the full screen shows them).
pub fn meters(m: Meters) {
    let Some(ui) = window() else { return };
    let u = ui.global::<ToneUi>();
    let text = |v: f64| if v.abs() < 0.05 { "0 dB".to_string() } else { format!("{}{:.1} dB", if v > 0.0 { "+" } else { "\u{2212}" }, v.abs()) };
    if u.get_lev_on() {
        u.set_lev_now(text(m.level_db).into());
    }
    if u.get_comp_on() {
        u.set_comp_now(text(m.comp_db).into());
    }
}

// ── profile edits ──

/// Changes the chosen profile now and writes its file a moment later.
fn edit(f: impl FnOnce(&mut Profile)) {
    let Some(s) = sound::get() else { return };
    let id = sound::tone_now().hp_profile;
    {
        let mut sb = s.borrow_mut();
        let Some(p) = sb.profiles.iter_mut().find(|p| p.id == id) else { return };
        f(p);
    }
    show();
    sound::refresh();
    let t = slint::Timer::default();
    t.start(slint::TimerMode::SingleShot, Duration::from_millis(400), flush);
    SAVE.with(|x| *x.borrow_mut() = Some(t));
}

/// Writes a profile edit that is still waiting.
pub fn flush() {
    let Some(t) = SAVE.with(|x| x.borrow_mut().take()) else { return };
    drop(t);
    let (list, _) = sound::profiles();
    if let Some(p) = active(&list, &sound::tone_now()) {
        if let Err(e) = tone::save_profile(&tone::profiles_dir(), &p) {
            crate::player::toast(&format!("Cannot save the profile: {e}"));
        }
    }
}

/// True while an edit waits to be written (the file on disk is older than what is shown).
pub fn unsaved() -> bool {
    SAVE.with(|x| x.borrow().is_some())
}

fn choose(id: &str, on: bool) {
    flush();
    sound::tone_changed(|t| {
        t.hp_profile = id.to_string();
        t.hp_on |= on;
    });
}

/// A new file in the folder, chosen at once.
fn add_profile(mut p: Profile) {
    flush();
    let dir = tone::profiles_dir();
    p.id = tone::free_id(&dir, &p.name);
    match tone::save_profile(&dir, &p) {
        Ok(()) => {
            let id = p.id.clone();
            sound::reload_profiles();
            choose(&id, true);
        }
        Err(e) => crate::player::toast(&format!("Cannot save the profile: {e}")),
    }
}

fn import(text: &str, name: &str) {
    match tone::parse_profile(text, name) {
        Ok(p) => {
            crate::player::toast(&format!("Added \"{}\", {} filters", p.name, p.filters.len()));
            add_profile(p);
        }
        Err(e) => crate::player::toast(&format!("Not a headphone profile: {e}")),
    }
}

fn act(what: &str) {
    let (list, _) = sound::profiles();
    let now = active(&list, &sound::tone_now());
    match what {
        "new" => crate::dialogs::prompt("New headphone profile", "Its name", "My headphones", "Create", false, |name| {
            let name = name.trim().to_string();
            if name.is_empty() {
                return;
            }
            add_profile(Profile { id: String::new(), name, note: String::new(), preamp: None, filters: Vec::new() });
            if let Some(ui) = window() {
                ui.global::<ToneUi>().set_hp_edit(true);
            }
        }),
        "import" => {
            let Some(files) = rfd::FileDialog::new().set_title("Import a headphone profile").add_filter("Profiles (JSON, Equalizer APO text)", &["json", "txt"]).pick_files() else { return };
            for f in files {
                let name = f.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
                match std::fs::read(&f) {
                    Ok(b) => import(&String::from_utf8_lossy(&b), &name),
                    Err(e) => crate::player::toast(&format!("Cannot read {name}: {e}")),
                }
            }
        }
        "paste" => match arboard::Clipboard::new().and_then(|mut c| c.get_text()) {
            Ok(t) => import(&t, "Pasted profile"),
            Err(_) => crate::player::toast("There is no text in the clipboard"),
        },
        "copy" => {
            if let Some(p) = now {
                let text = serde_json::to_string_pretty(&p.to_json()).unwrap_or_default();
                let ok = arboard::Clipboard::new().and_then(|mut c| c.set_text(text)).is_ok();
                crate::player::toast(if ok { "Copied as JSON" } else { "The clipboard is busy" });
            }
        }
        "folder" => {
            tone::profiles_dir();
            if let Err(e) = opener::open(crate::paths::config_dir()) {
                crate::player::toast(&format!("Cannot open the folder: {e}"));
            }
        }
        "rename" => {
            if let Some(p) = now {
                crate::dialogs::prompt("Rename the profile", "Its name", &p.name, "Rename", false, |name| {
                    let name = name.trim().to_string();
                    if !name.is_empty() {
                        edit(|p| p.name = name);
                    }
                });
            }
        }
        "delete" => {
            if let Some(p) = now {
                let id = p.id.clone();
                crate::dialogs::confirm("Delete the profile?", &format!("\"{}\" goes away with its {} filters.", p.name, p.filters.len()), "Delete", true, move || {
                    SAVE.with(|x| *x.borrow_mut() = None);
                    if let Err(e) = std::fs::remove_file(tone::profiles_dir().join(format!("{id}.json"))) {
                        crate::player::toast(&format!("Cannot delete the profile: {e}"));
                    }
                    sound::tone_changed(|t| {
                        t.hp_profile.clear();
                        t.hp_on = false;
                    });
                    sound::reload_profiles();
                });
            }
        }
        _ => {}
    }
}

fn step(v: f64, d: f64, by: f64, (lo, hi): (f64, f64)) -> f64 {
    // onto the grid of the step, so -4.03 goes to -4 and not to -3.93
    (((v / by).round() + d) * by).clamp(lo, hi)
}

/// The shape menu's choice, when it was opened for a filter here. False: it belongs to the EQ.
pub fn menu_pick(item: usize) -> bool {
    let Some(row) = MENU_ROW.take() else { return false };
    edit(|p| {
        let Some(b) = p.filters.get_mut(row) else { return };
        match eqm::TYPES.get(item) {
            Some((kind, _, _)) => {
                b.kind = *kind;
                if !tone::has_gain(*kind) {
                    b.gain = 0.0;
                }
            }
            None => b.on = !b.on,
        }
    });
    true
}

/// The menu opens for an EQ band.
pub fn menu_for_eq() {
    MENU_ROW.set(None);
}

pub fn wire(ui: &MainWindow) {
    crate::dyn_graph::wire(ui);
    let u = ui.global::<ToneUi>();
    u.on_done_editing(|| {
        if let Some(ui) = window() {
            ui.invoke_focus_main();
        }
    });
    u.on_set_preamp_auto(|on| {
        let now = sound::state().map(|s| s.params(&sound::profiles().0, sound::rate()).preamp_db).unwrap_or(0.0);
        sound::tone_changed(|t| {
            t.preamp_auto = on;
            if !on {
                // from auto to a fixed value: the level stays where it was (the profile's own part comes on top again)
                t.preamp_db = 0.0;
            }
        });
        if !on {
            let base = sound::state().map(|s| s.params(&sound::profiles().0, sound::rate()).preamp_db).unwrap_or(0.0);
            sound::tone_changed(|t| t.preamp_db = (((now - base) * 10.0).round() / 10.0).clamp(tone::PREAMP.0, tone::PREAMP.1));
        }
    });
    u.on_set_preamp(|v| {
        let v = (v as f64 * 10.0).round() / 10.0;
        let v = if v.abs() < 0.35 { 0.0 } else { v };
        sound::tone_changed(|t| {
            t.preamp_auto = false;
            t.preamp_db = v;
        });
    });
    u.on_hp_width(|w| {
        if (WIDTH.get() - w).abs() > 1.0 && w > 100.0 {
            WIDTH.set(w);
            // from a layout pass: the chips follow just after it
            slint::Timer::single_shot(Duration::ZERO, show);
        }
    });
    u.on_hp_toggle(|on| {
        let (list, _) = sound::profiles();
        if on && list.is_empty() {
            sound::tone_changed(|t| t.hp_on = false);
            act("new");
            return;
        }
        sound::tone_changed(|t| {
            t.hp_on = on;
            if on && tone::find(&list, &t.hp_profile).is_none() {
                t.hp_profile = list[0].id.clone();
            }
        });
    });
    u.on_hp_pick(|i| {
        let (list, _) = sound::profiles();
        if let Some(p) = list.get(i.max(0) as usize) {
            choose(&p.id, true);
        }
    });
    u.on_hp_do(|w| act(&w));
    u.on_hp_add(|what| {
        edit(|p| {
            if p.filters.len() < MAX_CORRECTION {
                p.filters.push(match what.as_str() {
                    // the usual ear-canal / driver resonance; the numbers are a start, every headphone is different
                    "treble" => Band { kind: EqKind::Peaking, freq: 7500.0, gain: -4.0, q: 3.0, on: true },
                    _ => Band { kind: EqKind::Peaking, freq: 1000.0, gain: 0.0, q: 1.0, on: true },
                });
            }
        })
    });
    u.on_hp_row(|i, what| {
        edit(|p| {
            let i = i.max(0) as usize;
            if i < p.filters.len() {
                match what.as_str() {
                    "remove" => {
                        p.filters.remove(i);
                    }
                    _ => p.filters[i].on = !p.filters[i].on,
                }
            }
        })
    });
    u.on_hp_edited(|row, col, text| {
        if row < 0 {
            let v = if text.trim().eq_ignore_ascii_case("auto") { Some(None) } else { number(&text).map(|v| Some(v.clamp(tone::PREAMP.0, tone::PREAMP.1))) };
            match v {
                Some(v) => edit(|p| p.preamp = v),
                None => crate::player::toast("A number of dB, or auto"),
            }
            return;
        }
        let Some(v) = number(&text) else {
            crate::player::toast("That is not a number");
            return;
        };
        edit(|p| {
            let Some(b) = p.filters.get_mut(row as usize) else { return };
            match col {
                0 => b.freq = v.clamp(tone::FREQ.0, tone::FREQ.1),
                1 => b.gain = v.clamp(tone::GAIN.0, tone::GAIN.1),
                _ => b.q = v.clamp(tone::Q.0, tone::Q.1),
            }
        });
    });
    u.on_hp_wheel(|row, col, d, fine| {
        let d = d as f64;
        edit(|p| {
            if row < 0 {
                let now = p.preamp_db(sound::rate());
                p.preamp = Some(step(now, d, if fine { 0.1 } else { 0.5 }, tone::PREAMP));
                return;
            }
            let Some(b) = p.filters.get_mut(row as usize) else { return };
            match col {
                0 => b.freq = (b.freq * 2f64.powf(d / if fine { 96.0 } else { 24.0 })).round().clamp(tone::FREQ.0, tone::FREQ.1),
                1 => b.gain = step(b.gain, d, if fine { 0.1 } else { 0.5 }, tone::GAIN),
                _ => b.q = step(b.q, d, if fine { 0.02 } else { 0.1 }, tone::Q),
            }
        });
    });
    u.on_hp_type(|row, x, y| {
        let Some(ui) = window() else { return };
        let (list, _) = sound::profiles();
        let Some(b) = active(&list, &sound::tone_now()).and_then(|p| p.filters.get(row.max(0) as usize).copied()) else { return };
        MENU_ROW.set(Some(row.max(0) as usize));
        let d = ui.global::<Deck>();
        d.set_eq_menu_items(ModelRc::new(VecModel::from(eqm::shape_items(b.kind, b.on, "filter"))));
        d.set_eq_menu_color(eqm::color(4));
        d.set_eq_menu_x(x);
        d.set_eq_menu_y(y);
        d.set_eq_menu_open(true);
    });
    u.on_dyn_toggle(|which, on| sound::tone_changed(|t| if which == 0 { t.lev_on = on } else { t.comp_on = on }));
    u.on_dyn_preset(|which, i| {
        let i = i.clamp(0, 2) as usize;
        sound::tone_changed(|t| {
            if which == 0 {
                (t.lev_strength, t.lev_range) = LEV_PRESETS[i];
            } else {
                [t.comp_threshold, t.comp_ratio, t.comp_knee, t.comp_attack, t.comp_release, t.comp_makeup] = COMP_PRESETS[i];
            }
        });
    });
    u.on_dyn_edited(|which, i, text| match number(&text) {
        Some(v) => set_dyn(which, i, |_| v),
        None => crate::player::toast("That is not a number"),
    });
    u.on_dyn_wheel(|which, i, d, fine| {
        let d = d as f64;
        // attack and release span decades: steps in proportion
        let k = if fine { 1.02 } else { 1.1f64 };
        set_dyn(which, i, |v| match (which, i) {
            (0, 0) => step(v, d, if fine { 1.0 } else { 5.0 }, (0.0, 100.0)),
            (1, 1) => step(v, d, if fine { 0.1 } else { 0.5 }, COMP_RANGE[1]),
            (1, 3 | 4) => (v * k.powf(d) * 10.0).round() / 10.0,
            _ => step(v, d, if fine { 0.1 } else { 1.0 }, (-60.0, 60.0)),
        });
    });
}

fn set_dyn(which: i32, i: i32, f: impl FnOnce(f64) -> f64) {
    let i = i.max(0) as usize;
    sound::tone_changed(|t| {
        let (slot, (lo, hi)) = match (which, i) {
            (0, 0) => (&mut t.lev_strength, (0.0, 100.0)),
            (0, _) => (&mut t.lev_range, (0.0, 20.0)),
            (_, 0) => (&mut t.comp_threshold, COMP_RANGE[0]),
            (_, 1) => (&mut t.comp_ratio, COMP_RANGE[1]),
            (_, 2) => (&mut t.comp_knee, COMP_RANGE[2]),
            (_, 3) => (&mut t.comp_attack, COMP_RANGE[3]),
            (_, 4) => (&mut t.comp_release, COMP_RANGE[4]),
            _ => (&mut t.comp_makeup, COMP_RANGE[5]),
        };
        *slot = f(*slot).clamp(lo, hi);
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_as_people_type_them() {
        for (t, v) in [("7,5k", 7500.0), ("7.5 kHz", 7500.0), ("7500 Hz", 7500.0), ("\u{2212}4", -4.0), ("+3 dB", 3.0), ("60 %", 60.0)] {
            assert_eq!(number(t), Some(v), "{t}");
        }
        assert_eq!(number("loud"), None);
        assert_eq!((signed(-4.0), signed(2.5), signed(-0.001)), ("\u{2212}4".into(), "+2.5".into(), "0".into()));
        assert_eq!(step(-4.03, 1.0, 0.5, (-30.0, 30.0)), -3.5);
    }
}
