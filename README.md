# TVIMP

A local music player for Windows and Linux with a quality-aware library: bit-perfect output, loudness and tempo analysis,
a sound deck with an equalizer, gapless playback and crossfade, and a full-screen player with a visualizer.
Written in Rust with [Slint](https://slint.dev).

## Install

**Windows**, in PowerShell (no administrator rights needed):

```powershell
irm https://raw.githubusercontent.com/TomasekValla/TVIMP/main/install/windows.ps1 | iex
```

The script downloads the newest release, checks its minisign signature, installs TVIMP into
`%LOCALAPPDATA%\Programs\TVIMP` and adds it to the Start menu (and to Windows' Apps list for uninstalling).
TVIMP then updates itself from Settings > About.

**Linux** (x86-64, no root needed):

```sh
curl -fsSL https://raw.githubusercontent.com/TomasekValla/TVIMP/main/install/linux.sh | sh
```

It goes into `~/.local/lib/tvimp`, with an app menu entry and the command `tvimp`. Sound goes through ALSA: the system
default (PipeWire, PulseAudio) in Normal output, the card itself in Bit-perfect.

Releases are also on the
[releases page](https://github.com/TomasekValla/TVIMP/releases) (portable archives, signatures next to the files).

TVIMP reads tags and covers with [ffmpeg](https://ffmpeg.org) when it is installed (`winget install Gyan.FFmpeg`, or your
distribution's package);
without it, it still plays, with less detail.

## What it does

- Library from your music folders: albums, artists, smart lists (daily mix, discover, on repeat, by tempo and
  energy, lossless, hi-res and more), search across tags and lyrics, listening history and a Wrapped page.
- Output: bit-perfect (exclusive mode, the file's own samples) or normal (shared, with its own high-quality
  sample-rate converter), device picker, loudness normalization (EBU R128, per track or album).
- Gapless playback and crossfade, a sound deck (tempo, pitch, reverb, width and more) and a parametric equalizer.
- Headphone profiles: up to 32 parametric filters per pair of headphones, imported from JSON, Equalizer APO or AutoEq
  text, with a preamp that makes room for boosts by itself.
- Scripts and AI agents can control the sound through a JSON file or `TVIMP --sound` ([how](docs/SOUND-JSON.md)).
- Experiments, off by default: levelling inside a track and a compressor.
- Liked songs, playlists (plain M3U8), start radio from any track, smart shuffle.
- Your Spotify playlists with your own files: export one as CSV with [Exportify](https://exportify.net) and import it (or drop
  it on the window). Songs you do not have yet join the playlist once they are in your library.
- At home on the desktop: media keys and the system's media controls (Windows overlay, MPRIS), tray icon, mini
  player, a menu in Explorer and Dolphin, "Open with", drag and drop, Discord status and Last.fm scrobbling (both optional).
- Light mode for slower computers and longer battery life (Settings > System), with a measurement that says what is slow.

## Build

Rust stable. On Linux also the fontconfig headers (`libfontconfig1-dev`, `fontconfig-devel` or `fontconfig`).

```
cargo build --release
```

The app is `target/release/TVIMP` (`.exe` on Windows); `sh install/linux.sh target/release/TVIMP` installs your own
build on Linux. `cargo test --release` runs the tests.

## License

GPL-3.0-or-later. Fonts and icons keep their own licenses (see `packaging/THIRD-PARTY.txt`).

Made by [TomasekValla](https://tomasekvalla.cz).
