# laras-rs

Per-app volume mixer for macOS, written in Rust. A port of [FineTune](https://github.com/ronitsingh10/FineTune) v1.9.0 (GPL-3.0), done in phases.

Based on FineTune by Ronit Singh. This port keeps the GPL-3.0 license and the original copyright.

## Status

- Phase 1 (one tap from Rust): passed. Volume drops, `kill -9` does not leave the app muted.
- Phase 2 (volume engine): code done, tests pass. Gate: a full day of use without lost sound.
- Phase 3 to 5: not started (meeting room: output/mic switching, UI, EQ).

## Menu bar app (minimal UI)

```bash
./scripts/bundle.sh                 # builds and signs target/Laras-rs.app
open target/Laras-rs.app            # icon appears in the menu bar
```

Click the icon: one row per app that is playing sound (or has settings), with a slider, Mute and a 1x/2x boost
button. It edits `settings.json`; the engine runs in a background thread of the same app. The first start asks for
audio recording permission. Styling, hotkeys, F11/F12 and login item are still phase 4.

## Use from the command line (phase 2)

```bash
cargo build --release
B=./target/release/laras-rs

$B list                          # processes that talk to Core Audio, find the bundle id here
$B run                           # the engine, keep it running (Ctrl-C to stop)

# from another terminal; the running engine picks it up within half a second
$B set com.ardia.browser 0.5     # volume 0.0 to 1.0
$B mute com.ardia.browser
$B unmute com.ardia.browser
$B boost com.ardia.browser 2     # 1 or 2 (a soft limiter prevents clipping)
$B status
$B reset com.ardia.browser       # back to normal
```

Settings live in `~/Library/Application Support/Laras-rs/settings.json`. Helpers of an app
(`com.ardia.browser.helper`) follow the app's key.

An app only gets a tap while its sound is changed (volume not 100%, muted, or boosted). Volume within 3% of 100%
snaps to 100%. Apps that are not in settings are never tapped.

Needs macOS 15.4+ and the audio recording permission for the terminal you run it from.

## Code map

| File | What |
| --- | --- |
| `src/tap.rs` | process tap, private aggregate device, IOProc with smoothed gain and limiter (FineTune: ProcessTapController, SoftLimiter) |
| `src/engine.rs` | one tap per app that needs it, rebuilt when the output device or the app's processes change |
| `src/settings.rs` | settings.json, gain and `needs_tap` rules |
| `src/ui.rs` | minimal menu bar popover (AppKit via objc2) |
| `src/audio.rs` | reading Core Audio properties |
| `src/limiter.rs` | soft-knee limiter |

`cargo test` covers the gain math, limiter, settings and process matching.

## Known limits (phase 2)

- Output follows the default device only by rebuilding taps. Real switching comes in phase 3.
- No crash handler like FineTune's CrashGuard. Not needed so far: taps are private and macOS removes them when the process dies.
- Volume of a TV on HDMI (software volume) is phase 3.
