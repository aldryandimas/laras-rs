# laras-rs

Per-app volume mixer for macOS, written in Rust. A menu bar app: one slider per app, mute, 2x boost, a 10-band EQ,
and a quick output and mic switcher. A port of [FineTune](https://github.com/ronitsingh10/FineTune) v1.9.0 by Ronit Singh.

Based on FineTune. This port keeps the GPL-3.0 license and the original copyright.

Needs macOS 15.4 or newer. Built and tried on macOS 27.3.

## Features

- **Per-app volume, mute and boost (1x or 2x with a soft limiter).** Scroll over a slider to move it.
- **10-band EQ per app** (31 Hz to 16 kHz, ±12 dB) with FineTune's 20 presets. Opens from the EQ button on an app card.
- **Output and mic switcher.** The list only shows when external gear is plugged in.
- **Device priority.** The device you pick last goes to the top. When a device is plugged in or removed, Laras switches
  to the top one that is present. The order can be changed in Settings.
- **Software volume for outputs without a volume control** (HDMI TV, Multi-Output). It scales every app. A Multi-Output
  also lists its devices, each with its own volume.
- **Volume keys for those outputs:** F10 mutes, F11 and F12 turn the volume down and up, and a small panel shows the
  result. Outputs that have a volume control are left to macOS.
- **Launch at login.**
- Fixes for FineTune's macOS 27 bugs: #491, #501, #483, #512, #493.

Not ported from FineTune: AutoEQ, loudness, DDC, a different output per app, multi-device output, the VU meter and
auto-update.

## Run it

```bash
./scripts/bundle.sh                 # builds and signs target/Laras-rs.app
open target/Laras-rs.app            # the icon appears in the menu bar
```

The first start asks for the audio recording permission. The volume keys also need the Accessibility permission
(Settings > Volume keys; Laras opens System Settings when it is missing). Launch at login only works from the `.app`.

Signing uses the "Apple Development" certificate on the Mac. Signing with the same identity every time keeps macOS from
asking for the audio permission again after each build.

### Settings

The Settings button in the footer opens a window with:

- Launch at login.
- Volume keys (F10/F11/F12) on or off.
- The order of the output and mic priority, with up and down buttons. A device that is unplugged keeps its rank.

Everything is stored in `~/Library/Application Support/Laras-rs/settings.json`. The log is wherever you send stdout,
for example `open --stdout ~/laras-rs.log --stderr ~/laras-rs.log target/Laras-rs.app`.

## How it works

The UI only edits `settings.json`. An engine thread reloads that file when it changes and does the audio. Output
device, mic and device volume go straight to Core Audio.

- **A tap only exists while an app's sound is changed:** volume not 100%, muted, boosted, or an EQ that is not flat.
  Apps at 100% are never touched. Building or removing a tap mutes the app for a moment, so a tap stays alive 3 seconds
  after the app is back at 100%.
- A volume within 3% of 100% snaps to 100%.
- While the software output volume is below 100%, or the output is muted, every app with an audio process is tapped.
- Per tap the order is EQ, then gain (smoothed over 30 ms), then the soft limiter.
- Helpers of an app (`com.ardia.browser.helper`) follow the app's settings key.
- Apps that are on a call (they record while they play) are left untapped, and so are apps that play to another device
  than the default output. Their Laras volume and EQ do not apply.
- Devices are polled every 500 ms, not watched with Core Audio listeners.

## Command line

```bash
cargo build --release
B=./target/release/laras-rs

$B list                          # processes that talk to Core Audio, find the bundle id here
$B devices                       # outputs and mics (also the devices inside a Multi-Output)
$B run                           # the engine without the UI, Ctrl-C to stop

# from another terminal; a running engine picks it up within half a second
$B set com.ardia.browser 0.5     # volume 0.0 to 1.0
$B mute com.ardia.browser
$B unmute com.ardia.browser
$B boost com.ardia.browser 2     # 1 or 2
$B eq com.ardia.browser flat     # or 10 dB values, 31 Hz to 16 kHz
$B status
$B reset com.ardia.browser       # back to normal
```

From a terminal, the audio recording permission goes to the terminal app.

## Debug aids

Environment variables for screenshots, set with `open --env NAME=value target/Laras-rs.app`:

- `LARAS_SHOW_POPOVER=1` opens the popover at start and keeps it open. Add `LARAS_SHOW_EQ=<bundle id>` to open that
  app's EQ panel too.
- `LARAS_SHOW_SETTINGS=1` opens the Settings window.
- `LARAS_SHOW_HUD=1` keeps the volume panel up (`muted` shows the muted one).

Capture only the Laras windows (`screencapture -x -o -l <window id>`). A full-screen capture grabs your other windows.

## Code map

| File | What |
| --- | --- |
| `src/main.rs` | the command line |
| `src/engine.rs` | one tap per app that needs it, device priority, the rules for calls and hidden devices |
| `src/tap.rs` | process tap, private aggregate device, IOProc with EQ, smoothed gain and limiter |
| `src/eq.rs` | peaking biquads, the 20 presets |
| `src/limiter.rs` | soft-knee limiter |
| `src/settings.rs` | `settings.json`, gain and `needs_tap` rules, priority ordering |
| `src/devices.rs` | output and mic devices, default device, device volume |
| `src/audio.rs` | reading Core Audio properties, the process list |
| `src/ui.rs` | menu bar popover, EQ panel and Settings window (AppKit through objc2) |
| `src/widgets.rs` | hand-drawn flat button, sliders, clickable row |
| `src/media_keys.rs` | F10/F11/F12 through a CGEventTap |
| `src/hud.rs` | the small volume panel after the volume keys |
| `src/login_item.rs` | launch at login (SMAppService) |

`cargo test` covers the gain math, limiter, EQ, settings, priority ordering, process matching and key decoding.

Icon: five bars in a symmetric arch. "Laras" is a gamelan tuning, "selaras" means in harmony; the bars read as an
audio level and as a row of gamelan keys. Regenerate with `swift scripts/make-icon.swift` and
`iconutil -c icns assets/AppIcon.iconset -o assets/AppIcon.icns`.

## Known limits

- Not tried yet on real gear: the priority auto-switch with a USB meeting cam and an HDMI TV, a Multi-Output with two or
  more devices, the volume keys on a TV, and live calls (Zoom, Meet, Discord, WeChat). That is the meeting-room test.
- While an app is on a call it is untapped, so the software output volume and mute do not reach it. macOS also ducks
  other apps during calls; FineTune's fix (PR #482) is not ported because it is unverified on macOS 27.3.
- The popover updates itself while it is open (output volume every 0.1 s, devices and apps every second), but not while
  a mouse button is down or the EQ panel is open.
- No crash handler like FineTune's CrashGuard. Taps are private, so macOS removes them when the process dies. Quitting
  with `kill -9` does not leave an app muted.
- Do not run Laras together with the Swift FineTune: both create taps and they conflict.
