# laras-rs

Per-app volume mixer for macOS, written in Rust. A port of [FineTune](https://github.com/ronitsingh10/FineTune) v1.9.0 (GPL-3.0), done in phases.

Based on FineTune by Ronit Singh. This port keeps the GPL-3.0 license and the original copyright.

## Status

- Phase 1 (one tap from Rust): passed. Volume drops, `kill -9` does not leave the app muted.
- Phase 2 (volume engine): code done, tests pass. Gate: a full day of use without lost sound.
- Phase 3 (meeting room): code done, waiting for the meeting-room test. Output and mic priority (the device you chose
  last is on top; plugging or unplugging goes to the top present one), software volume for outputs without a volume
  control (HDMI TV, Multi-Output), a volume per device inside a Multi-Output, and fixes for FineTune's macOS 27 bugs
  (#491, #501, #483, #512, #493). Apps on a call are left untapped.
- Phase 4: code done, not tried by hand yet. Settings window (footer button): launch at login (SMAppService, bundle only),
  F10/F11/F12 (mute, down, up) for outputs without a volume control (needs the Accessibility permission, unverified on macOS 27.3, see
  FineTune #513), and up/down order of the output and mic priority. Scrolling over a slider moves it. The keys show a small volume panel. Moving the volume unmutes.
- Phase 5 (EQ): 10-band EQ per app with FineTune's 20 presets, in a second popover (EQ button on each app card).
  CLI: `laras-rs eq <bundle> flat|<10 dB values>`. Not yet tried on a live call or in the meeting room.

## Menu bar app

```bash
./scripts/bundle.sh                 # builds and signs target/Laras-rs.app
open target/Laras-rs.app            # icon appears in the menu bar
```

Click the icon: one row per app that is playing sound (or has settings), with a slider, Mute and a 1x/2x boost
button. It edits `settings.json`; the engine runs in a background thread of the same app. The first start asks for
audio recording permission. 

The look follows the mockup in the plan: OUTPUT (device list only when external gear exists, plus volume),
MIC (same rule), APPS cards with 1x/2x boost and Mute, Reset all. Widgets are drawn by hand in `src/widgets.rs`.
The Settings button in the footer opens a window with the login item, the volume keys and the device priority order.

Icon: five bars in a symmetric arch. "Laras" is a gamelan tuning, "selaras" means in harmony; the bars read as an
audio level and as a row of gamelan keys. Regenerate with `swift scripts/make-icon.swift` and
`iconutil -c icns assets/AppIcon.iconset -o assets/AppIcon.icns`.

Debug aid: `open --env LARAS_SHOW_POPOVER=1 target/Laras-rs.app` opens the popover at start and keeps it open,
so it can be screenshotted (`screencapture -l <window id>`). Add `--env LARAS_SHOW_EQ=<bundle id>` to open that
app's EQ panel too. `LARAS_SHOW_SETTINGS=1` opens Settings, `LARAS_SHOW_HUD=1` keeps the volume panel up.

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

An app only gets a tap while its sound is changed (volume not 100%, muted, boosted, or EQ not flat). Volume within 3%
of 100% snaps to 100%, and the tap is released after 3 seconds at 100%. Apps that are not in settings are never
tapped, except while the software output volume is below 100%.

Needs macOS 15.4+ and the audio recording permission for the terminal you run it from.

## Code map

| File | What |
| --- | --- |
| `src/tap.rs` | process tap, private aggregate device, IOProc with smoothed gain and limiter (FineTune: ProcessTapController, SoftLimiter) |
| `src/engine.rs` | one tap per app that needs it, rebuilt when the output device or the app's processes change |
| `src/settings.rs` | settings.json, gain and `needs_tap` rules |
| `src/ui.rs` | menu bar popover (AppKit via objc2) |
| `src/widgets.rs` | hand-drawn flat button, slider, clickable row |
| `src/devices.rs` | output and mic devices, default device, output volume |
| `src/audio.rs` | reading Core Audio properties |
| `src/limiter.rs` | soft-knee limiter |
| `src/login_item.rs` | launch at login (SMAppService) |
| `src/hud.rs` | the small volume panel shown after F11/F12 |
| `src/media_keys.rs` | F10/F11/F12 through a CGEventTap, only for outputs without a volume control |

`cargo test` covers the gain math, limiter, settings and process matching.

## Known limits (phase 2)

- Output follows the default device only by rebuilding taps. Real switching comes in phase 3.
- No crash handler like FineTune's CrashGuard. Not needed so far: taps are private and macOS removes them when the process dies.
- Volume of a TV on HDMI (software volume) is phase 3.
