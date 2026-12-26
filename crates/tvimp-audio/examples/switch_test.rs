//! Songs started by hand in exclusive mode: `switch_test <a> <b> <c> --device <id>` (always muted). `b` has the format
//! of `a` and must take over the open device, `c` has another sample rate and must not. Then the silence before the
//! music (`settle_ms`).
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use tvimp_audio::decode::Decoder;
use tvimp_audio::engine::{Event, EventSink, Next, OutputSettings, Player};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let device = args.iter().position(|a| a == "--device").and_then(|i| args.get(i + 1)).cloned();
    let open = |i: usize| Decoder::open_path(args[i].as_ref()).unwrap();
    let released = Arc::new(AtomicU32::new(0));
    let t0 = Instant::now();
    let sink = |name: &'static str| -> EventSink {
        let r = released.clone();
        Box::new(move |e| {
            if e == Event::Released {
                r.fetch_add(1, Ordering::Relaxed);
            }
            let what = if let Event::Output(s) = &e { format!("{:?} {} bit, {} -> {:?}", s.mode, s.format.valid_bits, s.source.codec, s.fidelity) } else { format!("{e:?}") };
            println!("{:7.3}s [{name}] {what}", t0.elapsed().as_secs_f64());
        })
    };
    // how long until the device plays the new song
    let moving = |p: &Player, from: Instant| {
        while p.position() == 0 && from.elapsed() < Duration::from_secs(4) {
            std::thread::sleep(Duration::from_millis(1));
        }
        from.elapsed().as_millis()
    };
    let settings = |settle_ms| OutputSettings { device: device.clone(), settle_ms, ..Default::default() };
    let from = Instant::now();
    let p = Player::new(open(0), settings(0), sink("a"));
    p.set_muted(true);
    p.play();
    println!("a: new player, music after {} ms", moving(&p, from));
    std::thread::sleep(Duration::from_millis(1500));
    let b = open(1);
    assert!(p.can_switch(&b), "the same format");
    let from = Instant::now();
    p.switch_to(Next { decoder: b, tag: 5, crossfade_frames: 0, norm_db: 0.0 }, sink("b"));
    assert_eq!(p.position(), 0, "the old song's time is gone at once");
    p.play();
    println!("b: switched, music after {} ms", moving(&p, from));
    std::thread::sleep(Duration::from_millis(1000));
    println!("b: at {} frames, playing {}, underruns {}, released {}", p.position(), p.is_playing(), p.underruns(), released.load(Ordering::Relaxed));
    assert_eq!(released.load(Ordering::Relaxed), 0);
    assert!(!p.can_switch(&open(2)), "another sample rate");
    drop(p);
    let from = Instant::now();
    let p = Player::new(open(0), settings(800), sink("settle"));
    p.set_muted(true);
    p.play();
    println!("settle 800 ms: music after {} ms", moving(&p, from));
    std::thread::sleep(Duration::from_millis(300));
    println!("underruns {}", p.underruns());
}
