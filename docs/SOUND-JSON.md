# Sound as JSON

TVIMP keeps its sound settings in plain files, so a script or an AI agent can read them, change them and check the
result. No plugin, no network port.

| File (in TVIMP's config folder) | What it is |
|---|---|
| `sound.json` | the sound now: preamp, headphone profile, 7-band EQ, leveler, compressor |
| `headphones/<id>.json` | one headphone profile each, up to 32 filters |
| `sound-status.json` | TVIMP's answer: applied, or what is wrong (read only) |

The config folder is `%APPDATA%\TomasekValla\TVIMP\config` on Windows and `~/.config/tvimp` on Linux.
`TVIMP --sound path` prints it; in the app the folder button in the Headphones card opens it.

A running TVIMP applies an edited file within about a second and the sound glides to the new values. A closed one
applies it at the next start. A file with a mistake changes nothing: the last good sound stays and
`sound-status.json` says what is wrong and where, for example `eq.bands[1].gain: 25 is outside -18 to 18`.

These settings work in Normal output. In Bit-perfect mode the samples are never touched, so nothing here is heard
(`"heard": false` in the status).

## Command line

```
TVIMP --sound get                    the current sound as JSON
TVIMP --sound set <file | ->         apply JSON from a file or from standard input
TVIMP --sound profiles               the headphone profiles with their filters
TVIMP --sound import <file> [name]   add a profile: TVIMP JSON, Equalizer APO or AutoEq text
TVIMP --sound response [Hz ...]      what EQ + profile do at these frequencies, in dB
TVIMP --sound schema                 this text
```

`set` checks everything first, changes only the parts the JSON names and prints the status of the running TVIMP.
It also notices when TVIMP or someone else writes the file at the same moment and tries again, so prefer it to writing
`sound.json` yourself when edits follow each other quickly.
Mistakes go to standard error with exit code 1. In PowerShell add `| Out-Host` or redirect the output to see it in
place (TVIMP is a window program).

## sound.json

```json
{
  "format": 1,
  "scope": "all",
  "preamp": "auto",
  "headphones": { "on": true, "profile": "my-headphones" },
  "eq": {
    "on": true,
    "bands": [
      { "type": "low_shelf", "freq": 90, "gain": 3 },
      { "type": "peak", "freq": 7500, "gain": -4, "q": 3 }
    ]
  },
  "leveler": { "on": false, "strength": 60, "range": 9 },
  "compressor": { "on": false, "threshold": -24, "ratio": 2.5, "knee": 8, "attack": 12, "release": 180, "makeup": 4 }
}
```

Every part is optional: what is left out stays as it is. Objects merge, lists replace. TVIMP writes the file back
with every value filled in. Unknown keys are mistakes (a typo never passes silently), except keys that start with
`_` or `$`.

| Key | Values |
|---|---|
| `scope` | written by TVIMP: `"all"`, or `"track"` when the playing track has its own EQ (an edit of `eq` then changes that one) |
| `preamp` | `"auto"`, or -30 to 12 dB. Auto turns the music down by exactly as much as the EQ and the profile boost. A fixed value is added to the profile's own preamp |
| `headphones.on` | `true` / `false` |
| `headphones.profile` | the file name in `headphones/` without `.json`, the profile's name, or `null` |
| `eq.on` | `false` bypasses the 7-band EQ |
| `eq.bands` | up to 7 filters, the missing ones are flat. 20 to 20000 Hz, gain -18 to 18 dB. Shelves have a fixed slope here |
| `leveler` | evens out loud and quiet passages: `strength` 0 to 100 %, `range` (the most it changes) 0 to 20 dB. Experiment |
| `compressor` | `threshold` -60 to 0 dB, `ratio` 1 to 20, `knee` 0 to 30 dB, `attack` 0.1 to 200 ms, `release` 10 to 2000 ms, `makeup` 0 to 24 dB. Experiment |

## Headphone profiles

A profile belongs to a pair of headphones. It works after the EQ, for every track, and choosing an EQ preset does not
touch it.

```json
{
  "name": "My headphones",
  "note": "Less treble peak, a little more bass",
  "preamp": "auto",
  "filters": [
    { "type": "low_shelf", "freq": 105, "gain": 2.5, "q": 0.7 },
    { "type": "peak", "freq": 7500, "gain": -4, "q": 3 },
    { "type": "high_shelf", "freq": 10000, "gain": 1, "q": 0.7, "on": false }
  ]
}
```

| Key | Values |
|---|---|
| `preamp` | `"auto"` (as much as the filters boost) or -30 to 12 dB |
| `type` | `peak`, `low_shelf`, `high_shelf`, `low_cut`, `high_cut`, `notch` (also `PK`, `LS`/`LSC`, `HS`/`HSC`, `HP`, `LP`, `NO`) |
| `freq` | 10 to 22000 Hz |
| `gain` | -30 to 30 dB (peak and shelves) |
| `q` | 0.1 to 30. Default 1 for a peak, 0.71 for the others. Shelves use it too, like Equalizer APO |
| `on` | `false` switches one filter off |

## For an agent

1. `TVIMP --sound get` and `TVIMP --sound profiles`: know what is set now, and keep a copy to go back to.
2. For headphones write or edit `headphones/<id>.json`; for taste use `eq`. Leave the other one alone.
3. Change little: 2 to 4 dB is clearly heard. Use `"preamp": "auto"` when anything is boosted.
4. `TVIMP --sound response 6000 7000 7500 8000 9000` shows the exact effect before anyone listens.
5. Check `ok` and `heard` in the status. Then ask the listener: measurements differ between ears, above all over 5 kHz.

A treble peak, tamed:

```json
{ "name": "Softer treble", "preamp": "auto", "filters": [ { "type": "peak", "freq": 7500, "gain": -4, "q": 3 } ] }
```
