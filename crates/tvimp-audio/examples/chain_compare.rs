//! Compares what TVIMP's Normal mode makes of a file with the file itself, sample by sample (no sound plays):
//! `chain_compare <file> [pitch semitones] [volume %]`. The file decoded as it is (what any plain player sends to
//! Windows) is the reference; the DSP chain's output is lined up with it (the limiter's 2 ms look-ahead) and the
//! difference is reported, overall and in its worst 50 ms.
use tvimp_audio::decode::Decoder;
use tvimp_audio::dsp::{Chain, Params};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let path = std::path::PathBuf::from(&args[0]);
    let pitch: f64 = args.get(1).and_then(|v| v.parse().ok()).unwrap_or(0.0);
    let volume: f64 = args.get(2).and_then(|v| v.parse().ok()).unwrap_or(100.0);
    let mut dec = Decoder::open_path(&path).expect("open");
    let info = dec.info().clone();
    let mut input = Vec::new();
    let mut block = Vec::new();
    while dec.next(&mut block).unwrap_or(false) {
        input.extend_from_slice(&block);
        block.clear();
        if input.len() > info.rate as usize * 2 * 40 {
            break; // 40 s are enough
        }
    }
    let p = Params { pitch, volume, ..Params::default() };
    let mut chain = Chain::new(info.rate);
    chain.set(&p);
    chain.reset();
    let mut out = Vec::with_capacity(input.len());
    for b in input.chunks(4096 * 2) {
        chain.process(b, &mut out, 32);
    }
    let to_f = |v: &[i32]| -> Vec<f64> { v.iter().map(|s| *s as f64 / 2_147_483_648.0).collect() };
    let (x, y) = (to_f(&input), to_f(&out));
    // the chain's own gain (the volume knob is not linear): the best fit over the first seconds, found after the lag
    let mut gain = volume / 100.0;
    // the best lag (in frames) up to 20 ms
    let n = x.len().min(y.len()) / 2;
    let probe = (info.rate as usize * 5).min(n.saturating_sub(4000));
    let mut best = (0usize, f64::MAX);
    for lag in 0..(info.rate as usize / 50) {
        let mut e = 0.0;
        for i in (0..probe).step_by(7) {
            let d = y[2 * (i + lag)] - x[2 * i] * gain;
            e += d * d;
        }
        if e < best.1 {
            best = (lag, e);
        }
    }
    let lag = best.0;
    {
        let (mut xy, mut xx) = (0.0, 1e-30);
        for i in 0..probe {
            for c in 0..2 {
                xy += y[2 * (i + lag) + c] * x[2 * i + c];
                xx += x[2 * i + c] * x[2 * i + c];
            }
        }
        gain = xy / xx;
    }
    let len = n - lag;
    let (mut sig, mut err) = (0.0, 0.0);
    let win = info.rate as usize / 20;
    let mut worst: f64 = f64::NEG_INFINITY;
    let (mut ws, mut we) = (0.0, 0.0);
    let mut clipped = 0usize;
    for i in 0..len {
        for c in 0..2 {
            let r = x[2 * i + c] * gain;
            let o = y[2 * (i + lag) + c];
            if o.abs() >= 0.9999 {
                clipped += 1;
            }
            sig += r * r;
            err += (o - r) * (o - r);
            ws += r * r;
            we += (o - r) * (o - r);
        }
        if (i + 1) % win == 0 {
            if ws > 1e-9 {
                worst = worst.max(10.0 * (we / ws).log10());
            }
            ws = 0.0;
            we = 0.0;
        }
    }
    let db = 10.0 * (err.max(1e-30) / sig.max(1e-30)).log10();
    println!(
        "{}: {} Hz {}-bit, pitch {pitch:+} st, volume {volume}%: chain {}, lag {lag} frames, gain {:.2} dB, difference {db:.1} dB (worst 50 ms {worst:.1} dB), clipped samples {clipped}",
        path.file_name().unwrap().to_string_lossy(),
        info.rate,
        info.bits.unwrap_or(0),
        20.0 * gain.abs().max(1e-12).log10(),
        if p.volume != 100.0 || p.pitch != 0.0 { "on" } else { "off (samples passed through)" },
    );
}
