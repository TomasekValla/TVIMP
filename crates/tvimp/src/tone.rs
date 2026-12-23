//! The sound that belongs to the listener's gear, not to a track: the preamp, headphone profiles (parametric filters
//! kept as files) and the experimental dynamics. `sound_file` puts the same state into a JSON file for scripts and
//! AI agents; this module holds the data, reads and writes profiles, and fills the player's DSP params.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use tvimp_audio::dsp::{self, Band, CompressorParams, EqKind, LevelerParams, Params, MAX_CORRECTION};

/// Saved in the settings.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Tone {
    /// The preamp follows the boosts by itself; off: `preamp_db`.
    pub preamp_auto: bool,
    pub preamp_db: f64,
    pub hp_on: bool,
    /// The chosen headphone profile (its file name without ".json"); empty: none.
    pub hp_profile: String,
    pub lev_on: bool,
    pub lev_strength: f64,
    pub lev_range: f64,
    pub comp_on: bool,
    pub comp_threshold: f64,
    pub comp_ratio: f64,
    pub comp_knee: f64,
    pub comp_attack: f64,
    pub comp_release: f64,
    pub comp_makeup: f64,
}

impl Default for Tone {
    fn default() -> Self {
        let (l, c) = (LevelerParams::default(), CompressorParams::default());
        Tone {
            preamp_auto: false,
            preamp_db: 0.0,
            hp_on: false,
            hp_profile: String::new(),
            lev_on: false,
            lev_strength: l.strength,
            lev_range: l.range_db,
            comp_on: false,
            comp_threshold: c.threshold_db,
            comp_ratio: c.ratio,
            comp_knee: c.knee_db,
            comp_attack: c.attack_ms,
            comp_release: c.release_ms,
            comp_makeup: c.makeup_db,
        }
    }
}

impl Tone {
    /// Adds the preamp, the profile's filters and the dynamics to the deck's and EQ's params.
    /// `reference`: the loudness of the whole track (the leveler evens out towards it).
    pub fn fill(&self, p: &mut Params, profile: Option<&Profile>, reference: Option<f64>, rate: f64) {
        let profile = profile.filter(|_| self.hp_on);
        p.correction = profile.map(|h| h.filters.clone()).unwrap_or_default();
        p.preamp_db = if self.preamp_auto { -dsp::tone_peak_db(p, rate) } else { self.preamp_db + profile.map_or(0.0, |h| h.preamp_db(rate)) };
        if p.preamp_db.abs() < 0.005 {
            p.preamp_db = 0.0;
        }
        p.leveler = LevelerParams { on: self.lev_on, strength: self.lev_strength, range_db: self.lev_range, reference: reference.unwrap_or(LevelerParams::default().reference) };
        p.compressor = CompressorParams {
            on: self.comp_on,
            threshold_db: self.comp_threshold,
            ratio: self.comp_ratio,
            knee_db: self.comp_knee,
            attack_ms: self.comp_attack,
            release_ms: self.comp_release,
            makeup_db: self.comp_makeup,
        };
    }
}

// ── headphone profiles ──

#[derive(Debug, Clone, PartialEq)]
pub struct Profile {
    /// The file name without ".json".
    pub id: String,
    pub name: String,
    pub note: String,
    /// `None`: "auto", as much as the profile's own filters boost.
    pub preamp: Option<f64>,
    pub filters: Vec<Band>,
}

impl Profile {
    pub fn preamp_db(&self, rate: f64) -> f64 {
        self.preamp.unwrap_or_else(|| {
            let p = Params { correction: self.filters.clone(), ..Params::default() };
            -dsp::tone_peak_db(&p, rate)
        })
    }

    pub fn to_json(&self) -> Value {
        let mut m = Map::new();
        m.insert("name".into(), json!(self.name));
        if !self.note.is_empty() {
            m.insert("note".into(), json!(self.note));
        }
        m.insert("preamp".into(), self.preamp.map_or(json!("auto"), |v| json!(v)));
        m.insert("filters".into(), Value::Array(self.filters.iter().map(band_json).collect()));
        Value::Object(m)
    }
}

pub const FREQ: (f64, f64) = (10.0, 22000.0);
pub const GAIN: (f64, f64) = (-30.0, 30.0);
pub const Q: (f64, f64) = (0.1, 30.0);
pub const PREAMP: (f64, f64) = (-30.0, 12.0);

/// Type names as the JSON files use them (the first is what TVIMP writes), and Equalizer APO's.
const KINDS: [(EqKind, &[&str]); 6] = [
    (EqKind::Peaking, &["peak", "peaking", "bell", "pk", "peq"]),
    (EqKind::LowShelf, &["low_shelf", "lowshelf", "ls", "lsc", "lsq"]),
    (EqKind::HighShelf, &["high_shelf", "highshelf", "hs", "hsc", "hsq"]),
    (EqKind::HighPass, &["low_cut", "lowcut", "high_pass", "highpass", "hp", "hpq"]),
    (EqKind::LowPass, &["high_cut", "highcut", "low_pass", "lowpass", "lp", "lpq"]),
    (EqKind::Notch, &["notch", "no"]),
];

pub fn kind_name(k: EqKind) -> &'static str {
    KINDS.iter().find(|x| x.0 == k).map_or("peak", |x| x.1[0])
}

fn kind_named(s: &str) -> Option<EqKind> {
    let s = s.trim().to_lowercase().replace([' ', '-'], "_");
    KINDS.iter().find(|k| k.1.contains(&s.as_str())).map(|k| k.0)
}

pub fn has_gain(k: EqKind) -> bool {
    matches!(k, EqKind::Peaking | EqKind::LowShelf | EqKind::HighShelf)
}

fn round(v: f64, digits: i32) -> f64 {
    let k = 10f64.powi(digits);
    (v * k).round() / k + 0.0
}

pub fn band_json(b: &Band) -> Value {
    let mut m = Map::new();
    m.insert("type".into(), json!(kind_name(b.kind)));
    m.insert("freq".into(), json!(round(b.freq, 1)));
    if has_gain(b.kind) {
        m.insert("gain".into(), json!(round(b.gain, 2)));
    }
    m.insert("q".into(), json!(round(b.q, 3)));
    if !b.on {
        m.insert("on".into(), json!(false));
    }
    Value::Object(m)
}

/// Only these keys: a typo ("frequency") is an error, not a silently ignored setting.
pub fn only_keys(m: &Map<String, Value>, at: &str, known: &[&str]) -> Result<(), String> {
    match m.keys().find(|k| !known.contains(&k.as_str()) && !k.starts_with('$') && !k.starts_with('_')) {
        Some(k) => Err(format!("{at}: unknown key \"{k}\" (known: {})", known.join(", "))),
        None => Ok(()),
    }
}

pub fn number(m: &Map<String, Value>, at: &str, key: &str, (lo, hi): (f64, f64)) -> Result<Option<f64>, String> {
    let Some(v) = m.get(key) else { return Ok(None) };
    let n = v.as_f64().ok_or_else(|| format!("{at}.{key}: a number is needed, not {v}"))?;
    if n < lo || n > hi {
        return Err(format!("{at}.{key}: {n} is outside {lo} to {hi}"));
    }
    Ok(Some(n))
}

pub fn boolean(m: &Map<String, Value>, at: &str, key: &str) -> Result<Option<bool>, String> {
    match m.get(key) {
        None => Ok(None),
        Some(v) => v.as_bool().map(Some).ok_or_else(|| format!("{at}.{key}: true or false is needed, not {v}")),
    }
}

/// `"auto"` (= `None`) or dB.
pub fn preamp(v: &Value, at: &str) -> Result<Option<f64>, String> {
    match v {
        Value::String(s) if s.eq_ignore_ascii_case("auto") => Ok(None),
        Value::Number(n) => {
            let n = n.as_f64().unwrap_or(0.0);
            if n < PREAMP.0 || n > PREAMP.1 {
                return Err(format!("{at}: {n} dB is outside {} to {}", PREAMP.0, PREAMP.1));
            }
            Ok(Some(n))
        }
        _ => Err(format!("{at}: \"auto\" or a number of dB is needed, not {v}")),
    }
}

pub fn band(v: &Value, at: &str) -> Result<Band, String> {
    let m = v.as_object().ok_or_else(|| format!("{at}: an object like {{\"type\": \"peak\", \"freq\": 7500, \"gain\": -4, \"q\": 3}} is needed"))?;
    only_keys(m, at, &["type", "freq", "gain", "q", "on"])?;
    let kind = match m.get("type") {
        None => EqKind::Peaking,
        Some(t) => t.as_str().and_then(kind_named).ok_or_else(|| format!("{at}.type: {t} is not one of {}", KINDS.map(|k| k.1[0]).join(", ")))?,
    };
    let freq = number(m, at, "freq", FREQ)?.ok_or_else(|| format!("{at}: \"freq\" (Hz) is missing"))?;
    let gain = number(m, at, "gain", GAIN)?;
    if gain.is_none() && has_gain(kind) {
        return Err(format!("{at}: \"gain\" (dB) is missing"));
    }
    let q = number(m, at, "q", Q)?.unwrap_or(if kind == EqKind::Peaking { 1.0 } else { 0.71 });
    Ok(Band { kind, freq, gain: if has_gain(kind) { gain.unwrap_or(0.0) } else { 0.0 }, q, on: boolean(m, at, "on")?.unwrap_or(true) })
}

/// A profile from its JSON text or from Equalizer APO / AutoEq text ("Filter 1: ON PK Fc 7500 Hz Gain -4 dB Q 3").
pub fn parse_profile(text: &str, id: &str) -> Result<Profile, String> {
    let text = text.trim_start_matches('\u{feff}').trim();
    if text.starts_with('{') {
        let v: Value = serde_json::from_str(text).map_err(|e| format!("not valid JSON: {e}"))?;
        return profile_from(&v, id);
    }
    parse_apo(text, id)
}

fn profile_from(v: &Value, id: &str) -> Result<Profile, String> {
    let m = v.as_object().ok_or("a JSON object is needed")?;
    only_keys(m, "profile", &["name", "note", "preamp", "filters"])?;
    let text = |k: &str| m.get(k).and_then(Value::as_str).unwrap_or("").trim().to_string();
    let list = m.get("filters").and_then(Value::as_array).ok_or("\"filters\": a list is needed")?;
    if list.len() > MAX_CORRECTION {
        return Err(format!("{} filters: the most is {MAX_CORRECTION}", list.len()));
    }
    let filters = list.iter().enumerate().map(|(i, f)| band(f, &format!("filters[{i}]"))).collect::<Result<Vec<_>, _>>()?;
    let name = text("name");
    Ok(Profile {
        id: id.to_string(),
        name: if name.is_empty() { id.to_string() } else { name },
        note: text("note"),
        preamp: m.get("preamp").map_or(Ok(None), |p| preamp(p, "preamp"))?,
        filters,
    })
}

fn parse_apo(text: &str, id: &str) -> Result<Profile, String> {
    let mut p = Profile { id: id.to_string(), name: id.to_string(), note: String::new(), preamp: None, filters: Vec::new() };
    for (n, line) in text.lines().enumerate() {
        let line = line.trim();
        let Some((head, rest)) = line.split_once(':') else { continue };
        let head = head.trim().to_lowercase();
        let at = format!("line {}", n + 1);
        // "7,5" as some tools write it
        let words: Vec<String> = rest.split_whitespace().map(|w| w.replace(',', ".")).collect();
        let after = |key: &str| words.iter().position(|w| w.eq_ignore_ascii_case(key)).and_then(|i| words.get(i + 1)).and_then(|w| w.parse::<f64>().ok());
        if head == "preamp" {
            let v = words.first().and_then(|w| w.trim_end_matches(|c: char| c.is_alphabetic()).parse::<f64>().ok()).ok_or_else(|| format!("{at}: no number in the preamp"))?;
            p.preamp = preamp(&json!(v), &at)?;
        } else if head.starts_with("filter") {
            let on = !words.first().is_some_and(|w| w.eq_ignore_ascii_case("off"));
            let Some(kind) = words.iter().take(2).find_map(|w| kind_named(w)) else {
                // "Filter 7: ON None" is an empty slot; anything else would silently change the sound
                if words.iter().any(|w| w.eq_ignore_ascii_case("none")) || words.is_empty() {
                    continue;
                }
                return Err(format!("{at}: TVIMP does not know this filter type: {rest}"));
            };
            let mut m = Map::new();
            m.insert("type".into(), json!(kind_name(kind)));
            m.insert("on".into(), json!(on));
            for (key, name) in [("fc", "freq"), ("gain", "gain"), ("q", "q")] {
                if let Some(v) = after(key) {
                    m.insert(name.into(), json!(v));
                }
            }
            p.filters.push(band(&Value::Object(m), &at)?);
        }
    }
    if p.filters.is_empty() {
        return Err("no filters found (TVIMP reads its own JSON and Equalizer APO text)".into());
    }
    if p.filters.len() > MAX_CORRECTION {
        return Err(format!("{} filters: the most is {MAX_CORRECTION}", p.filters.len()));
    }
    Ok(p)
}

pub fn profiles_dir() -> PathBuf {
    let p = crate::paths::config_dir().join("headphones");
    let _ = std::fs::create_dir_all(&p);
    p
}

/// Every readable profile by name, and what is wrong with the others.
pub fn load_profiles(dir: &Path) -> (Vec<Profile>, Vec<String>) {
    let (mut ok, mut bad) = (Vec::new(), Vec::new());
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = e.path();
        if !path.extension().is_some_and(|x| x.eq_ignore_ascii_case("json")) {
            continue;
        }
        let id = path.file_stem().unwrap_or_default().to_string_lossy().into_owned();
        match std::fs::read_to_string(&path).map_err(|e| e.to_string()).and_then(|t| parse_profile(&t, &id)) {
            Ok(p) => ok.push(p),
            Err(e) => bad.push(format!("headphones/{id}.json: {e}")),
        }
    }
    ok.sort_by_key(|p| (p.name.to_lowercase(), p.id.clone()));
    bad.sort();
    (ok, bad)
}

/// A profile by its file name or its display name.
pub fn find<'a>(list: &'a [Profile], want: &str) -> Option<&'a Profile> {
    list.iter().find(|p| p.id == want).or_else(|| list.iter().find(|p| p.name.eq_ignore_ascii_case(want) || p.id.eq_ignore_ascii_case(want)))
}

pub fn save_profile(dir: &Path, p: &Profile) -> std::io::Result<()> {
    let text = serde_json::to_string_pretty(&p.to_json()).unwrap_or_default();
    crate::paths::write_atomic(&dir.join(format!("{}.json", p.id)), text.as_bytes())
}

/// A file name for a new profile that no other has.
pub fn free_id(dir: &Path, name: &str) -> String {
    let base: String = name.to_lowercase().chars().map(|c| if c.is_alphanumeric() { c } else { '-' }).collect();
    let base = base.split('-').filter(|s| !s.is_empty()).collect::<Vec<_>>().join("-");
    let base: String = if base.is_empty() { "headphones".into() } else { base.chars().take(48).collect() };
    (1..).map(|n| if n == 1 { base.clone() } else { format!("{base}-{n}") }).find(|id| !dir.join(format!("{id}.json")).exists()).unwrap_or(base)
}

#[cfg(test)]
mod tests {
    use super::*;

    const APO: &str = "Preamp: -6.2 dB\nFilter 1: ON LSC Fc 105 Hz Gain 4.5 dB Q 0.70\nFilter 2: ON PK Fc 7500 Hz Gain -4,5 dB Q 3.00\nFilter 3: OFF HSC Fc 10000 Hz Gain 2 dB Q 0.70\nFilter 4: ON None\n";

    #[test]
    fn reads_apo_text_and_its_own_json() {
        let p = parse_profile(APO, "x").unwrap();
        assert_eq!(p.preamp, Some(-6.2));
        assert_eq!(p.filters.len(), 3);
        assert_eq!(p.filters[1], Band { kind: EqKind::Peaking, freq: 7500.0, gain: -4.5, q: 3.0, on: true });
        assert!(!p.filters[2].on);
        let back = parse_profile(&serde_json::to_string(&p.to_json()).unwrap(), "x").unwrap();
        assert_eq!(back, p);
    }

    #[test]
    fn errors_say_where() {
        let e = |t: &str| parse_profile(t, "x").unwrap_err();
        assert!(e(r#"{"filters":[{"freq":100,"gain":1},{"freq":90000,"gain":1}]}"#).starts_with("filters[1].freq"));
        assert!(e(r#"{"filters":[{"frequency":100,"gain":1}]}"#).contains("unknown key \"frequency\""));
        assert!(e(r#"{"filters":[{"freq":100}]}"#).contains("gain"));
        assert!(e(r#"{"filters":[{"type":"bump","freq":100,"gain":1}]}"#).contains("low_shelf"));
        assert!(e("Filter 1: ON AP Fc 100 Hz Q 1").contains("line 1"));
        assert!(e("hello").contains("no filters"));
    }

    #[test]
    fn preamp_auto_and_manual() {
        let hp = Profile { id: "x".into(), name: "x".into(), note: String::new(), preamp: None, filters: vec![Band { kind: EqKind::Peaking, freq: 3000.0, gain: 5.0, q: 1.0, on: true }] };
        let mut t = Tone { hp_on: true, preamp_db: -1.0, ..Tone::default() };
        let run = |t: &Tone| {
            let mut p = Params::default();
            t.fill(&mut p, Some(&hp), None, 48000.0);
            p
        };
        assert!((run(&t).preamp_db + 6.0).abs() < 0.02, "manual adds the profile's own");
        t.preamp_auto = true;
        assert!((run(&t).preamp_db + 5.0).abs() < 0.02);
        t.hp_on = false;
        assert!(run(&t).neutral(), "switched off, the samples stay as they are");
    }
}
