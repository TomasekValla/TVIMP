//! Sample-rate conversion for shared mode. Windows' own converter (`AUTOCONVERTPCM`) is a cheap one: hi-res files
//! (88.2 / 96 / 192 kHz) played to a 48 kHz device (Bluetooth headphones, most mixers) came out rough and grainy,
//! while bit-perfect (no conversion) and players with their own converter sounded clean. So the stream is opened at
//! the mixer's rate and converted here: a windowed-sinc filter (Kaiser window, ~100 dB stop band), flat to 20 kHz,
//! whatever lies above the new Nyquist removed before it can fold back into the audible range.

/// Stop-band attenuation the filter is designed for (dB).
const ATTEN: f64 = 100.0;
/// The flat band ends here (Hz) or at 90 % of the lower Nyquist, whichever is lower.
const PASS_HZ: f64 = 20_000.0;
/// Kernel table resolution: positions per input sample (linear interpolation in between).
const PHASES: usize = 512;

pub struct Resampler {
    ch: usize,
    /// input samples per output sample
    step: f64,
    /// kernel half width in input samples
    half: usize,
    /// one side of the symmetric kernel, `half * PHASES + 2` points
    table: Vec<f32>,
    /// interleaved input not yet used up (plus the history the kernel looks back at)
    buf: Vec<f32>,
    /// the input frame (index into `buf`) the next output sits on, and how far past it
    pos: usize,
    frac: f64,
    scratch: Vec<i32>,
}

fn bessel_i0(x: f64) -> f64 {
    let (mut sum, mut term, mut k) = (1.0, 1.0, 1.0);
    loop {
        term *= (x / (2.0 * k)) * (x / (2.0 * k));
        sum += term;
        if term < sum * 1e-12 {
            return sum;
        }
        k += 1.0;
    }
}

impl Resampler {
    pub fn new(in_rate: u32, out_rate: u32, channels: usize) -> Resampler {
        let (fi, fo) = (in_rate as f64, out_rate as f64);
        let low = fi.min(fo);
        let pass = PASS_HZ.min(low * 0.45);
        // what lies above `stop` would fold back below `pass` (downsampling) / images start there (upsampling)
        let stop = low - pass;
        let cutoff = (pass + stop) / 2.0 / fi; // cycles per input sample
        let width = 2.0 * std::f64::consts::PI * (stop - pass) / fi;
        let taps = ((ATTEN - 8.0) / (2.285 * width)).ceil() as usize + 1;
        let half = taps.div_ceil(2).max(4);
        let beta = 0.1102 * (ATTEN - 8.7);
        let i0b = bessel_i0(beta);
        let table: Vec<f32> = (0..half * PHASES + 2)
            .map(|j| {
                let d = j as f64 / PHASES as f64;
                if d >= half as f64 {
                    return 0.0;
                }
                let x = 2.0 * cutoff * d;
                let sinc = if x.abs() < 1e-12 { 1.0 } else { (std::f64::consts::PI * x).sin() / (std::f64::consts::PI * x) };
                let r = d / half as f64;
                let w = bessel_i0(beta * (1.0 - r * r).max(0.0).sqrt()) / i0b;
                (2.0 * cutoff * sinc * w) as f32
            })
            .collect();
        Resampler {
            ch: channels.max(1),
            step: fi / fo,
            half,
            table,
            // the kernel looks `half` frames back: silence before the start
            buf: vec![0.0; half * channels.max(1)],
            pos: half,
            frac: 0.0,
            scratch: Vec::new(),
        }
    }

    /// The kernel's weight at `d` input samples from the output's position.
    #[inline]
    fn weight(&self, d: f64) -> f32 {
        let x = d.abs() * PHASES as f64;
        let j = x as usize;
        if j + 1 >= self.table.len() {
            return 0.0;
        }
        let t = (x - j as f64) as f32;
        self.table[j] + (self.table[j + 1] - self.table[j]) * t
    }

    fn frames(&self) -> usize {
        self.buf.len() / self.ch
    }

    /// Fills `out` (interleaved, the device's rate) from `fill` (interleaved, the source's rate, like the output's own
    /// fill). Returns how many source samples `fill` could not give (an underrun or the end; silence is used).
    pub fn process(&mut self, out: &mut [i32], fill: &mut dyn FnMut(&mut [i32]) -> usize) -> usize {
        let ch = self.ch;
        let n = out.len() / ch;
        if n == 0 {
            return 0;
        }
        // the input this block needs, asked for at once
        let last = self.pos as f64 + self.frac + self.step * (n - 1) as f64;
        let need = last.floor() as usize + self.half + 1;
        let mut short = 0;
        if need > self.frames() {
            let k = (need - self.frames()) * ch;
            self.scratch.resize(k, 0);
            let got = fill(&mut self.scratch[..k]).min(k);
            short = k - got;
            self.buf.extend(self.scratch[..got].iter().map(|s| *s as f32 / 2_147_483_648.0));
            self.buf.resize(self.buf.len() + short, 0.0);
        }
        let half = self.half as isize;
        for o in 0..n {
            let base = self.pos as isize;
            let mut acc = [0f32; 8];
            for k in (1 - half)..=half {
                let w = self.weight(k as f64 - self.frac);
                if w == 0.0 {
                    continue;
                }
                let at = (base + k) as usize * ch;
                for c in 0..ch.min(8) {
                    acc[c] += self.buf[at + c] * w;
                }
            }
            for c in 0..ch {
                let v = if c < 8 { acc[c] } else { 0.0 };
                out[o * ch + c] = (v as f64 * 2_147_483_648.0).clamp(i32::MIN as f64, i32::MAX as f64) as i32;
            }
            self.frac += self.step;
            let adv = self.frac.floor();
            self.frac -= adv;
            self.pos += adv as usize;
        }
        // drop what the kernel will never look at again
        let keep_from = self.pos.saturating_sub(self.half);
        if keep_from > 4096 {
            self.buf.drain(..keep_from * ch);
            self.pos -= keep_from;
        }
        short
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Converts `secs` of a sine (amplitude 0.5) and returns the output (one channel).
    fn run(fi: u32, fo: u32, hz: f64, secs: f64) -> Vec<f64> {
        let mut r = Resampler::new(fi, fo, 2);
        let total = (fi as f64 * secs) as usize;
        let mut t = 0usize;
        let mut src = move |buf: &mut [i32]| -> usize {
            let mut n = 0;
            for fr in buf.chunks_exact_mut(2) {
                if t >= total {
                    break;
                }
                let v = (0.5 * (2.0 * std::f64::consts::PI * hz * t as f64 / fi as f64).sin() * 2_147_483_648.0) as i32;
                fr[0] = v;
                fr[1] = v;
                t += 1;
                n += 2;
            }
            n
        };
        let frames = (fo as f64 * secs) as usize;
        let mut out = vec![0i32; frames * 2];
        // in device-sized blocks, like the output loop
        for chunk in out.chunks_mut(480 * 2) {
            r.process(chunk, &mut src);
        }
        out.chunks_exact(2).map(|f| f[0] as f64 / 2_147_483_648.0).collect()
    }

    /// Amplitude of `hz` in `x` (rate `fs`) and what is left over (RMS) once it is taken out, over the middle part.
    fn fit(x: &[f64], fs: f64, hz: f64) -> (f64, f64) {
        let mid = &x[x.len() / 4..x.len() * 3 / 4];
        let off = x.len() / 4;
        let (mut s, mut c) = (0.0, 0.0);
        for (i, v) in mid.iter().enumerate() {
            let ph = 2.0 * std::f64::consts::PI * hz * (i + off) as f64 / fs;
            s += v * ph.sin();
            c += v * ph.cos();
        }
        let (s, c) = (2.0 * s / mid.len() as f64, 2.0 * c / mid.len() as f64);
        let mut rest = 0.0;
        for (i, v) in mid.iter().enumerate() {
            let ph = 2.0 * std::f64::consts::PI * hz * (i + off) as f64 / fs;
            let e = v - s * ph.sin() - c * ph.cos();
            rest += e * e;
        }
        ((s * s + c * c).sqrt(), (rest / mid.len() as f64).sqrt())
    }

    fn db(x: f64) -> f64 {
        20.0 * x.max(1e-12).log10()
    }

    #[test]
    fn hi_res_to_48k_is_clean() {
        for fi in [88_200u32, 96_000, 176_400, 192_000] {
            for hz in [1_000.0, 10_000.0, 19_000.0] {
                let y = run(fi, 48_000, hz, 0.5);
                let (amp, rest) = fit(&y, 48_000.0, hz);
                assert!((db(amp / 0.5)).abs() < 0.05, "{fi} Hz, {hz} Hz tone: level {:.3} dB", db(amp / 0.5));
                assert!(db(rest / 0.5) < -90.0, "{fi} Hz, {hz} Hz tone: noise and distortion {:.1} dB", db(rest / 0.5));
            }
        }
    }

    #[test]
    fn cd_rate_to_48k_is_clean() {
        for hz in [1_000.0, 15_000.0, 19_500.0] {
            let y = run(44_100, 48_000, hz, 0.5);
            let (amp, rest) = fit(&y, 48_000.0, hz);
            assert!((db(amp / 0.5)).abs() < 0.05, "{hz} Hz: level {:.3} dB", db(amp / 0.5));
            assert!(db(rest / 0.5) < -90.0, "{hz} Hz: noise and distortion {:.1} dB", db(rest / 0.5));
        }
    }

    #[test]
    fn ultrasonics_do_not_fold_into_the_audible_band() {
        // 30 kHz in a 96 kHz file would come back as 18 kHz at 48 kHz without the filter
        for (fi, hz) in [(96_000u32, 30_000.0), (192_000, 40_000.0), (192_000, 70_000.0)] {
            let y = run(fi, 48_000, hz, 0.5);
            let rms = (y[y.len() / 4..y.len() * 3 / 4].iter().map(|v| v * v).sum::<f64>() / (y.len() / 2) as f64).sqrt();
            assert!(db(rms / 0.5) < -90.0, "{fi} Hz file, {hz} Hz tone leaks at {:.1} dB", db(rms / 0.5));
        }
    }

    #[test]
    fn keeps_time() {
        // a second in is a second out (no drift between the clocks)
        let mut r = Resampler::new(96_000, 48_000, 2);
        let mut fed = 0usize;
        let mut src = |buf: &mut [i32]| {
            fed += buf.len() / 2;
            buf.fill(0);
            buf.len()
        };
        let mut out = vec![0i32; 48_000 * 2];
        for chunk in out.chunks_mut(441 * 2) {
            r.process(chunk, &mut src);
        }
        assert!((fed as i64 - 96_000).abs() <= r.half as i64 + 4, "fed {fed}");
    }
}
