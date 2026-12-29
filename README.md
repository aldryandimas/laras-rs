<p align="center">
  <img src="assets/preview.png" width="128" alt="Laras icon">
</p>

<h1 align="center">Laras</h1>

<p align="center">
  <b>A volume slider for every app on your Mac.</b><br>
  Turn Zoom down, keep the music up, send the sound to the TV, all from the menu bar.
</p>

<p align="center">
  <a href="https://github.com/aldryandimas/laras-rs/releases/latest"><img src="https://img.shields.io/github/v/release/aldryandimas/laras-rs?color=black" alt="Latest release"></a>
  <img src="https://img.shields.io/badge/macOS-15.4%2B-black" alt="macOS 15.4 or newer">
  <img src="https://img.shields.io/badge/Apple%20silicon-black" alt="Apple silicon">
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-GPL--3.0-black" alt="GPL-3.0"></a>
</p>

<p align="center">
  <img src="assets/popover.png" width="440" alt="The Laras menu bar popover">
</p>

Laras lives in the menu bar. Click it and you get one slider per app that is making sound, plus a quick way to switch
the output and the mic. It is a Rust port of [FineTune](https://github.com/ronitsingh10/FineTune) by Ronit Singh, and
it keeps FineTune's license (GPL-3.0) and copyright.

## Install

With [Homebrew](https://brew.sh):

```bash
brew tap aldryandimas/laras https://github.com/aldryandimas/laras-rs
brew install --cask laras
```

Open **Laras** from Launchpad or `/Applications`. The icon shows up in the menu bar.

### Update

```bash
brew update
brew upgrade --cask laras
```

Quit Laras first, then open it again after the upgrade. Every release is on the
[releases page](https://github.com/aldryandimas/laras-rs/releases) with its notes.

### Uninstall

```bash
brew uninstall --cask laras      # add --zap to also remove the settings
```

### Without Homebrew

Download `Laras-<version>.zip` from the [releases page](https://github.com/aldryandimas/laras-rs/releases), unzip it
and drag the app to `/Applications`. The app is not notarized, so the first time use right-click, then Open.

## What you get

**Per app**
- A volume slider for each app, from silent to 2x. Scroll over a slider to move it.
- Mute, and a 2x boost with a soft limiter so it does not clip.
- A 10-band EQ (31 Hz to 16 kHz, ±12 dB) with FineTune's 20 presets. The EQ button lights up when the EQ is not flat.

**Devices**
- **A different output for each app, or several at once.** The Out button on an app card opens a panel with Single
  (one device, or System Audio to follow the default) and Multi (tick any devices, the app plays on all of them). The
  button shows how many ("Out 2", or "Out 1/2" when one is unplugged). If every chosen device is unplugged the button
  reads "Out !" and the app plays on the default output.
- Switch the output and the mic from the popover. The list only shows up when external gear is plugged in. Picking an
  output moves every app with it: the Out button pins of all apps are reset to System Audio.
- Device priority: the device you pick last goes to the top. Plug something in or pull it out and Laras switches to the
  top device that is present. A connected Bluetooth output wins over the list. You can reorder the list in Settings.
- Software volume for outputs that have no volume control, like an HDMI TV or a Multi-Output device. It scales every
  app on that output, also apps you sent there with the Out button. A Multi-Output also lists its devices, each with its own volume.
- F10, F11 and F12 control that volume (mute, down, up), with a small panel showing the result. Outputs that have a
  volume control are left to macOS.

**Everything else**
- The popover updates itself while it is open.
- Launch at login.
- Fixes for FineTune's macOS 27 bugs: #491, #501, #483, #512 and #493.

Not ported from FineTune: AutoEQ, loudness, DDC, the VU meter and the in-app updater (use `brew upgrade`).

## First start

- Laras asks for **audio recording** permission. That is how macOS lets it change the sound of other apps.
- The volume keys also need **Accessibility**. Settings > Volume keys opens System Settings when it is missing.
- Settings (footer button) holds launch at login, the volume keys on or off, and the priority order.

Everything is saved in `~/Library/Application Support/Laras-rs/settings.json`.

## How it works

The UI only edits `settings.json`. An engine thread reloads that file when it changes and does the audio. Output
device, mic and device volume go straight to Core Audio.

- An app only gets a tap while its sound is changed (volume not 100%, muted, boosted or an EQ that is not flat). Apps
  at 100% are never touched. Building or removing a tap mutes the app for a moment, so a tap stays 3 seconds after the
  app is back at 100%.
- A volume within 3% of 100% snaps to 100%.
- Per tap the order is EQ, then gain (smoothed over 30 ms), then the soft limiter.
- Apps that are on a call are left alone unless you changed their volume or muted them, and so are apps that play to another device than the default output
  (unless you sent them to chosen devices yourself).
- An app sent to several devices gets one aggregate device with all of them. The first device is the clock (a wired device before a Bluetooth or AirPlay one), the others
  are drift-compensated, and the EQ and gain run once for all.
- Devices are polled once a second.

## Command line

The binary also works from a terminal, which is handy for scripting. From a terminal the audio permission goes to the
terminal app.

```bash
cargo build --release
B=./target/release/laras-rs

$B list                          # processes that talk to Core Audio, find the bundle id here
$B devices                       # outputs and mics
$B run                           # the engine without the UI, Ctrl-C to stop

# from another terminal; a running engine picks it up within a second
$B set com.ardia.browser 0.5     # volume 0.0 to 1.0
$B mute com.ardia.browser
$B unmute com.ardia.browser
$B boost com.ardia.browser 2     # 1 or 2
$B eq com.ardia.browser flat     # or 10 dB values, 31 Hz to 16 kHz
$B route com.ardia.browser multi <uid> <uid>   # or: single <uid>, default (uids are in `devices`)
$B status
$B reset com.ardia.browser       # back to normal
```

## Build from source

You need Rust and the Xcode command line tools.

```bash
./scripts/bundle.sh                 # builds and signs target/Laras-rs.app
open target/Laras-rs.app
cargo test
```

`bundle.sh` signs with your "Apple Development" certificate. Signing with the same identity every time keeps macOS from
asking for the audio permission again after each build. `SIGN_IDENTITY=- ./scripts/bundle.sh` signs ad-hoc instead.

<details>
<summary>Code map</summary>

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

</details>

<details>
<summary>Debug aids</summary>

Environment variables for screenshots, set with `open --env NAME=value target/Laras-rs.app`:

- `LARAS_SHOW_POPOVER=1` opens the popover at start and keeps it open. Add `LARAS_SHOW_EQ=<bundle id>` to open that
  app's EQ panel too.
- `LARAS_SHOW_SETTINGS=1` opens the Settings window.
- `LARAS_SHOW_HUD=1` keeps the volume panel up (`muted` shows the muted one).

Capture only the Laras windows (`screencapture -x -o -l <window id>`). A full-screen capture grabs your other windows.
The log is wherever you send stdout, for example
`open --stdout ~/laras-rs.log --stderr ~/laras-rs.log target/Laras-rs.app`.

</details>

## Releasing

1. Bump `version` in `Cargo.toml` and merge it.
2. Tag and push: `git tag v0.2.0 && git push origin v0.2.0`.

The `release` workflow builds the app, publishes the GitHub release with `Laras-<version>.zip` and prints the checksum
in the run summary.
3. Put that version and sha256 in `Casks/laras.rb` through a pull request (`main` is protected).

After that, people get it with `brew upgrade --cask laras`.

## Icon

Five bars in a symmetric arch. "Laras" is a gamelan tuning, "selaras" means in harmony; the bars read as an audio
level and as a row of gamelan keys. Regenerate with `swift scripts/make-icon.swift` and
`iconutil -c icns assets/AppIcon.iconset -o assets/AppIcon.icns`.

## License

GPL-3.0-or-later. Based on [FineTune](https://github.com/ronitsingh10/FineTune), copyright Ronit Singh.
