//! Plays a file with volume 0 and prints every interruption of the sound: underrun_watch <file> [seconds]
use std::time::{Duration, Instant};
use tvimp_audio::{decode::Decoder, dsp::Params, engine::{Event, OutputSettings, Player}, output::ShareMode};

fn main() {
    let a: Vec<String> = std::env::args().collect();
    let secs: u64 = a.get(2).and_then(|s| s.parse().ok()).unwrap_or(60);
    let dec = Decoder::open_path(std::path::Path::new(&a[1])).expect("open");
    let p = Player::new(dec, OutputSettings { mode: ShareMode::Shared, ..Default::default() }, Box::new(|e| {
        if let Event::Gaps(g) = e {
            println!("{g:?}");
        }
    }));
    p.set_dsp(Params { volume: 0.0, ..Params::default() });
    p.set_loop(true);
    p.play();
    std::thread::sleep(Duration::from_millis(800));
    let (t0, mut last) = (Instant::now(), p.underruns());
    let first = last;
    while t0.elapsed().as_secs() < secs {
        std::thread::sleep(Duration::from_millis(250));
        let n = p.underruns();
        if n != last {
            println!("{:6.1} s: {} underruns", t0.elapsed().as_secs_f64(), n - last);
            last = n;
        }
    }
    println!("{} underruns in {secs} s", last - first);
}
