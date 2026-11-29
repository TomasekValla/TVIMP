//! Metadata of one file through ffprobe (format, quality, tags, embedded picture). Without ffprobe the decoder
//! still gives the format (no tags).

use std::path::Path;

use serde_json::Value;

use super::Track;

const LOSSLESS: &[&str] = &["flac", "alac", "wavpack", "ape", "tta", "mlp", "truehd", "shorten", "tak"];

fn codec_label(codec: &str, container: &str) -> String {
    let c = codec.to_ascii_lowercase();
    if c.starts_with("pcm_") {
        return if container.contains("aiff") { "AIFF".into() } else { "WAV".into() };
    }
    if c.starts_with("dsd_") {
        return "DSD".into();
    }
    match c.as_str() {
        "wavpack" => "WV".into(),
        "vorbis" => "OGG".into(),
        "wmav1" | "wmav2" | "wmapro" | "wmalossless" => "WMA".into(),
        "mp3float" => "MP3".into(),
        _ => c.to_ascii_uppercase(),
    }
}

fn is_lossless(codec: &str) -> bool {
    let c = codec.to_ascii_lowercase();
    c.starts_with("pcm_") || c.starts_with("dsd_") || c == "wmalossless" || LOSSLESS.contains(&c.as_str())
}

fn num<T: std::str::FromStr>(v: &Value) -> Option<T> {
    match v {
        Value::String(s) => s.trim().parse().ok(),
        Value::Number(n) => n.to_string().parse().ok(),
        _ => None,
    }
}

/// "3/12" -> 3
fn leading_number(s: &str) -> Option<u32> {
    s.split(['/', ' ']).next().and_then(|n| n.trim().parse().ok())
}

/// Fills the format and tag fields of `t` from ffprobe. Returns the index of an attached-picture stream.
pub fn ffprobe(t: &mut Track, path: &Path) -> Result<Option<usize>, String> {
    let exe = crate::sys::ffprobe().ok_or("ffprobe not found")?;
    let mut cmd = crate::sys::quiet(exe);
    cmd.args(["-v", "error", "-print_format", "json", "-show_format", "-show_streams", "-i"]).arg(path);
    let out = crate::sys::run_capture(cmd, 16 << 20).ok_or("ffprobe failed")?;
    let j: Value = serde_json::from_slice(&out).map_err(|e| e.to_string())?;
    let streams = j["streams"].as_array().cloned().unwrap_or_default();
    let fmt = &j["format"];
    let audio = streams.iter().find(|s| s["codec_type"] == "audio").ok_or("no audio stream")?;
    let codec = audio["codec_name"].as_str().unwrap_or("");
    let container = fmt["format_name"].as_str().unwrap_or("");
    t.codec = codec_label(codec, container);
    t.lossless = is_lossless(codec);
    t.rate = num(&audio["sample_rate"]);
    t.channels = num(&audio["channels"]);
    t.bits = if t.lossless {
        num::<u16>(&audio["bits_per_raw_sample"]).filter(|b| *b > 0).or_else(|| num::<u16>(&audio["bits_per_sample"]).filter(|b| *b > 0)).or_else(|| {
            match audio["sample_fmt"].as_str().unwrap_or("") {
                "s16" | "s16p" => Some(16),
                "s32" | "s32p" => Some(32),
                "u8" | "u8p" => Some(8),
                _ => None,
            }
        })
    } else {
        None
    };
    t.duration = num::<f64>(&fmt["duration"]).or_else(|| num(&audio["duration"])).filter(|d| *d > 0.0);
    let bitrate: Option<u64> = num(&fmt["bit_rate"]).or_else(|| num(&audio["bit_rate"]));
    t.kbps = bitrate.map(|b| ((b + 500) / 1000) as u32).filter(|k| *k > 0);

    // tags: format tags, then the audio stream's (Ogg / Opus keep them there); keys are case-insensitive
    let mut tags: Vec<(String, String)> = Vec::new();
    for obj in [&fmt["tags"], &audio["tags"]] {
        if let Some(m) = obj.as_object() {
            for (k, v) in m {
                if let Some(v) = v.as_str() {
                    tags.push((k.to_ascii_lowercase(), v.trim().to_string()));
                }
            }
        }
    }
    let tag = |keys: &[&str]| -> Option<String> {
        keys.iter().find_map(|k| tags.iter().find(|(tk, v)| tk == k && !v.is_empty()).map(|(_, v)| v.clone()))
    };
    t.title = tag(&["title"]);
    t.artist = tag(&["artist", "performer"]);
    t.album = tag(&["album"]);
    t.album_artist = tag(&["album_artist", "albumartist", "album artist"]);
    t.track_no = tag(&["track", "tracknumber"]).and_then(|s| leading_number(&s));
    t.disc_no = tag(&["disc", "discnumber"]).and_then(|s| leading_number(&s));
    t.year = tag(&["date", "year", "originaldate"]).map(|d| d.chars().take(4).collect());
    t.genre = tag(&["genre"]);
    t.isrc = tag(&["isrc", "tsrc"]);
    t.mb_recording = tag(&["musicbrainz_trackid", "musicbrainz track id", "musicbrainz_recordingid"]);

    let pic = streams.iter().find(|s| s["disposition"]["attached_pic"].as_i64() == Some(1)).and_then(|s| s["index"].as_u64()).map(|i| i as usize);
    t.embedded_pic = pic.is_some();
    Ok(pic)
}

/// Format only, from the built-in decoder (used when ffprobe is missing or fails).
pub fn decoder_fallback(t: &mut Track, path: &Path) -> Result<(), String> {
    let dec = tvimp_audio::decode::Decoder::open_path(path).map_err(|e| e.to_string())?;
    let info = dec.info().clone();
    t.codec = info.codec.clone();
    t.lossless = info.bits.is_some();
    t.bits = info.bits.map(|b| b as u16);
    t.rate = Some(info.rate);
    t.channels = Some(info.channels);
    t.duration = dec.total_frames().map(|f| f as f64 / info.rate as f64);
    if let Some(d) = t.duration.filter(|d| *d > 0.0) {
        t.kbps = Some(((t.size as f64 * 8.0 / d) / 1000.0).round() as u32);
    }
    Ok(())
}
