# TVIMP

A local music player for Windows with a quality-aware library: bit-perfect output, loudness and tempo analysis,
a sound deck with an equalizer, gapless playback and crossfade, and a full-screen player with a visualizer.
Written in Rust with [Slint](https://slint.dev).

## Install

In PowerShell (no administrator rights needed):

```powershell
irm https://raw.githubusercontent.com/TomasekValla/TVIMP/main/install/windows.ps1 | iex
```

The script downloads the newest release, checks its minisign signature, installs TVIMP into
`%LOCALAPPDATA%\Programs\TVIMP` and adds it to the Start menu (and to Windows' Apps list for uninstalling).
TVIMP then updates itself from Settings > About. Releases are also on the
[releases page](https://github.com/TomasekValla/TVIMP/releases) (a portable zip, signatures next to the files).

TVIMP reads tags and covers with [ffmpeg](https://ffmpeg.org) when it is installed (`winget install Gyan.FFmpeg`);
without it, it still plays, with less detail.

## What it does

- Library from your music folders: albums, artists, smart lists (daily mix, discover, on repeat, by tempo and
  energy, lossless, hi-res and more), search across tags and lyrics, listening history and a Wrapped page.
- Output: bit-perfect (exclusive mode, the file's own samples) or normal (shared, with its own high-quality
  sample-rate converter), device picker, loudness normalization (EBU R128, per track or album).
- Gapless playback and crossfade, a sound deck (tempo, pitch, reverb, width and more) and a parametric equalizer.
- Liked songs, playlists (plain M3U8), start radio from any track, smart shuffle.
- Windows integration: media keys and the Windows media overlay, tray icon, mini player, Explorer menu,
  "Open with", drag and drop, Discord status and Last.fm scrobbling (both optional).

## Build

Rust stable on Windows:

```powershell
cargo build --release
```

The app is `target\release\TVIMP.exe`. `cargo test --release` runs the tests.

## License

GPL-3.0-or-later. Fonts and icons keep their own licenses (see `packaging/THIRD-PARTY.txt`).

Made by [TomasekValla](https://tomasekvalla.cz).
