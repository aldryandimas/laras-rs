# laras-rs

Per-app volume mixer for macOS, written in Rust. A port of [FineTune](https://github.com/ronitsingh10/FineTune) v1.9.0 (GPL-3.0), done in phases.

Based on FineTune by Ronit Singh. This port keeps the GPL-3.0 license and the original copyright.

## Phase 1 (this commit): one tap, one app

```bash
cargo build --release
./target/release/laras-rs list                                   # processes that talk to Core Audio
./target/release/laras-rs tap --bundle com.ardia.browser --volume 0.5
```

While it runs, type a volume (0.0 to 4.0) and Enter, or `q` to quit.
On exit it prints how many times the IOProc ran and the loudest input sample, as proof audio flowed.

Flow (same as FineTune's `ProcessTapController`): process tap (mutes the app while tapped) -> private
aggregate device on the default output -> IOProc that multiplies samples by the gain.

Phase 1 passes when the volume drops and a force quit (`kill -9`) does not leave the app muted.

Needs macOS 15.4+ and the audio recording permission for the terminal you run it from.
