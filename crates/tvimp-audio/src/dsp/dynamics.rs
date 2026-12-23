//! Dynamics inside one track (both off by default, both change the mix the artist made):
//! - `Leveler`: rides the volume so quiet and loud passages come closer. It measures K-weighted loudness (the filters
//!   of ITU-R BS.1770) over about 3 s, reacts quickly when the music gets loud and slowly when it gets quiet, and
//!   holds its gain through silence and fades.
//! - `Compressor`: a classic feed-forward, stereo-linked compressor with a soft knee.
//!
//! Turned off, their gain glides back to 0 dB, then they cost nothing.

use super::biquad::{Coefs, Kind, State};

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LevelerParams {
    pub on: bool,
    /// 0-100 %: how much of the distance to the track's own loudness is evened out.
    pub strength: f64,
    /// The most it turns up or down, dB.
    pub range_db: f64,
    /// The loudness it evens out towards: the track's integrated loudness (LUFS), so the track as a whole keeps its level.
    pub reference: f64,
}

impl Default for LevelerParams {
    fn default() -> Self {
        LevelerParams { on: false, strength: 60.0, range_db: 9.0, reference: -14.0 }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CompressorParams {
    pub on: bool,
    pub threshold_db: f64,
    pub ratio: f64,
    pub knee_db: f64,
    pub attack_ms: f64,
    pub release_ms: f64,
    pub makeup_db: f64,
}

impl Default for CompressorParams {
    fn default() -> Self {
        CompressorParams { on: false, threshold_db: -24.0, ratio: 2.5, knee_db: 8.0, attack_ms: 12.0, release_ms: 180.0, makeup_db: 4.0 }
    }
}

fn db(x: f64) -> f64 {
    10.0 * x.max(1e-12).log10()
}

pub(super) fn one_pole(secs: f64, rate: f64) -> f64 {
    1.0 - (-1.0 / (secs.max(1e-5) * rate)).exp()
}

/// The leveler's times, s: its two loudness measures, and its gain going down and up.
pub(super) const FAST_SECS: f64 = 0.3;
pub(super) const SLOW_SECS: f64 = 2.0;
pub(super) const ATTACK_DB: f64 = 0.08;
pub(super) const RELEASE_DB: f64 = 2.5;

/// The two filters of ITU-R BS.1770: how the ear weighs loudness.
pub(super) fn k_weighting(rate: f64) -> (Coefs, Coefs) {
    (
        Coefs::new(Kind::HighShelfQ, 1681.97, std::f64::consts::FRAC_1_SQRT_2, 4.0, rate),
        // the 38 Hz high-pass (its Q of 0.5, here in dB)
        Coefs::new(Kind::HighPass, 38.135, 20.0 * 0.5f64.log10(), 0.0, rate),
    )
}

/// The gain the leveler heads for, from its fast and slow loudness (LUFS) and its gain now (dB). Silence, fades and
/// gaps keep the gain instead of pumping the noise up: far below the track, or falling away faster than the slow
/// measure follows (a quiet passage is caught up with in a moment).
pub(super) fn level_target(p: &LevelerParams, fast: f64, slow: f64, gain: f64) -> f64 {
    if fast > p.reference - 30.0 && fast > -60.0 && fast > slow - 8.0 {
        let range = p.range_db.max(0.0);
        ((p.reference - fast.max(slow)) * (p.strength / 100.0)).clamp(-range, range)
    } else {
        gain
    }
}

/// The gain is worked out every `STEP` frames and runs in a straight line between (in dB), so there are no steps.
const STEP: usize = 32;

pub struct Leveler {
    p: LevelerParams,
    shelf: Coefs,
    high: Coefs,
    st: [[State; 2]; 2],
    fast: f64,
    slow: f64,
    k_fast: f64,
    k_slow: f64,
    down: f64,
    up: f64,
    target: f64,
    gain_db: f64,
    n: usize,
    lin: f64,
    inc: f64,
}

impl Leveler {
    pub fn new(rate: f64) -> Self {
        let step = rate / STEP as f64;
        let (shelf, high) = k_weighting(rate);
        let mut l = Leveler {
            p: LevelerParams::default(),
            shelf,
            high,
            st: [[State::default(); 2]; 2],
            fast: 0.0,
            slow: 0.0,
            k_fast: one_pole(FAST_SECS, rate),
            k_slow: one_pole(SLOW_SECS, rate),
            down: one_pole(ATTACK_DB, step),
            up: one_pole(RELEASE_DB, step),
            target: 0.0,
            gain_db: 0.0,
            n: 0,
            lin: 1.0,
            inc: 0.0,
        };
        l.prime();
        l
    }

    /// Nothing heard yet: as if the track had been playing at its reference loudness.
    fn prime(&mut self) {
        let e = 10f64.powf((self.p.reference + 0.691) / 10.0);
        self.fast = e;
        self.slow = e;
    }

    pub fn set(&mut self, p: LevelerParams) {
        let fresh = (p.on && !self.p.on) || p.reference != self.p.reference;
        self.p = p;
        if fresh {
            self.prime();
        }
    }

    pub fn idle(&self) -> bool {
        !self.p.on && self.gain_db == 0.0 && self.lin == 1.0
    }

    pub fn gain_db(&self) -> f64 {
        self.gain_db
    }

    #[inline]
    pub fn run(&mut self, l: f64, r: f64) -> (f64, f64) {
        if self.p.on {
            let mut e = 0.0;
            for (ch, x) in [l, r].into_iter().enumerate() {
                let y = self.st[ch][0].run(&self.shelf, x);
                let y = self.st[ch][1].run(&self.high, y);
                e += y * y;
            }
            self.fast += (e - self.fast) * self.k_fast;
            self.slow += (e - self.slow) * self.k_slow;
        }
        if self.n == 0 {
            self.n = STEP;
            if self.p.on {
                self.target = level_target(&self.p, db(self.fast) - 0.691, db(self.slow) - 0.691, self.gain_db);
            } else {
                self.target = 0.0;
            }
            // off: back to 0 dB quickly
            let k = if self.target < self.gain_db || !self.p.on { self.down } else { self.up };
            self.gain_db += (self.target - self.gain_db) * k;
            if !self.p.on && self.gain_db.abs() < 0.001 {
                self.gain_db = 0.0;
                self.lin = 1.0;
                self.inc = 0.0;
            } else {
                self.inc = (10f64.powf(self.gain_db / 20.0) - self.lin) / STEP as f64;
            }
        }
        self.n -= 1;
        self.lin += self.inc;
        (l * self.lin, r * self.lin)
    }
}

pub struct Compressor {
    p: CompressorParams,
    rate: f64,
    attack: f64,
    release: f64,
    /// Gain reduction now, dB (0 or negative).
    red: f64,
    /// Fades in and out with the switch, so nothing clicks.
    makeup: f64,
    makeup_k: f64,
}

impl Compressor {
    pub fn new(rate: f64) -> Self {
        let mut c = Compressor { p: CompressorParams::default(), rate, attack: 0.0, release: 0.0, red: 0.0, makeup: 0.0, makeup_k: one_pole(0.03, rate) };
        c.set(CompressorParams::default());
        c
    }

    pub fn set(&mut self, p: CompressorParams) {
        self.attack = one_pole(p.attack_ms / 1000.0, self.rate);
        self.release = one_pole(p.release_ms / 1000.0, self.rate);
        self.p = p;
    }

    pub fn idle(&self) -> bool {
        !self.p.on && self.red == 0.0 && self.makeup == 0.0
    }

    pub fn reduction_db(&self) -> f64 {
        self.red
    }

    /// The static curve: how much a level (dBFS) is turned down.
    pub fn curve(p: &CompressorParams, level: f64) -> f64 {
        let over = level - p.threshold_db;
        let slope = 1.0 / p.ratio.max(1.0) - 1.0;
        let k = p.knee_db.max(0.0);
        if 2.0 * over < -k {
            0.0
        } else if k > 0.0 && 2.0 * over.abs() <= k {
            slope * (over + k / 2.0).powi(2) / (2.0 * k)
        } else {
            slope * over
        }
    }

    #[inline]
    pub fn run(&mut self, l: f64, r: f64) -> (f64, f64) {
        let (want, makeup) = if self.p.on {
            (Self::curve(&self.p, 20.0 * l.abs().max(r.abs()).max(1e-6).log10()), self.p.makeup_db)
        } else {
            (0.0, 0.0)
        };
        self.red += (want - self.red) * if want < self.red { self.attack } else { self.release };
        self.makeup += (makeup - self.makeup) * self.makeup_k;
        if !self.p.on {
            if self.red.abs() < 1e-4 {
                self.red = 0.0;
            }
            if self.makeup.abs() < 1e-4 {
                self.makeup = 0.0;
            }
        }
        let g = 10f64.powf((self.red + self.makeup) / 20.0);
        (l * g, r * g)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RATE: f64 = 48000.0;

    fn sine(i: usize, amp: f64) -> f64 {
        (i as f64 * 1000.0 / RATE * std::f64::consts::TAU).sin() * amp
    }

    /// RMS in dB of the last `n` frames of `secs` seconds of a 1 kHz tone.
    fn level(secs: f64, amp: impl Fn(f64) -> f64, mut f: impl FnMut(f64) -> f64) -> f64 {
        let n = (secs * RATE) as usize;
        let tail = (0.5 * RATE) as usize;
        let mut e = 0.0;
        for i in 0..n {
            let y = f(sine(i, amp(i as f64 / RATE)));
            if i >= n - tail {
                e += y * y;
            }
        }
        db(e / tail as f64)
    }

    #[test]
    fn leveler_brings_quiet_and_loud_parts_closer() {
        let p = LevelerParams { on: true, strength: 100.0, range_db: 9.0, reference: -20.0 };
        let out = |amp: f64| {
            let mut l = Leveler::new(RATE);
            l.set(p);
            level(20.0, |_| amp, |x| l.run(x, x).0)
        };
        // a stereo sine of amplitude 0.1 is about -20 LUFS: stays; 0.05 comes up to it, 0.2 comes down to it
        let (quiet, mid, loud) = (out(0.05), out(0.1), out(0.2));
        assert!((quiet - mid).abs() < 0.5 && (loud - mid).abs() < 0.5, "{quiet} {mid} {loud}");
        // no more than the range
        let mut l = Leveler::new(RATE);
        l.set(p);
        level(20.0, |_| 0.008, |x| l.run(x, x).0);
        assert!(l.gain_db() <= 9.0 && l.gain_db() > 8.0, "{}", l.gain_db());
    }

    #[test]
    fn leveler_holds_in_silence_and_reacts_fast_to_a_drop() {
        let mut l = Leveler::new(RATE);
        l.set(LevelerParams { on: true, strength: 100.0, range_db: 9.0, reference: -20.0 });
        level(15.0, |_| 0.05, |x| l.run(x, x).0);
        let before = l.gain_db();
        assert!(before > 5.0, "{before}");
        level(5.0, |_| 0.0, |x| l.run(x, x).0);
        assert!((l.gain_db() - before).abs() < 1.0, "{} {before}", l.gain_db());
        level(0.5, |_| 0.4, |x| l.run(x, x).0);
        assert!(l.gain_db() < -5.0, "{}", l.gain_db());
    }

    #[test]
    fn compressor_follows_its_curve() {
        let p = CompressorParams { on: true, threshold_db: -20.0, ratio: 4.0, knee_db: 0.0, attack_ms: 0.1, release_ms: 2000.0, makeup_db: 0.0 };
        assert_eq!(Compressor::curve(&p, -30.0), 0.0);
        assert!((Compressor::curve(&p, -8.0) + 9.0).abs() < 1e-9);
        let soft = CompressorParams { knee_db: 10.0, ..p };
        // the knee meets both straight parts
        assert!(Compressor::curve(&soft, -25.0).abs() < 1e-9);
        assert!((Compressor::curve(&soft, -15.0) - Compressor::curve(&p, -15.0)).abs() < 1e-9);
        let mut c = Compressor::new(RATE);
        c.set(p);
        // -8 dBFS peaks: about 9 dB down
        level(3.0, |_| 10f64.powf(-8.0 / 20.0), |x| c.run(x, x).0);
        assert!((c.reduction_db() + 9.0).abs() < 0.7, "{}", c.reduction_db());
    }

    #[test]
    fn off_goes_back_to_untouched() {
        let mut l = Leveler::new(RATE);
        let mut c = Compressor::new(RATE);
        assert!(l.idle() && c.idle());
        l.set(LevelerParams { on: true, reference: -30.0, ..Default::default() });
        c.set(CompressorParams { on: true, ..Default::default() });
        level(3.0, |_| 0.5, |x| c.run(l.run(x, x).0, 0.0).0);
        assert!(!l.idle() && !c.idle());
        l.set(LevelerParams::default());
        c.set(CompressorParams::default());
        level(4.0, |_| 0.5, |x| c.run(l.run(x, x).0, 0.0).0);
        assert!(l.idle() && c.idle());
        assert_eq!(c.run(l.run(0.3, 0.1).0, 0.1), (0.3, 0.1));
    }
}
