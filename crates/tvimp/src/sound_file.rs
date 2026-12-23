//! `sound.json` in the config folder: the whole tone (preamp, headphone profile, 7-band EQ, leveler, compressor) as a
//! file that scripts and AI agents can read and write. TVIMP writes it after every change and applies edits from
//! outside within about half a second, whether it plays or not. `sound-status.json` answers every edit: applied, or
//! what is wrong with it. Headphone profiles are files too (`headphones/*.json`) and reload the same way.
//! `TVIMP --sound ...` does the same from a command line. The format is described in docs/SOUND-JSON.md.

use std::cell::RefCell;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use serde_json::{json, Map, Value};
use tvimp_audio::dsp::{self, eq_defaults, Band, EqKind, Params};

use crate::tone::{self, boolean, number, only_keys, Tone};

pub const DOC: &str = include_str!("../../../docs/SOUND-JSON.md");

fn sound_path() -> PathBuf {
    crate::paths::config_dir().join("sound.json")
}

fn status_path() -> PathBuf {
    crate::paths::config_dir().join("sound-status.json")
}

/// FNV-1a: the same in every version (the hash is kept in the settings).
fn hash(b: &[u8]) -> u64 {
    b.iter().fold(0xcbf2_9ce4_8422_2325, |h, x| (h ^ *x as u64).wrapping_mul(0x100_0000_01b3))
}

#[derive(Debug, Clone, PartialEq)]
pub struct State {
    pub tone: Tone,
    pub eq_on: bool,
    pub bands: [Band; 7],
}

const LEV: [(&str, (f64, f64)); 2] = [("strength", (0.0, 100.0)), ("range", (0.0, 20.0))];
const COMP: [(&str, (f64, f64)); 6] = [("threshold", (-60.0, 0.0)), ("ratio", (1.0, 20.0)), ("knee", (0.0, 30.0)), ("attack", (0.1, 200.0)), ("release", (10.0, 2000.0)), ("makeup", (0.0, 24.0))];

impl State {
    pub fn to_json(&self, scope: &str) -> Value {
        let t = &self.tone;
        let r = |v: f64| json!((v * 100.0).round() / 100.0 + 0.0);
        let bands: Vec<Value> = self
            .bands
            .iter()
            .map(|b| {
                let mut v = tone::band_json(b);
                // the 7-band EQ's shelves have a fixed slope
                if matches!(b.kind, EqKind::LowShelf | EqKind::HighShelf) {
                    v.as_object_mut().map(|m| m.remove("q"));
                }
                v
            })
            .collect();
        json!({
            "format": 1,
            "scope": scope,
            "preamp": if t.preamp_auto { json!("auto") } else { r(t.preamp_db) },
            "headphones": { "on": t.hp_on, "profile": if t.hp_profile.is_empty() { Value::Null } else { json!(t.hp_profile) } },
            "eq": { "on": self.eq_on, "bands": bands },
            "leveler": { "on": t.lev_on, "strength": r(t.lev_strength), "range": r(t.lev_range) },
            "compressor": {
                "on": t.comp_on, "threshold": r(t.comp_threshold), "ratio": r(t.comp_ratio), "knee": r(t.comp_knee),
                "attack": r(t.comp_attack), "release": r(t.comp_release), "makeup": r(t.comp_makeup),
            },
        })
    }

    /// This state with the parts `patch` names changed. `profiles`: what "headphones.profile" may name.
    pub fn patched(&self, patch: &Value, profiles: &[tone::Profile]) -> Result<State, String> {
        let m = patch.as_object().ok_or("a JSON object is needed")?;
        only_keys(m, "sound", &["format", "scope", "preamp", "headphones", "eq", "leveler", "compressor"])?;
        let mut s = self.clone();
        if let Some(v) = m.get("format") {
            if v.as_u64() != Some(1) {
                return Err(format!("format: this TVIMP reads format 1, not {v}"));
            }
        }
        if let Some(v) = m.get("preamp") {
            match tone::preamp(v, "preamp")? {
                None => s.tone.preamp_auto = true,
                Some(db) => (s.tone.preamp_auto, s.tone.preamp_db) = (false, db),
            }
        }
        if let Some(h) = section(m, "headphones", &["on", "profile"])? {
            match h.get("profile") {
                None => {}
                Some(Value::Null) => s.tone.hp_profile.clear(),
                Some(Value::String(want)) if want.is_empty() => s.tone.hp_profile.clear(),
                Some(Value::String(want)) => match tone::find(profiles, want) {
                    Some(p) => s.tone.hp_profile = p.id.clone(),
                    None if *want == self.tone.hp_profile => {} // its file is gone: the setting stays as it was
                    None => {
                        let known: Vec<&str> = profiles.iter().map(|p| p.id.as_str()).collect();
                        return Err(format!("headphones.profile: there is no \"{want}\" in the headphones folder (there: {})", if known.is_empty() { "nothing yet".into() } else { known.join(", ") }));
                    }
                },
                Some(v) => return Err(format!("headphones.profile: a name or null is needed, not {v}")),
            }
            if let Some(on) = boolean(h, "headphones", "on")? {
                s.tone.hp_on = on;
            }
        }
        if let Some(e) = section(m, "eq", &["on", "bands"])? {
            if let Some(on) = boolean(e, "eq", "on")? {
                s.eq_on = on;
            }
            if let Some(v) = e.get("bands") {
                s.bands = eq_bands(v)?;
            }
        }
        if let Some(l) = section(m, "leveler", &["on", "strength", "range"])? {
            if let Some(on) = boolean(l, "leveler", "on")? {
                s.tone.lev_on = on;
            }
            for ((key, range), slot) in LEV.into_iter().zip([&mut s.tone.lev_strength, &mut s.tone.lev_range]) {
                *slot = number(l, "leveler", key, range)?.unwrap_or(*slot);
            }
        }
        if let Some(c) = section(m, "compressor", &["on", "threshold", "ratio", "knee", "attack", "release", "makeup"])? {
            if let Some(on) = boolean(c, "compressor", "on")? {
                s.tone.comp_on = on;
            }
            let t = &mut s.tone;
            let slots = [&mut t.comp_threshold, &mut t.comp_ratio, &mut t.comp_knee, &mut t.comp_attack, &mut t.comp_release, &mut t.comp_makeup];
            for ((key, range), slot) in COMP.into_iter().zip(slots) {
                *slot = number(c, "compressor", key, range)?.unwrap_or(*slot);
            }
        }
        Ok(s)
    }

    /// DSP params with only the tone in them (no knobs, no volume).
    pub fn params(&self, profiles: &[tone::Profile], rate: f64) -> Params {
        let mut p = Params { eq: self.bands, eq_bypass: !self.eq_on, ..Params::default() };
        self.tone.fill(&mut p, tone::find(profiles, &self.tone.hp_profile), None, rate);
        p
    }

    fn from_config(c: &crate::config::Config) -> State {
        let (bands, bypass) = c.sound.as_ref().and_then(|s| s.eq()).unwrap_or((eq_defaults(), false));
        State { tone: c.tone.clone(), eq_on: !bypass, bands }
    }
}

fn section<'a>(m: &'a Map<String, Value>, key: &str, known: &[&str]) -> Result<Option<&'a Map<String, Value>>, String> {
    let Some(v) = m.get(key) else { return Ok(None) };
    let o = v.as_object().ok_or_else(|| format!("{key}: an object is needed, not {v}"))?;
    only_keys(o, key, known)?;
    Ok(Some(o))
}

/// Up to 7 bands; the ones left out are flat.
fn eq_bands(v: &Value) -> Result<[Band; 7], String> {
    let list = v.as_array().ok_or("eq.bands: a list is needed")?;
    if list.len() > 7 {
        return Err(format!("eq.bands: {} bands, the EQ has 7 (a headphone profile takes up to {})", list.len(), dsp::MAX_CORRECTION));
    }
    let mut out = eq_defaults();
    for (i, v) in list.iter().enumerate() {
        let at = format!("eq.bands[{i}]");
        let mut b = tone::band(v, &at)?;
        let shelf = matches!(b.kind, EqKind::LowShelf | EqKind::HighShelf);
        if shelf {
            b.q = 1.0;
        }
        let q = if matches!(b.kind, EqKind::HighPass | EqKind::LowPass) { (0.5, 8.0) } else { (0.2, 12.0) };
        for (key, v, (lo, hi)) in [("freq", b.freq, (20.0, 20000.0)), ("gain", b.gain, (-18.0, 18.0)), ("q", b.q, q)] {
            if v < lo || v > hi {
                return Err(format!("{at}.{key}: {v} is outside {lo} to {hi} (a headphone profile allows more)"));
            }
        }
        out[i] = b;
    }
    Ok(out)
}

fn parse(bytes: &[u8]) -> Result<Value, String> {
    let body = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(bytes);
    serde_json::from_slice(body).map_err(|e| format!("not valid JSON: {e}"))
}

fn pretty(v: &Value) -> Vec<u8> {
    let mut b = serde_json::to_vec_pretty(v).unwrap_or_default();
    b.push(b'\n');
    b
}

// ── the running app ──

thread_local! {
    /// The sound as it was last written to sound.json.
    static WRITTEN: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
    static LAST_STATUS: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
    /// The edit the status answers (its hash) and what was wrong with it.
    static ANSWER: RefCell<(u64, Option<String>)> = const { RefCell::new((0, None)) };
}

fn write_status(input: u64, error: Option<&str>) {
    ANSWER.with(|a| *a.borrow_mut() = (input, error.map(str::to_string)));
    refresh_status();
}

/// The same answer with everything around it as it is now (profiles, output mode, preamp).
pub fn refresh_status() {
    let (input, error) = ANSWER.with(|a| a.borrow().clone());
    let Some(st) = crate::sound::state() else { return };
    let (profiles, bad) = crate::sound::profiles();
    let rate = crate::sound::rate();
    let p = st.params(&profiles, rate);
    let bit_perfect = crate::output::bit_perfect();
    let v = json!({
        "ok": error.is_none(),
        "error": error,
        "answers": format!("{input:016x}"),
        "heard": !bit_perfect,
        "heard_note": if bit_perfect { "Output is Bit-perfect: samples go out untouched and none of this is heard. Normal output uses it." } else { "" },
        "preamp_db": (p.preamp_db * 100.0).round() / 100.0,
        "peak_boost_db": (dsp::tone_peak_db(&p, rate) * 100.0).round() / 100.0,
        "sample_rate": rate,
        "profiles": profiles.iter().map(|p| json!({ "id": p.id, "name": p.name, "filters": p.filters.len() })).collect::<Vec<_>>(),
        "profile_errors": bad,
        "version": env!("CARGO_PKG_VERSION"),
    });
    let b = pretty(&v);
    if LAST_STATUS.with(|l| *l.borrow() != b) {
        let _ = crate::paths::write_atomic(&status_path(), &b);
        LAST_STATUS.with(|l| *l.borrow_mut() = b);
    }
}

fn seen() -> u64 {
    crate::ui::app().map_or(0, |a| a.borrow().cfg.sound_file_seen)
}

fn set_seen(h: u64) {
    if let Some(a) = crate::ui::app() {
        a.borrow_mut().cfg.sound_file_seen = h;
    }
}

/// Writes the current sound to sound.json. An edit from outside that was not applied yet goes first; one with a
/// mistake stays in the file, `files_changed` answers it in a moment.
pub fn publish() {
    let old = std::fs::read(sound_path()).ok();
    if let Some(b) = &old {
        if hash(b) != seen() {
            if !take(b, false) {
                files_changed();
            }
            return;
        }
        // nothing new to say (a save that was still waiting): an edit with a mistake and its answer stay readable
        let same = old.is_some() && crate::sound::state().is_some_and(|st| WRITTEN.with(|w| *w.borrow() == pretty(&st.to_json(crate::sound::scope()))));
        if same {
            return refresh_status();
        }
    }
    write_current(old.as_deref());
}

fn write_current(old: Option<&[u8]>) {
    let Some(st) = crate::sound::state() else { return };
    let b = pretty(&st.to_json(crate::sound::scope()));
    let h = hash(&b);
    if old != Some(b.as_slice()) {
        // the slow part (a new file) first, so nearly no time passes between the check and the swap
        let new = sound_path().with_extension("new");
        if std::fs::write(&new, &b).is_err() {
            return;
        }
        // edited again since `old` was read: that edit stays and is taken next
        if std::fs::read(sound_path()).ok().as_deref() != old {
            let _ = std::fs::remove_file(&new);
            slint::Timer::single_shot(Duration::from_millis(50), files_changed);
            return;
        }
        if std::fs::rename(&new, sound_path()).is_err() {
            return;
        }
    }
    set_seen(h);
    write_status(h, None);
    WRITTEN.with(|w| *w.borrow_mut() = b);
}

/// Applies an edited sound.json. `report`: also say what is wrong with it. True when it was applied.
fn take(bytes: &[u8], report: bool) -> bool {
    let h = hash(bytes);
    let (profiles, _) = crate::sound::profiles();
    let res = parse(bytes).and_then(|v| crate::sound::state().ok_or("not ready".to_string())?.patched(&v, &profiles));
    match res {
        Ok(st) => {
            crate::sound::apply_state(&st);
            // written back whole (a partial edit becomes the full state), the answer names the edit
            write_current(Some(bytes));
            write_status(h, None);
            true
        }
        Err(e) => {
            if report {
                set_seen(h);
                write_status(h, Some(&e));
                // the sound stays as it is: only a real change may write over this file
                if let Some(st) = crate::sound::state() {
                    WRITTEN.with(|w| *w.borrow_mut() = pretty(&st.to_json(crate::sound::scope())));
                }
                crate::player::toast(&format!("sound.json: {e}"));
            }
            false
        }
    }
}

/// Something in the config folder changed: profiles first (sound.json may name a new one), then sound.json.
fn files_changed() {
    crate::sound::reload_profiles();
    let Ok(b) = std::fs::read(sound_path()) else { return };
    if hash(&b) == seen() {
        return refresh_status();
    }
    if take(&b, false) {
        return;
    }
    // perhaps read while it was still being written: once more in a moment
    slint::Timer::single_shot(Duration::from_millis(250), || {
        if let Ok(b) = std::fs::read(sound_path()) {
            if hash(&b) != seen() {
                take(&b, true);
            }
        }
    });
}

type Stamp = Vec<(PathBuf, Option<SystemTime>, u64)>;

fn stamp(file: &Path, dir: &Path) -> Stamp {
    let of = |p: PathBuf| std::fs::metadata(&p).ok().map(|m| (p, m.modified().ok(), m.len()));
    let mut v: Stamp = of(file.to_path_buf()).into_iter().collect();
    v.extend(std::fs::read_dir(dir).into_iter().flatten().flatten().filter_map(|e| of(e.path())));
    v.sort();
    v
}

/// At the start: edits made while TVIMP was closed, then a watch on the files (a look twice a second, off the UI).
pub fn start() {
    match std::fs::read(sound_path()) {
        Ok(b) if hash(&b) != seen() => {
            take(&b, true);
        }
        _ => publish(),
    }
    let (file, dir) = (sound_path(), tone::profiles_dir());
    let _ = std::thread::Builder::new().name("sound-files".into()).spawn(move || {
        let mut last = stamp(&file, &dir);
        loop {
            std::thread::sleep(Duration::from_millis(500));
            let now = stamp(&file, &dir);
            if now != last {
                last = now;
                if slint::invoke_from_event_loop(files_changed).is_err() {
                    return;
                }
            }
        }
    });
}

// ── the command line ──

const USAGE: &str = "TVIMP --sound: read and change the sound (preamp, headphone profile, EQ, leveler, compressor)

  TVIMP --sound get                 the current sound as JSON
  TVIMP --sound set <file | ->      apply JSON from a file or from standard input; only the parts it names change
  TVIMP --sound profiles            the headphone profiles
  TVIMP --sound import <file> [name]  add a profile (TVIMP JSON or Equalizer APO / AutoEq text)
  TVIMP --sound response [Hz ...]   what the EQ and the profile do at these frequencies, in dB
  TVIMP --sound path                the folder with sound.json and headphones/
  TVIMP --sound schema              the full description of the JSON

A running TVIMP follows within a second; a closed one at its next start. Errors go to standard error, exit code 1.
";

/// `TVIMP --sound ...`. Returns the exit code.
pub fn cli(args: &[String]) -> i32 {
    match run_cli(args) {
        Ok(text) => {
            print(&text, false);
            0
        }
        Err(e) => {
            print(&format!("error: {e}\n"), true);
            1
        }
    }
}

/// The release build on Windows is not a console program: without redirected output the text goes to the console it
/// was started from.
fn print(text: &str, err: bool) {
    #[cfg(windows)]
    {
        use windows::Win32::System::Console::{AttachConsole, GetStdHandle, ATTACH_PARENT_PROCESS, STD_ERROR_HANDLE, STD_OUTPUT_HANDLE};
        let none = unsafe { GetStdHandle(if err { STD_ERROR_HANDLE } else { STD_OUTPUT_HANDLE }) }.map_or(true, |h| h.is_invalid() || h.0.is_null());
        if none && unsafe { AttachConsole(ATTACH_PARENT_PROCESS) }.is_ok() {
            if let Ok(mut f) = std::fs::OpenOptions::new().write(true).open("CONOUT$") {
                let _ = write!(f, "\r\n{}", text.replace('\n', "\r\n"));
                return;
            }
        }
    }
    let _ = if err { std::io::stderr().write_all(text.as_bytes()) } else { std::io::stdout().write_all(text.as_bytes()) };
}

fn read_input(from: &str) -> Result<Vec<u8>, String> {
    if from == "-" {
        let mut b = Vec::new();
        std::io::stdin().read_to_end(&mut b).map_err(|e| e.to_string())?;
        return Ok(b);
    }
    if from.trim_start().starts_with('{') {
        return Ok(from.as_bytes().to_vec());
    }
    std::fs::read(from).map_err(|e| format!("{from}: {e}"))
}

/// The state the files describe: sound.json, or the settings when there is none (or an unreadable one).
fn file_state(profiles: &[tone::Profile]) -> (State, String) {
    let base = State::from_config(&crate::config::Config::load());
    let doc = std::fs::read(sound_path()).ok().and_then(|b| parse(&b).ok());
    let scope = doc.as_ref().and_then(|d| d.get("scope")).and_then(Value::as_str).unwrap_or("all").to_string();
    (doc.and_then(|d| base.patched(&d, profiles).ok()).unwrap_or(base), scope)
}

fn run_cli(args: &[String]) -> Result<String, String> {
    let (profiles, bad) = tone::load_profiles(&tone::profiles_dir());
    let (state, scope) = file_state(&profiles);
    let text = |v: &Value| String::from_utf8_lossy(&pretty(v)).into_owned();
    match args.first().map(String::as_str) {
        Some("get") => Ok(text(&state.to_json(&scope))),
        Some("set") => {
            let from = args.get(1).ok_or("set: a file name or - is needed")?;
            let patch = parse(&read_input(from)?)?;
            let mut state = state;
            // TVIMP or someone else can write the file at the same moment: then the edit goes on top of theirs
            for _ in 0..3 {
                let b = pretty(&state.patched(&patch, &profiles)?.to_json(&scope));
                crate::paths::write_atomic(&sound_path(), &b).map_err(|e| e.to_string())?;
                let want = format!("{:016x}", hash(&b));
                let t0 = Instant::now();
                while t0.elapsed() < Duration::from_millis(2500) {
                    let status = std::fs::read(status_path()).ok().and_then(|b| parse(&b).ok());
                    if let Some(s) = status.filter(|s| s["answers"] == json!(want)) {
                        return Ok(text(&s));
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
                if std::fs::read(sound_path()).is_ok_and(|now| now == b) {
                    return Ok("Saved. TVIMP did not answer (closed?): it uses this at its next start.\n".into());
                }
                state = file_state(&profiles).0;
            }
            Err("sound.json kept changing under this edit, try again".into())
        }
        Some("profiles") => Ok(text(&json!({
            "profiles": profiles.iter().map(|p| {
                let mut v = json!({ "id": p.id });
                if let (Some(a), Value::Object(b)) = (v.as_object_mut(), p.to_json()) {
                    a.extend(b);
                }
                v
            }).collect::<Vec<_>>(),
            "errors": bad,
        }))),
        Some("import") => {
            let from = args.get(1).ok_or("import: a file name is needed")?;
            let body = String::from_utf8_lossy(&read_input(from)?).into_owned();
            let stem = Path::new(from).file_stem().map(|s| s.to_string_lossy().into_owned()).filter(|s| s != "-").unwrap_or("Imported".into());
            let mut p = tone::parse_profile(&body, &stem)?;
            if let Some(n) = args.get(2) {
                p.name = n.clone();
            }
            p.id = tone::free_id(&tone::profiles_dir(), &p.name);
            tone::save_profile(&tone::profiles_dir(), &p).map_err(|e| e.to_string())?;
            Ok(text(&json!({ "id": p.id, "name": p.name, "filters": p.filters.len() })))
        }
        Some("response") => {
            let mut at: Vec<f64> = Vec::new();
            for a in &args[1..] {
                at.push(a.parse::<f64>().ok().filter(|f| *f >= 10.0 && *f <= 22000.0).ok_or_else(|| format!("response: {a} is not a frequency from 10 to 22000 Hz"))?);
            }
            if at.is_empty() {
                at = [20, 30, 50, 80, 120, 200, 300, 500, 800, 1000, 1500, 2000, 3000, 4000, 5000, 6000, 7000, 7500, 8000, 9000, 10000, 12000, 14000, 16000, 18000].map(f64::from).to_vec();
            }
            let rate = 48000.0;
            let p = state.params(&profiles, rate);
            let r = |v: f64| (v * 100.0).round() / 100.0 + 0.0;
            Ok(text(&json!({
                "preamp_db": r(p.preamp_db),
                "peak_boost_db": r(dsp::tone_peak_db(&p, rate)),
                "response": at.iter().map(|f| json!({ "freq": f, "db": r(dsp::tone_response_db(&p, *f, rate)) })).collect::<Vec<_>>(),
            })))
        }
        Some("path") => Ok(format!("{}\n", crate::paths::config_dir().display())),
        Some("schema") => Ok(DOC.to_string()),
        None | Some("help" | "--help" | "-h") => Ok(USAGE.into()),
        Some(x) => Err(format!("{x}: not known\n\n{USAGE}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base() -> State {
        State { tone: Tone::default(), eq_on: true, bands: eq_defaults() }
    }

    fn hp() -> Vec<tone::Profile> {
        vec![tone::parse_profile(r#"{"name":"My Set","preamp":-3,"filters":[{"type":"peak","freq":7500,"gain":-4,"q":3}]}"#, "my-set").unwrap()]
    }

    #[test]
    fn writes_what_it_reads() {
        let s = base()
            .patched(
                &json!({
                    "preamp": -4.5, "headphones": { "on": true, "profile": "my set" },
                    "eq": { "bands": [{ "type": "low_shelf", "freq": 90, "gain": 3 }, { "freq": 7600, "gain": -4, "q": 3 }] },
                    "leveler": { "on": true, "strength": 40 }, "compressor": { "ratio": 3 }
                }),
                &hp(),
            )
            .unwrap();
        assert_eq!(s.tone.hp_profile, "my-set");
        assert_eq!((s.tone.preamp_auto, s.tone.preamp_db), (false, -4.5));
        assert_eq!(s.bands[1].freq, 7600.0);
        assert_eq!(s.bands[2..], eq_defaults()[2..]);
        assert!(s.tone.lev_on && !s.tone.comp_on && s.tone.comp_ratio == 3.0);
        let again = base().patched(&s.to_json("all"), &hp()).unwrap();
        assert_eq!(again, s);
    }

    #[test]
    fn a_part_changes_only_itself() {
        let s = base().patched(&json!({ "eq": { "bands": [{ "freq": 100, "gain": 5 }] } }), &[]).unwrap();
        let t = s.patched(&json!({ "preamp": "auto" }), &[]).unwrap();
        assert_eq!(t.bands, s.bands);
        assert!(t.tone.preamp_auto);
    }

    #[test]
    fn mistakes_are_named() {
        let e = |v: Value| base().patched(&v, &hp()).unwrap_err();
        assert!(e(json!({ "headphones": { "profile": "nope" } })).contains("my-set"));
        assert!(e(json!({ "eq": { "bands": [{ "freq": 100, "gain": 25 }] } })).starts_with("eq.bands[0].gain"));
        assert!(e(json!({ "compressor": { "ratio": 0.5 } })).starts_with("compressor.ratio"));
        assert!(e(json!({ "treble": -3 })).contains("unknown key"));
        assert!(e(json!({ "format": 2 })).contains("format"));
        assert!(e(json!({ "preamp": 20 })).contains("outside"));
    }
}
