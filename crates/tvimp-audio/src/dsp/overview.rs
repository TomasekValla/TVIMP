//! What the dynamics do to a whole track, for the graph: the track is decoded once into a small summary (its level a
//! few thousand times a second, its K-weighted loudness every 10 ms), and the leveler and the compressor are run
//! over that summary. A change of a setting takes milliseconds instead of another pass over the samples.

use super::biquad::{Coefs, State};
use super::dynamics::{k_weighting, level_target, one_pole, Compressor, CompressorParams, LevelerParams, ATTACK_DB, FAST_SECS, RELEASE_DB, SLOW_SECS};

/// Levels are kept in steps of 1/16 dB below full scale.
const FINE: f64 = 16.0;
/// Levels in one loudness block.
const BLOCK: usize = 40;
/// Levels a second (fewer in very long tracks, so the summary stays small).
const POINTS: f64 = 4000.0;
const MAX_POINTS: f64 = 4_000_000.0;

pub struct Overview {
    levels: Vec<u16>,
    /// K-weighted mean energy of each block.
    energy: Vec<f64>,
    /// Blocks a second.
    rate: f64,
}

/// The graph: loudness over time before and after, and what the numbers under it say.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct View {
    /// Loudness of the whole track (LUFS, gated).
    pub average: f64,
    /// Loudness (LUFS) per column.
    pub before: Vec<f32>,
    pub after: Vec<f32>,
    /// How far the quiet passages are from the loud ones, dB (before, after).
    pub range: (f64, f64),
}

pub struct Scan {
    channels: usize,
    every: usize,
    rate: f64,
    shelf: Coefs,
    high: Coefs,
    st: [[State; 2]; 2],
    seed: u32,
    /// The frame of the current group whose level is kept.
    pick: usize,
    at: usize,
    sum: f64,
    frames: usize,
    levels: Vec<u16>,
    energy: Vec<f64>,
}

impl Scan {
    pub fn new(rate: u32, channels: u16, seconds: Option<f64>) -> Self {
        let rate = rate as f64;
        let points = POINTS.min(MAX_POINTS / seconds.unwrap_or(0.0).max(1.0)).max(50.0);
        let (shelf, high) = k_weighting(rate);
        Scan {
            channels: channels.max(1) as usize,
            every: (rate / points).round().max(1.0) as usize,
            rate,
            shelf,
            high,
            st: [[State::default(); 2]; 2],
            seed: 0x9e37_79b9,
            pick: 0,
            at: 0,
            sum: 0.0,
            frames: 0,
            levels: Vec::new(),
            energy: Vec::new(),
        }
    }

    /// Interleaved, left-justified i32 samples (full scale = 2^31).
    pub fn push(&mut self, buf: &[i32]) {
        for fr in buf.chunks_exact(self.channels) {
            let l = fr[0] as f64 / 2_147_483_648.0;
            let r = fr.get(1).map_or(l, |v| *v as f64 / 2_147_483_648.0);
            for (ch, x) in [l, r].into_iter().enumerate() {
                let y = self.st[ch][0].run(&self.shelf, x);
                let y = self.st[ch][1].run(&self.high, y);
                self.sum += y * y;
            }
            self.frames += 1;
            // a random frame of each group: a fixed one would always meet a steady tone at the same few points
            if self.at == self.pick {
                let db = -20.0 * l.abs().max(r.abs()).max(1e-6).log10();
                self.levels.push((db * FINE).round().clamp(0.0, TABLE as f64 - 1.0) as u16);
            }
            self.at += 1;
            if self.at == self.every {
                self.at = 0;
                self.seed ^= self.seed << 13;
                self.seed ^= self.seed >> 17;
                self.seed ^= self.seed << 5;
                self.pick = self.seed as usize % self.every;
            }
            if self.frames == self.every * BLOCK {
                self.energy.push(self.sum / self.frames as f64);
                self.sum = 0.0;
                self.frames = 0;
            }
        }
    }

    pub fn finish(mut self) -> Overview {
        // whole blocks only: the rest is under 10 ms
        self.levels.truncate(self.energy.len() * BLOCK);
        Overview { levels: self.levels, energy: self.energy, rate: self.rate / (self.every * BLOCK) as f64 }
    }
}

/// 120 dB in the steps of `FINE`.
const TABLE: usize = 120 * FINE as usize + 1;

fn power(db: f64) -> f64 {
    10f64.powf(db / 10.0)
}

fn loudness(e: f64) -> f64 {
    10.0 * e.max(1e-12).log10() - 0.691
}

impl Overview {
    pub fn seconds(&self) -> f64 {
        self.energy.len() as f64 / self.rate
    }

    /// Runs the dynamics over the whole track. `cols`: points of the lines.
    pub fn view(&self, lev: &LevelerParams, comp: &CompressorParams, cols: usize) -> Option<View> {
        let n = self.energy.len();
        if n < 10 || cols == 0 {
            return None;
        }
        let mut after = Vec::with_capacity(n);

        // the leveler, one step a block
        let prime = power(lev.reference + 0.691);
        let (mut fast, mut slow, mut gain) = (prime, prime, 0.0f64);
        let (k_fast, k_slow) = (one_pole(FAST_SECS, self.rate), one_pole(SLOW_SECS, self.rate));
        let (down, up) = (one_pole(ATTACK_DB, self.rate), one_pole(RELEASE_DB, self.rate));
        // the compressor, one step a level; its curve from a table
        let point_rate = self.rate * BLOCK as f64;
        let curve: Vec<f64> = (0..TABLE).map(|i| if comp.on { Compressor::curve(comp, -(i as f64) / FINE) } else { 0.0 }).collect();
        let power_of: Vec<f64> = (0..TABLE).map(|i| power(-(i as f64) / FINE)).collect();
        let (attack, release) = (one_pole(comp.attack_ms / 1000.0, point_rate), one_pole(comp.release_ms / 1000.0, point_rate));
        let makeup = if comp.on { comp.makeup_db } else { 0.0 };
        let mut red = 0.0f64;

        for (b, &e) in self.energy.iter().enumerate() {
            if lev.on {
                fast += (e - fast) * k_fast;
                slow += (e - slow) * k_slow;
                let target = level_target(lev, loudness(fast), loudness(slow), gain);
                gain += (target - gain) * if target < gain { down } else { up };
            }
            let shift = (gain * FINE).round() as i32;
            let (mut before_sum, mut after_sum) = (0.0, 0.0);
            let points = &self.levels[b * BLOCK..(b + 1) * BLOCK];
            // the gain moves slowly next to a level's 0.25 ms: its power is worked out four times a block
            for part in points.chunks(BLOCK / 4) {
                for &v in part {
                    let want = curve[(v as i32 - shift).clamp(0, TABLE as i32 - 1) as usize];
                    red += (want - red) * if want < red { attack } else { release };
                }
                let g = power(gain + red + makeup);
                for &v in part {
                    let p = power_of[v as usize];
                    before_sum += p;
                    after_sum += p * g;
                }
            }
            after.push(if before_sum > 0.0 { e * after_sum / before_sum } else { e });
        }

        // sums from the start, so any stretch is one subtraction
        let sums = |v: &[f64]| {
            let mut s = Vec::with_capacity(v.len() + 1);
            let mut t = 0.0;
            s.push(0.0);
            for x in v {
                t += x;
                s.push(t);
            }
            s
        };
        let (sb, sa) = (sums(&self.energy), sums(&after));
        let mean = |s: &[f64], a: usize, b: usize| (s[b] - s[a]) / (b - a).max(1) as f64;

        // stretches of 3 s, one a second; silence and fades (20 dB under the rest) do not count, like in EBU R128
        let win = ((3.0 * self.rate) as usize).clamp(1, n);
        let hop = (self.rate as usize).max(1);
        let all: Vec<(f64, f64)> = (0..=n - win).step_by(hop).map(|a| (mean(&sb, a, a + win), mean(&sa, a, a + win))).collect();
        let gate = |floor: f64| {
            let k: Vec<f64> = all.iter().map(|w| w.0).filter(|e| loudness(*e) > floor).collect();
            if k.is_empty() { None } else { Some(loudness(k.iter().sum::<f64>() / k.len() as f64)) }
        };
        let average = gate(-70.0).and_then(|l| gate(l - 10.0))?;
        let heard: Vec<&(f64, f64)> = all.iter().filter(|w| loudness(w.0) > average - 20.0).collect();
        let spread = |mut v: Vec<f64>| {
            v.sort_by(f64::total_cmp);
            let at = |q: f64| v[((v.len() - 1) as f64 * q).round() as usize];
            at(0.95) - at(0.10)
        };
        let range = (spread(heard.iter().map(|w| loudness(w.0)).collect()), spread(heard.iter().map(|w| loudness(w.1)).collect()));

        // the lines: at least 1.5 s around each column, so they show passages and not single beats
        let half = ((0.75 * self.rate) as usize).max(n / cols / 2).max(1);
        let line = |s: &[f64]| {
            (0..cols)
                .map(|c| {
                    let mid = ((c as f64 + 0.5) * n as f64 / cols as f64) as usize;
                    loudness(mean(s, mid.saturating_sub(half), (mid + half).min(n))) as f32
                })
                .collect()
        };
        Some(View { average, before: line(&sb), after: line(&sa), range })
    }
}

#[cfg(test)]
mod tests {
    use super::super::dynamics::Leveler;
    use super::*;

    const RATE: u32 = 48000;

    /// 40 s of noisy beats: a quiet, a loud, a middle and a very quiet passage.
    fn music() -> Vec<[f64; 2]> {
        let mut seed = 1u32;
        (0..RATE as usize * 40)
            .map(|i| {
                let t = i as f64 / RATE as f64;
                seed ^= seed << 13;
                seed ^= seed >> 17;
                seed ^= seed << 5;
                let noise = seed as f64 / u32::MAX as f64 * 2.0 - 1.0;
                let part = [0.12, 0.8, 0.35, 0.05][(t / 10.0) as usize % 4];
                let beat = (-(t % 0.5) * 9.0).exp();
                let l = part * (0.6 * beat * (t * 110.0 * std::f64::consts::TAU).sin() + 0.25 * noise + 0.15 * (t * 1000.0 * std::f64::consts::TAU).sin());
                [l, l * 0.8]
            })
            .collect()
    }

    fn scan(x: &[[f64; 2]]) -> Overview {
        let mut s = Scan::new(RATE, 2, Some(x.len() as f64 / RATE as f64));
        for part in x.chunks(1000) {
            s.push(&part.iter().flatten().map(|v| (v * 2_147_483_647.0) as i32).collect::<Vec<_>>());
        }
        s.finish()
    }

    fn worst(a: &[f32], b: &[f32]) -> f32 {
        a.iter().zip(b).map(|(a, b)| (a - b).abs()).fold(0.0, f32::max)
    }

    /// The graph shows what the real processing does to the samples.
    #[test]
    fn the_summary_matches_the_real_dynamics() {
        let x = music();
        let o = scan(&x);
        assert!((o.seconds() - 40.0).abs() < 0.05);
        let off = o.view(&LevelerParams::default(), &CompressorParams::default(), 200).unwrap();
        assert!(worst(&off.before, &off.after) < 0.01, "nothing on, nothing changes");
        let lev = LevelerParams { on: true, strength: 90.0, range_db: 14.0, reference: off.average };
        let comp = CompressorParams { on: true, threshold_db: -30.0, ratio: 4.0, knee_db: 6.0, attack_ms: 6.0, release_ms: 140.0, makeup_db: 8.0 };
        for (l, c) in [(lev, CompressorParams::default()), (LevelerParams::default(), comp), (lev, comp)] {
            let (mut rl, mut rc) = (Leveler::new(RATE as f64), Compressor::new(RATE as f64));
            rl.set(l);
            rc.set(c);
            let y: Vec<[f64; 2]> = x
                .iter()
                .map(|f| {
                    let (a, b) = rl.run(f[0], f[1]);
                    let (a, b) = rc.run(a, b);
                    [a * 0.25, b * 0.25]
                })
                .collect();
            // (turned down by 12 dB so nothing reaches full scale)
            let real: Vec<f32> = scan(&y).view(&LevelerParams::default(), &CompressorParams::default(), 200).unwrap().before.iter().map(|v| v + 12.04).collect();
            let v = o.view(&l, &c, 200).unwrap();
            let d = worst(&v.after, &real);
            assert!(d < 0.6, "leveler {} compressor {}: {d} dB off", l.on, c.on);
            assert!(v.range.1 < v.range.0 - 2.0, "the range shrinks: {:?}", v.range);
        }
    }

    #[test]
    fn silence_and_scraps_have_no_graph() {
        let p = (LevelerParams::default(), CompressorParams::default());
        assert!(scan(&vec![[0.0; 2]; RATE as usize * 5]).view(&p.0, &p.1, 100).is_none());
        assert!(scan(&[[0.1; 2]; 100]).view(&p.0, &p.1, 100).is_none());
        // shorter than the 3 s windows
        assert!(scan(&music()[..RATE as usize]).view(&p.0, &p.1, 100).is_some());
    }
}
