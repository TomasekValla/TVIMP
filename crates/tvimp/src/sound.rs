//! The sound deck (12 knobs, presets) and the parametric EQ, wired like the naTiVeFS audio player: knob values,
//! detents and presets come from `audio_rack` / `audio_controls`, the EQ from `audio_eq`. The result goes to the
//! player as DSP params. Sound settings are global, or kept per track when "Only this track" is chosen.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use slint::{ComponentHandle, Model, ModelRc, VecModel};
use tvimp_audio::dsp::{Band, EqKind, Params};

use crate::audio_eq as eqm;
use crate::audio_rack::Rack;
use crate::tone;
use crate::{Deck, MainWindow};

pub struct Sound {
    ui: slint::Weak<MainWindow>,
    pub rack: Rack,
    pub eq: eqm::Eq,
    spectrum: tvimp_audio::analysis::Spectrum,
    spec_view: eqm::SpectrumView,
    spec_timer: Option<slint::Timer>,
    spec_last: Instant,
    preset_timer: Option<slint::Timer>,
    eq_timer: Option<slint::Timer>,
    save_timer: Option<slint::Timer>,
    /// The playing track's path when its sound is its own ("Only this track").
    pub track_scope: Option<String>,
    rate: f64,
    /// The headphone profiles on disk, and what is wrong with the unreadable files.
    pub profiles: Vec<tone::Profile>,
    pub bad_profiles: Vec<String>,
}

thread_local! {
    static SOUND: RefCell<Option<Rc<RefCell<Sound>>>> = const { RefCell::new(None) };
}

pub fn get() -> Option<Rc<RefCell<Sound>>> {
    SOUND.with(|s| s.borrow().clone())
}

/// A saved sound: the 12 knob values and the 7 EQ bands.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Profile {
    pub knobs: Vec<f64>,
    /// kind, freq, q, gain, on
    pub bands: Vec<(u8, f64, f64, f64, bool)>,
    pub eq_bypass: bool,
}

impl Profile {
    /// The EQ part: bands and bypass.
    pub fn eq(&self) -> Option<([Band; 7], bool)> {
        let v: Vec<Band> = self.bands.iter().map(|(k, f, q, g, on)| Band { kind: kind_of(*k), freq: *f, q: *q, gain: *g, on: *on }).collect();
        v.try_into().ok().map(|b| (b, self.eq_bypass))
    }
}

fn kind_id(k: EqKind) -> u8 {
    match k {
        EqKind::Peaking => 0,
        EqKind::LowShelf => 1,
        EqKind::HighShelf => 2,
        EqKind::HighPass => 3,
        EqKind::LowPass => 4,
        EqKind::Notch => 5,
    }
}

fn kind_of(i: u8) -> EqKind {
    match i {
        1 => EqKind::LowShelf,
        2 => EqKind::HighShelf,
        3 => EqKind::HighPass,
        4 => EqKind::LowPass,
        5 => EqKind::Notch,
        _ => EqKind::Peaking,
    }
}

impl Sound {
    fn deck<R>(&self, f: impl FnOnce(&Deck<'_>) -> R) -> Option<R> {
        let ui = self.ui.upgrade()?;
        let d = ui.global::<Deck>();
        Some(f(&d))
    }

    pub fn profile(&self) -> Profile {
        Profile {
            knobs: self.rack.values.to_vec(),
            bands: self.eq.bands.iter().map(|b| (kind_id(b.kind), b.freq, b.q, b.gain, b.on)).collect(),
            eq_bypass: self.eq.bypass,
        }
    }

    pub fn load(&mut self, p: &Profile) {
        for (i, v) in p.knobs.iter().enumerate().take(12) {
            self.rack.set_value(i, *v, false);
        }
        if let Some((bands, _)) = p.eq() {
            self.eq.bands = bands;
        }
        self.eq.set_bypass(p.eq_bypass);
        self.eq.compute();
        self.rack.active_preset = None;
    }

    /// Deck + EQ as DSP params (the player adds volume and normalization).
    pub fn params(&self) -> Params {
        let mut p = Params::default();
        self.rack.params(&mut p);
        p.eq = self.eq.bands;
        p.eq_bypass = self.eq.bypass;
        p
    }

    fn show_rack(&self) {
        self.deck(|d| d.set_knobs(self.rack.model()));
        self.show_presets();
    }

    fn show_presets(&self) {
        self.deck(|d| {
            d.set_preset_quick(ModelRc::new(VecModel::from(self.rack.quick_chips())));
            let hidden = self.rack.active_preset.filter(|i| !crate::audio_controls::FEATURED.contains(&crate::audio_controls::PRESETS[*i].name));
            d.set_preset_more_label(hidden.map_or("More".to_string(), |i| format!("More \u{00b7} {}", crate::audio_controls::PRESETS[i].name)).into());
            d.set_preset_lines(ModelRc::new(VecModel::from(self.rack.lines())));
        });
    }

    fn show_eq(&self) {
        self.deck(|d| eqm::show(d, &self.eq));
    }
}

/// Tone settings (preamp, headphones, dynamics) as they are now.
pub fn tone_now() -> tone::Tone {
    crate::ui::app().map(|a| a.borrow().cfg.tone.clone()).unwrap_or_default()
}

/// The active EQ and tone, as sound.json holds them.
pub fn state() -> Option<crate::sound_file::State> {
    let s = get()?;
    let sb = s.borrow();
    Some(crate::sound_file::State { tone: tone_now(), eq_on: !sb.eq.bypass, bands: sb.eq.bands })
}

/// Whose EQ it is: "all" tracks or this "track" only.
pub fn scope() -> &'static str {
    if get().is_some_and(|s| s.borrow().track_scope.is_some()) { "track" } else { "all" }
}

pub fn rate() -> f64 {
    get().map_or(48000.0, |s| s.borrow().rate)
}

pub fn profiles() -> (Vec<tone::Profile>, Vec<String>) {
    get().map(|s| (s.borrow().profiles.clone(), s.borrow().bad_profiles.clone())).unwrap_or_default()
}

/// The preamp, the headphone profile and the dynamics join the deck's params (the player calls this last).
pub fn fill_tone(p: &mut Params, reference: Option<f64>) {
    let t = tone_now();
    let Some(s) = get() else { return };
    let sb = s.borrow();
    t.fill(p, tone::find(&sb.profiles, &t.hp_profile), reference, sb.rate);
}

/// A sound from sound.json.
pub fn apply_state(st: &crate::sound_file::State) {
    let Some(s) = get() else { return };
    if let Some(a) = crate::ui::app() {
        a.borrow_mut().cfg.tone = st.tone.clone();
    }
    {
        let mut sb = s.borrow_mut();
        sb.eq_timer = None;
        if sb.eq.bands != st.bands {
            sb.eq.bands = st.bands;
            sb.eq.active_preset = None;
        }
        sb.eq.set_bypass(!st.eq_on);
    }
    eq_changed(&s);
    eq_presets_if_changed(&s);
    crate::tone_ui::show();
}

/// The profile files changed on disk.
pub fn reload_profiles() {
    // an edit in the app is newer than the files; its own write comes in a moment and ends up here again
    if crate::tone_ui::unsaved() {
        return;
    }
    let Some(s) = get() else { return };
    let (ok, bad) = tone::load_profiles(&tone::profiles_dir());
    {
        let mut sb = s.borrow_mut();
        if sb.profiles == ok && sb.bad_profiles == bad {
            return;
        }
        sb.profiles = ok;
        sb.bad_profiles = bad;
    }
    crate::tone_ui::show();
    changed(&s);
}

/// The profile's curve in the EQ graph (`None`: no profile is on); the white line is what both do together.
pub fn show_correction(d: &Deck<'_>, db: Option<Vec<f64>>) {
    let Some(s) = get() else { return };
    let mut sb = s.borrow_mut();
    if sb.eq.extra_db == db {
        return;
    }
    sb.eq.extra_db = db;
    eqm::show(d, &sb.eq);
}

/// The player hears a change that is not in the settings (a profile being edited).
pub fn refresh() {
    if let Some(s) = get() {
        changed(&s);
    }
}

/// The tone changed in the app.
pub fn tone_changed(f: impl FnOnce(&mut tone::Tone)) {
    if let Some(a) = crate::ui::app() {
        f(&mut a.borrow_mut().cfg.tone);
    }
    crate::tone_ui::show();
    if let Some(s) = get() {
        changed(&s);
    }
}

/// The sound reaches the player; settings are saved a moment later (not on every mouse move).
fn changed(s: &Rc<RefCell<Sound>>) {
    let p = s.borrow().params();
    if let Some(pb) = crate::player::get() {
        let mut pb = pb.borrow_mut();
        pb.params = p;
        pb.apply_dsp();
    }
    let sw = Rc::downgrade(s);
    let t = slint::Timer::default();
    t.start(slint::TimerMode::SingleShot, Duration::from_millis(500), move || {
        if let Some(s) = sw.upgrade() {
            save(&s);
            crate::sound_file::publish();
        }
    });
    s.borrow_mut().save_timer = Some(t);
}

fn save(s: &Rc<RefCell<Sound>>) {
    let (profile, scope) = {
        let sb = s.borrow();
        (sb.profile(), sb.track_scope.clone())
    };
    if let Some(app) = crate::ui::app() {
        let mut a = app.borrow_mut();
        match scope {
            Some(path) => {
                a.cfg.track_sound.insert(path, profile);
            }
            None => a.cfg.sound = Some(profile),
        }
        a.cfg.save();
    }
}

fn rack_changed(s: &Rc<RefCell<Sound>>, preset_before: Option<usize>) {
    changed(s);
    if s.borrow().rack.active_preset != preset_before {
        s.borrow().show_presets();
    }
}

/// Every knob except Volume glides to the preset in 520 ms (ease-out cubic), like naTiVeFS.
fn apply_preset(s: &Rc<RefCell<Sound>>, p: usize) {
    if p == 0 {
        s.borrow_mut().eq.set_bypass(false);
        apply_eq_preset(s, 0);
    }
    let targets = s.borrow().rack.preset_targets(p);
    s.borrow_mut().rack.active_preset = Some(p);
    let start = Instant::now();
    let sw = Rc::downgrade(s);
    let t = slint::Timer::default();
    t.start(slint::TimerMode::Repeated, Duration::from_millis(16), move || {
        let Some(s) = sw.upgrade() else { return };
        let k = (start.elapsed().as_secs_f64() / 0.52).min(1.0);
        let e = 1.0 - (1.0 - k).powi(3);
        {
            let mut sb = s.borrow_mut();
            for (i, from, to) in &targets {
                sb.rack.set_norm(*i, from + (to - from) * e, false);
            }
            sb.rack.active_preset = Some(p);
        }
        changed(&s);
        if k >= 1.0 {
            s.borrow().show_presets();
            s.borrow_mut().preset_timer = None;
        }
    });
    s.borrow_mut().preset_timer = Some(t);
    s.borrow().show_presets();
}

/// Shapes switch at once, frequency / gain / width glide over 420 ms.
fn apply_eq_preset(s: &Rc<RefCell<Sound>>, i: usize) {
    let to = eqm::preset_bands(i);
    let from = s.borrow().eq.bands;
    {
        let mut sb = s.borrow_mut();
        for (b, t) in sb.eq.bands.iter_mut().zip(to.iter()) {
            b.kind = t.kind;
            b.on = true;
        }
    }
    let start = Instant::now();
    let sw = Rc::downgrade(s);
    let t = slint::Timer::default();
    t.start(slint::TimerMode::Repeated, Duration::from_millis(16), move || {
        let Some(s) = sw.upgrade() else { return };
        let k = (start.elapsed().as_secs_f64() / 0.42).min(1.0);
        let e = 1.0 - (1.0 - k).powi(3);
        {
            let mut sb = s.borrow_mut();
            for j in 0..7 {
                let (a, b) = (from[j], to[j]);
                sb.eq.bands[j].freq = (a.freq.ln() + (b.freq.ln() - a.freq.ln()) * e).exp();
                sb.eq.bands[j].gain = a.gain + (b.gain - a.gain) * e;
                sb.eq.bands[j].q = (a.q.ln() + (b.q.ln() - a.q.ln()) * e).exp();
            }
            sb.eq.compute();
            sb.eq.active_preset = Some(i);
        }
        eq_changed(&s);
        if k >= 1.0 {
            s.borrow_mut().eq_timer = None;
        }
    });
    s.borrow_mut().eq_timer = Some(t);
    s.borrow_mut().eq.active_preset = Some(i);
    s.borrow().deck(|d| eqm::show_presets(d, Some(i)));
}

fn eq_changed(s: &Rc<RefCell<Sound>>) {
    s.borrow().show_eq();
    changed(s);
    // the preamp follows the boosts
    crate::tone_ui::show();
}

fn eq_presets_if_changed(s: &Rc<RefCell<Sound>>) {
    let sb = s.borrow();
    sb.deck(|d| {
        let shown = d.get_eq_quick();
        let shown_active = (0..shown.row_count()).filter_map(|i| shown.row_data(i)).find(|c| c.active).map(|c| c.index as usize);
        let more = d.get_eq_more_label();
        let active = sb.eq.active_preset;
        let quick_active = active.filter(|i| eqm::FEATURED.contains(&eqm::PRESETS[*i].name));
        if shown_active != quick_active || (more != "More") != (active.is_some() && quick_active.is_none()) {
            eqm::show_presets(d, active);
        }
    });
}

/// The EQ's live spectrum runs while the full-screen player is open and music plays; paused it sinks away and the
/// timer stops (an idle window redraws nothing).
pub fn spectrum_schedule() {
    let Some(s) = get() else { return };
    let run = {
        let sb = s.borrow();
        let open = sb.ui.upgrade().is_some_and(|u| u.get_fs_open());
        let playing = crate::player::get().is_some_and(|p| p.try_borrow().map_or(true, |p| p.is_playing()));
        open && !crate::visual::light() && (playing || sb.deck(|d| !d.get_eq_spectrum().is_empty()).unwrap_or(false))
    };
    if !run {
        s.borrow_mut().spec_timer = None;
        if crate::visual::light() {
            s.borrow().deck(|d| d.set_eq_spectrum("".into()));
        }
        return;
    }
    if s.borrow().spec_timer.is_some() {
        return;
    }
    s.borrow_mut().spec_last = Instant::now();
    let sw = Rc::downgrade(&s);
    let t = slint::Timer::default();
    t.start(slint::TimerMode::Repeated, Duration::from_millis(16), move || {
        let Some(s) = sw.upgrade() else { return };
        let keep = {
            let mut sb = s.borrow_mut();
            let now = Instant::now();
            let dt = now.duration_since(sb.spec_last).as_secs_f64().min(0.05);
            sb.spec_last = now;
            let samples = crate::player::get().and_then(|p| p.try_borrow().ok().and_then(|p| p.scope(tvimp_audio::analysis::FFT_SIZE)));
            let alive = match samples {
                Some(smp) => {
                    let sb = &mut *sb;
                    sb.spectrum.update(&smp);
                    let rate = sb.rate;
                    sb.spec_view.update(&sb.spectrum.db, rate, dt);
                    true
                }
                None => sb.spec_view.fall(dt),
            };
            let (w, h) = sb.eq.view;
            let path = sb.spec_view.path(w, h);
            sb.deck(|d| d.set_eq_spectrum(path.into()));
            alive && sb.ui.upgrade().is_some_and(|u| u.get_fs_open())
        };
        if !keep {
            s.borrow_mut().spec_timer = None;
        }
    });
    s.borrow_mut().spec_timer = Some(t);
}

/// A new track: its own sound when it has one, the global sound otherwise; the knob texts follow its BPM.
pub fn track_changed(path: &str, bpm: Option<f64>, rate: u32) {
    let Some(s) = get() else { return };
    let (own, global) = crate::ui::app()
        .map(|a| {
            let a = a.borrow();
            (a.cfg.track_sound.get(path).cloned(), a.cfg.sound.clone())
        })
        .unwrap_or((None, None));
    {
        let mut sb = s.borrow_mut();
        sb.rate = rate as f64;
        sb.eq.set_rate(rate as f64);
        let profile = own.clone().or(global).unwrap_or_else(|| sb.profile());
        let vol = sb.rack.values[1];
        sb.rack = Rack::new(bpm, vol);
        sb.load(&profile);
        sb.track_scope = own.map(|_| path.to_string());
    }
    let sb = s.borrow();
    sb.show_rack();
    sb.show_eq();
    sb.deck(|d| {
        d.set_sound_scope_track(sb.track_scope.is_some());
        eqm::show_presets(d, sb.eq.active_preset);
    });
    drop(sb);
    let p = s.borrow().params();
    if let Some(pb) = crate::player::get() {
        if let Ok(mut pb) = pb.try_borrow_mut() {
            pb.params = p;
        }
    }
    // the player is busy loading the track: the file and the panel follow in a moment
    slint::Timer::single_shot(Duration::from_millis(300), || {
        crate::sound_file::publish();
        crate::tone_ui::show();
    });
}

/// "Sound for all tracks" / "Only this track".
pub fn set_scope(track_only: bool) {
    let Some(s) = get() else { return };
    let path = crate::player::get().and_then(|p| p.try_borrow().ok().and_then(|p| p.current_path.clone()));
    let Some(path) = path else { return };
    if track_only {
        s.borrow_mut().track_scope = Some(path);
        save(&s);
    } else {
        s.borrow_mut().track_scope = None;
        if let Some(app) = crate::ui::app() {
            let mut a = app.borrow_mut();
            a.cfg.track_sound.remove(&path);
            a.cfg.save();
        }
        // back to the global sound
        let global = crate::ui::app().and_then(|a| a.borrow().cfg.sound.clone());
        if let Some(g) = global {
            s.borrow_mut().load(&g);
        }
        let sb = s.borrow();
        sb.show_rack();
        sb.show_eq();
        drop(sb);
        changed(&s);
    }
    s.borrow().deck(|d| d.set_sound_scope_track(track_only));
}

pub fn init(ui: &MainWindow) {
    let vol = 100.0;
    let mut eq = eqm::Eq::new(44100.0);
    eq.compute();
    let s = Rc::new(RefCell::new(Sound {
        ui: ui.as_weak(),
        rack: Rack::new(None, vol),
        eq,
        spectrum: tvimp_audio::analysis::Spectrum::new(),
        spec_view: eqm::SpectrumView::new(),
        spec_timer: None,
        spec_last: Instant::now(),
        preset_timer: None,
        eq_timer: None,
        save_timer: None,
        track_scope: None,
        rate: 44100.0,
        profiles: Vec::new(),
        bad_profiles: Vec::new(),
    }));
    {
        let (ok, bad) = tone::load_profiles(&tone::profiles_dir());
        let mut sb = s.borrow_mut();
        (sb.profiles, sb.bad_profiles) = (ok, bad);
    }
    if let Some(g) = crate::ui::app().and_then(|a| a.borrow().cfg.sound.clone()) {
        s.borrow_mut().load(&g);
    }
    SOUND.with(|x| *x.borrow_mut() = Some(s.clone()));
    {
        let sb = s.borrow();
        sb.show_rack();
        sb.deck(|d| {
            eqm::show_static(d);
            eqm::show_presets(d, sb.eq.active_preset);
        });
        sb.show_eq();
    }
    let p = s.borrow().params();
    if let Some(pb) = crate::player::get() {
        pb.borrow_mut().params = p;
    }
    wire(ui, &s);
    crate::tone_ui::wire(ui);
    crate::tone_ui::show();
}

fn wire(ui: &MainWindow, s: &Rc<RefCell<Sound>>) {
    let d = ui.global::<Deck>();
    let sw = Rc::downgrade(s);
    let with = Rc::new(move |f: &dyn Fn(&Rc<RefCell<Sound>>)| {
        if let Some(s) = sw.upgrade() {
            f(&s);
        }
    });
    macro_rules! on {
        ($setter:ident, |$s:ident $(, $arg:ident)*| $body:block) => {{
            let with = with.clone();
            d.$setter(move |$($arg),*| with(&|$s: &Rc<RefCell<Sound>>| $body));
        }};
    }
    on!(on_knob_drag, |s, i, n| {
        s.borrow_mut().preset_timer = None;
        let before = s.borrow().rack.active_preset;
        s.borrow_mut().rack.drag(i as usize, n as f64);
        rack_changed(s, before);
    });
    on!(on_knob_reset, |s, i| {
        s.borrow_mut().preset_timer = None;
        let before = s.borrow().rack.active_preset;
        s.borrow_mut().rack.reset(i as usize);
        rack_changed(s, before);
    });
    on!(on_knob_wheel, |s, i, dl| {
        s.borrow_mut().preset_timer = None;
        let before = s.borrow().rack.active_preset;
        s.borrow_mut().rack.wheel(i as usize, dl as f64);
        rack_changed(s, before);
    });
    on!(on_knob_edit, |s, i, text| {
        let before = s.borrow().rack.active_preset;
        s.borrow_mut().rack.edit(i as usize, &text);
        rack_changed(s, before);
    });
    on!(on_apply_preset, |s, p| { apply_preset(s, p.max(0) as usize); });
    on!(on_toggle_presets, |s, open| {
        s.borrow().deck(|d| d.set_presets_open(open));
    });
    on!(on_show_knob_tip, |s, i, x, y| {
        let _ = (s, i, x, y);
    });
    on!(on_eq_toggle_bypass, |s| {
        let on = !s.borrow().eq.bypass;
        s.borrow_mut().eq.set_bypass(on);
        eq_changed(s);
    });
    on!(on_eq_preset, |s, i| {
        if i == 0 {
            s.borrow_mut().eq.set_bypass(false);
        }
        apply_eq_preset(s, i.max(0) as usize);
    });
    on!(on_eq_toggle_presets, |s, open| {
        s.borrow().deck(|d| d.set_eq_presets_open(open));
    });
    on!(on_eq_pointer, |s, kind, x, y, w, h, shift| {
        let (x, y, w, h) = (x as f64, y as f64, w as f64, h as f64);
        let before = s.borrow().eq.active_preset;
        let hit = s.borrow().eq.hit(x, y, w, h);
        let mut sound = false;
        let mut menu = None;
        {
            let mut sb = s.borrow_mut();
            match kind {
                0 => {
                    if let Some(i) = hit {
                        sb.eq_timer = None;
                        sb.eq.press(i, x, y, shift);
                    }
                }
                1 => {
                    if sb.eq.dragging().is_some() {
                        sound = sb.eq.drag_to(x, y, w, h, shift);
                    } else {
                        sb.eq.hover = hit;
                    }
                }
                2 => sb.eq.release(),
                3 => {
                    if let Some(i) = hit {
                        sb.eq.sel = i;
                        menu = Some(i);
                    }
                }
                4 => {
                    if let Some(i) = hit {
                        sb.eq.release();
                        sb.eq.reset_band(i);
                        sound = true;
                    }
                }
                _ => {
                    if sb.eq.dragging().is_none() {
                        sb.eq.hover = None;
                    }
                }
            }
        }
        if let Some(i) = menu {
            crate::tone_ui::menu_for_eq();
            let sb = s.borrow();
            sb.deck(|d| {
                d.set_eq_menu_items(ModelRc::new(VecModel::from(eqm::menu_items(&sb.eq, i))));
                d.set_eq_menu_color(eqm::color(i));
                d.set_eq_menu_open(true);
            });
        }
        if sound {
            eq_changed(s);
        } else {
            s.borrow().show_eq();
        }
        if s.borrow().eq.active_preset != before {
            let sb = s.borrow();
            sb.deck(|d| eqm::show_presets(d, sb.eq.active_preset));
        }
    });
    {
        let with = with.clone();
        d.on_eq_wheel(move |x, y, w, h, dy, shift| {
            let done = std::cell::Cell::new(false);
            with(&|s: &Rc<RefCell<Sound>>| {
                let i = {
                    let sb = s.borrow();
                    sb.eq.hit(x as f64, y as f64, w as f64, h as f64).or(sb.eq.hover).unwrap_or(sb.eq.sel)
                };
                if s.borrow_mut().eq.wheel_q(i, dy as f64, shift) {
                    done.set(true);
                    eq_changed(s);
                    eq_presets_if_changed(s);
                }
            });
            done.get()
        });
    }
    on!(on_eq_type_menu, |s, i, x, y| {
        let i = i.max(0) as usize;
        crate::tone_ui::menu_for_eq();
        s.borrow_mut().eq.sel = i;
        let sb = s.borrow();
        sb.deck(|d| {
            d.set_eq_menu_x(x);
            d.set_eq_menu_y(y);
            d.set_eq_menu_items(ModelRc::new(VecModel::from(eqm::menu_items(&sb.eq, i))));
            d.set_eq_menu_color(eqm::color(i));
            d.set_eq_menu_open(true);
        });
    });
    on!(on_eq_menu_pick, |s, item| {
        if crate::tone_ui::menu_pick(item.max(0) as usize) {
            return;
        }
        {
            let mut sb = s.borrow_mut();
            let i = sb.eq.sel;
            match eqm::TYPES.get(item as usize) {
                Some((kind, _, _)) => sb.eq.set_type(i, *kind),
                None => sb.eq.toggle_on(i),
            }
        }
        eq_changed(s);
        eq_presets_if_changed(s);
    });
    on!(on_eq_fader, |s, i, v| {
        let v = if (v as f64).abs() < 0.4 { 0.0 } else { v as f64 };
        s.borrow_mut().eq_timer = None;
        s.borrow_mut().eq.set_height(i as usize, v);
        eq_changed(s);
        eq_presets_if_changed(s);
    });
    on!(on_eq_knob, |s, i, which, n| {
        let (i, n) = (i as usize, (n as f64).clamp(0.0, 1.0));
        s.borrow_mut().eq_timer = None;
        if which == 0 {
            let def = eqm::freq_norm(tvimp_audio::dsp::eq_defaults()[i].freq);
            let n = if (n - def).abs() < 0.018 { def } else { n };
            s.borrow_mut().eq.set_freq(i, eqm::freq_from_norm(n));
        } else {
            let def = eqm::q_norm(1.0);
            let n = if (n - def).abs() < 0.018 { def } else { n };
            s.borrow_mut().eq.set_q(i, eqm::q_from_norm(n));
        }
        eq_changed(s);
        eq_presets_if_changed(s);
    });
    on!(on_eq_knob_reset, |s, i, which| {
        let i = i as usize;
        let d = tvimp_audio::dsp::eq_defaults()[i];
        if which == 0 {
            s.borrow_mut().eq.set_freq(i, d.freq);
        } else {
            s.borrow_mut().eq.set_q(i, 1.0);
        }
        eq_changed(s);
        eq_presets_if_changed(s);
    });
    on!(on_eq_show_tip, |s, i, which, x, y| {
        let _ = (s, i, which, x, y);
    });
    on!(on_eq_plot_size, |s, w, h| {
        if w > 0.0 && h > 0.0 {
            s.borrow_mut().eq.view = (w as f64, h as f64);
            s.borrow().show_eq();
        }
    });
    on!(on_eq_col_hover, |s, i, on| {
        {
            let mut sb = s.borrow_mut();
            if sb.eq.dragging().is_some() {
                return;
            }
            sb.eq.hover = if on { Some(i as usize) } else { None };
        }
        s.borrow().show_eq();
    });
    let _ = HashMap::<(), ()>::new();
}
