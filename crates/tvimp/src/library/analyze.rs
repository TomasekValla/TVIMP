//! One decoding pass per file for loudness (EBU R128 integrated, like the naTiVeFS player and the TVFS server's
//! `ffmpeg ebur128`) and tempo (a port of the TVFS server's `bpmAnalyzer.js`). Files the built-in decoder cannot
//! read are decoded by ffmpeg into a pipe.

use std::io::Read;
use std::path::Path;

use ebur128::{EbuR128, Mode};

/// Tempo analysis rate and length (the server's values).
const BPM_RATE: f64 = 11025.0;
const BPM_MAX_SECONDS: f64 = 300.0;

#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub struct Analysis {
    pub lufs: Option<f32>,
    pub bpm: Option<f32>,
}

/// Feeds decoded audio to the loudness meter and a mono ~11 kHz copy for the tempo.
struct Sink {
    meter: Option<EbuR128>,
    channels: usize,
    ratio: f64,
    acc: f64,
    acc_n: u32,
    phase: f64,
    mono: Vec<f32>,
    mono_max: usize,
}

impl Sink {
    fn new(rate: u32, channels: u16) -> Self {
        let ch = channels.max(1) as usize;
        Sink {
            meter: EbuR128::new(ch as u32, rate, Mode::I).ok(),
            channels: ch,
            ratio: rate as f64 / BPM_RATE,
            acc: 0.0,
            acc_n: 0,
            phase: 0.0,
            mono: Vec::with_capacity((BPM_RATE * 60.0) as usize),
            mono_max: (BPM_RATE * BPM_MAX_SECONDS) as usize,
        }
    }

    /// Interleaved, left-justified i32 samples (full scale = 2^31).
    fn push(&mut self, buf: &[i32]) {
        if self.meter.as_mut().is_some_and(|m| m.add_frames_i32(buf).is_err()) {
            self.meter = None;
        }
        if self.mono.len() >= self.mono_max {
            return;
        }
        // box-filter downsampling to ~11 kHz: enough for the energy envelope of kicks and snares
        for fr in buf.chunks_exact(self.channels) {
            let m: f64 = fr.iter().map(|s| *s as f64).sum::<f64>() / (self.channels as f64 * 2_147_483_648.0);
            self.acc += m;
            self.acc_n += 1;
            self.phase += 1.0;
            if self.phase >= self.ratio {
                self.phase -= self.ratio;
                self.mono.push((self.acc / self.acc_n as f64) as f32);
                self.acc = 0.0;
                self.acc_n = 0;
                if self.mono.len() >= self.mono_max {
                    break;
                }
            }
        }
    }

    fn finish(self, complete: bool) -> Analysis {
        let lufs = self.meter.filter(|_| complete).and_then(|m| m.loudness_global().ok()).filter(|l| l.is_finite() && *l > -70.0).map(|l| (l * 10.0).round() as f32 / 10.0);
        Analysis { lufs, bpm: detect_bpm(&self.mono, BPM_RATE).map(|b| b as f32) }
    }
}

/// Takes the decoded samples of a whole file.
pub trait Samples {
    /// The format, before the first samples (again when a broken file is started over with ffmpeg).
    fn start(&mut self, rate: u32, channels: u16, seconds: Option<f64>);
    /// Interleaved, left-justified i32 samples. False: stop, nobody needs the rest.
    fn push(&mut self, buf: &[i32]) -> bool;
    /// Enough was read to use a file that breaks off in the middle.
    fn enough(&self) -> bool;
}

struct Reader<'a> {
    sink: Option<Sink>,
    stop: &'a dyn Fn() -> bool,
    stopped: bool,
}

impl Samples for Reader<'_> {
    fn start(&mut self, rate: u32, channels: u16, _: Option<f64>) {
        self.sink = Some(Sink::new(rate, channels));
    }
    fn push(&mut self, buf: &[i32]) -> bool {
        if let Some(s) = &mut self.sink {
            s.push(buf);
        }
        self.stopped = (self.stop)();
        !self.stopped
    }
    fn enough(&self) -> bool {
        self.sink.as_ref().is_some_and(|s| s.mono.len() >= BPM_RATE as usize * 3)
    }
}

/// `stop`: asked all the time while the file is read; true ends it early, without a result (`None`).
pub fn analyze(path: &Path, rate: Option<u32>, channels: Option<u16>, stop: &dyn Fn() -> bool) -> Result<Option<Analysis>, String> {
    let mut r = Reader { sink: None, stop, stopped: false };
    let complete = decode_all(path, rate, channels, &mut r)?;
    if r.stopped {
        return Ok(None);
    }
    Ok(Some(r.sink.ok_or("nothing decoded")?.finish(complete)))
}

/// Decodes a file with the built-in decoder, or with ffmpeg when that cannot read it (`rate` and `channels`: its
/// format, known from the scan). True: to its very end.
pub fn decode_all(path: &Path, rate: Option<u32>, channels: Option<u16>, to: &mut impl Samples) -> Result<bool, String> {
    match decode_builtin(path, to) {
        Ok(a) => Ok(a),
        Err(e) => match (rate, channels) {
            (Some(r), Some(c)) => decode_ffmpeg(path, r, c, to).map_err(|e2| format!("{e}; ffmpeg: {e2}")),
            _ => Err(e),
        },
    }
}

fn decode_builtin(path: &Path, to: &mut impl Samples) -> Result<bool, String> {
    let mut dec = tvimp_audio::decode::Decoder::open_path(path).map_err(|e| e.to_string())?;
    let info = dec.info().clone();
    to.start(info.rate, info.channels, dec.total_frames().map(|n| n as f64 / info.rate.max(1) as f64));
    let mut buf = Vec::new();
    loop {
        buf.clear();
        match dec.next(&mut buf) {
            Ok(true) => {
                if !to.push(&buf) {
                    return Ok(false);
                }
            }
            Ok(false) => return Ok(true),
            Err(_) if to.enough() => return Ok(false),
            Err(_) => return Err("decoding failed".into()),
        }
    }
}

fn decode_ffmpeg(path: &Path, rate: u32, channels: u16, to: &mut impl Samples) -> Result<bool, String> {
    let exe = crate::sys::ffmpeg().ok_or("ffmpeg not found")?;
    let ch = channels.clamp(1, 8);
    let mut cmd = crate::sys::quiet(exe);
    cmd.args(["-v", "error", "-nostdin", "-i"])
        .arg(path)
        .args(["-vn", "-ac", &ch.to_string(), "-ar", &rate.to_string(), "-f", "s32le", "-acodec", "pcm_s32le", "-"])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null());
    let mut child = cmd.spawn().map_err(|e| e.to_string())?;
    let mut out = child.stdout.take().ok_or("no pipe")?;
    to.start(rate, ch, None);
    let frame_bytes = 4 * ch as usize;
    let mut raw = vec![0u8; frame_bytes * 8192];
    let mut have = 0usize;
    let mut samples = Vec::with_capacity(8192 * ch as usize);
    loop {
        let n = out.read(&mut raw[have..]).map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        have += n;
        let whole = have / frame_bytes * frame_bytes;
        samples.clear();
        samples.extend(raw[..whole].chunks_exact(4).map(|b| i32::from_le_bytes([b[0], b[1], b[2], b[3]])));
        if !to.push(&samples) {
            let _ = child.kill();
            let _ = child.wait();
            return Ok(false);
        }
        raw.copy_within(whole..have, 0);
        have -= whole;
    }
    Ok(child.wait().map(|s| s.success()).unwrap_or(false))
}

/// Tempo of a mono signal at `rate` Hz, 55-190 BPM (`bpmAnalyzer.js`: RMS envelope, half-wave rectified
/// derivative, autocorrelation, the first strong peak from the fast end so a half-tempo harmonic does not win).
pub fn detect_bpm(samples: &[f32], rate: f64) -> Option<u32> {
    const WIN: usize = 512;
    const HOP: usize = 256;
    if samples.len() < (rate * 3.0) as usize || samples.len() < WIN {
        return None;
    }
    let frames = (samples.len() - WIN) / HOP;
    if frames < 100 {
        return None;
    }
    // running sum of squares for the windowed RMS
    let mut sq = Vec::with_capacity(samples.len() + 1);
    sq.push(0.0f64);
    let mut acc = 0.0f64;
    for s in samples {
        acc += (*s as f64) * (*s as f64);
        sq.push(acc);
    }
    let env: Vec<f64> = (0..frames).map(|f| ((sq[f * HOP + WIN] - sq[f * HOP]) / WIN as f64).max(0.0).sqrt()).collect();
    let mut onset = vec![0.0f64; frames];
    for f in 1..frames {
        onset[f] = (env[f] - env[f - 1]).max(0.0);
    }
    let mean = onset.iter().sum::<f64>() / frames as f64;
    for o in &mut onset {
        *o -= mean;
    }
    let hop_sec = HOP as f64 / rate;
    let min_lag = ((60.0 / 190.0) / hop_sec).round() as usize;
    let max_lag = ((60.0 / 55.0) / hop_sec).round() as usize;
    if max_lag + 1 >= frames {
        return None;
    }
    let mut scores = vec![0.0f64; max_lag + 1];
    let mut best = f64::NEG_INFINITY;
    for lag in min_lag..=max_lag {
        let s: f64 = onset[..frames - lag].iter().zip(&onset[lag..]).map(|(a, b)| a * b).sum::<f64>() / (frames - lag) as f64;
        scores[lag] = s;
        best = best.max(s);
    }
    if !best.is_finite() || best <= 0.0 {
        return None;
    }
    let mut pick = None;
    for lag in (min_lag + 1)..max_lag {
        if scores[lag] >= scores[lag - 1] && scores[lag] >= scores[lag + 1] && scores[lag] >= best * 0.68 {
            pick = Some(lag);
            break;
        }
    }
    let lag = pick.or_else(|| (min_lag..=max_lag).find(|l| scores[*l] == best))?;
    Some((60.0 / (lag as f64 * hop_sec)).round() as u32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn click_track_tempo() {
        // 128 BPM clicks with a bit of decay
        let rate = BPM_RATE;
        let period = (rate * 60.0 / 128.0) as usize;
        let n = (rate * 30.0) as usize;
        let s: Vec<f32> = (0..n).map(|i| { let k = i % period; if k < 400 { (1.0 - k as f32 / 400.0) * if i % 2 == 0 { 0.8 } else { -0.8 } } else { 0.0 } }).collect();
        let b = detect_bpm(&s, rate).unwrap();
        assert!((126..=130).contains(&b), "got {b}");
    }
}
