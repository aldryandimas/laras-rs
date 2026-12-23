// F10/F11/F12 (mute, volume down/up) for outputs that have no volume control of their own, like an HDMI TV.
// For those, macOS shows a crossed-out speaker and does nothing. Here the keys move the software volume.
// Outputs with a hardware volume are left to macOS: the key press passes through untouched.
//
// Needs the Accessibility permission, because the tap swallows the key press it handled.
// Not verified on macOS 27.3 yet: FineTune #513 reports the permission not showing up there.

use std::ffi::c_void;
use std::path::PathBuf;
use std::ptr::{null_mut, NonNull};
use std::sync::atomic::{AtomicPtr, Ordering};
use std::sync::OnceLock;

use objc2_app_kit::{NSEvent, NSEventSubtype};
use objc2_core_foundation::{kCFRunLoopCommonModes, CFMachPort, CFRetained, CFRunLoop, CFRunLoopSource};
use objc2_core_graphics::{CGEvent, CGEventTapLocation, CGEventTapOptions, CGEventTapPlacement, CGEventTapProxy, CGEventType};

use crate::audio::default_output_device_uid;
use crate::devices;
use crate::settings;

/// NX_SYSDEFINED: the event type media keys arrive as.
const SYSTEM_DEFINED: u32 = 14;
/// NX_SUBTYPE_AUX_CONTROL_BUTTONS
const MEDIA_KEY_SUBTYPE: NSEventSubtype = NSEventSubtype(8);
const KEY_SOUND_UP: i64 = 0;
const KEY_SOUND_DOWN: i64 = 1;
const KEY_MUTE: i64 = 7;
/// One key press moves the slider by 1/16, like the macOS volume keys.
const STEP: f32 = 1.0 / 16.0;

static SETTINGS_PATH: OnceLock<PathBuf> = OnceLock::new();
/// The callback needs the tap to switch it back on when macOS turns it off.
static TAP_PORT: AtomicPtr<CFMachPort> = AtomicPtr::new(null_mut());

#[derive(Debug, PartialEq)]
enum VolumeKey {
    Up,
    Down,
    Mute,
}

/// Reads the key and its state from the `data1` of a media key event.
/// Returns None for keys that are not volume up or down. The bool is true for key down.
fn decode(data1: i64) -> Option<(VolumeKey, bool)> {
    let key_code = (data1 & 0xFFFF_0000) >> 16;
    let key_flags = data1 & 0x0000_FFFF;
    let is_down = (key_flags & 0xFF00) >> 8 == 0xA;
    match key_code {
        KEY_SOUND_UP => Some((VolumeKey::Up, is_down)),
        KEY_SOUND_DOWN => Some((VolumeKey::Down, is_down)),
        KEY_MUTE => Some((VolumeKey::Mute, is_down)),
        _ => None,
    }
}

fn next_volume(slider: f32, key: &VolumeKey) -> f32 {
    let moved = match key {
        VolumeKey::Up => slider + STEP,
        VolumeKey::Down => slider - STEP,
        VolumeKey::Mute => slider,
    };
    moved.clamp(0.0, 1.0)
}

fn default_output_name() -> String {
    let default_id = devices::default_output().unwrap_or(0);
    let outputs = devices::output_devices().unwrap_or_default();
    outputs.into_iter().find(|device| device.id == default_id).map_or("Output".to_string(), |device| device.name)
}

/// True when the key press was ours and must not reach macOS.
fn handle_media_key(event: &CGEvent) -> bool {
    let Some(ns_event) = NSEvent::eventWithCGEvent(event) else {
        return false;
    };
    if ns_event.subtype() != MEDIA_KEY_SUBTYPE {
        return false;
    }
    let Some((key, is_down)) = decode(ns_event.data1() as i64) else {
        return false;
    };
    let has_hardware_volume = devices::default_output().is_ok_and(|id| devices::volume(id).is_some());
    if has_hardware_volume {
        return false;
    }
    if !is_down {
        return true; // the key-down was ours, so its key-up must not leak to macOS either
    }

    let (Some(path), Ok(device_uid)) = (SETTINGS_PATH.get(), default_output_device_uid()) else {
        return false;
    };
    let mut settings = match settings::load(path) {
        Ok(settings) => settings,
        Err(message) => {
            eprintln!("volume key ignored: {message}");
            return false;
        }
    };
    let remembered_volume = settings.software_output_volume.get(&device_uid).copied().unwrap_or(1.0);
    if key == VolumeKey::Mute {
        settings.toggle_output_mute(&device_uid);
    } else {
        // A step starts from the volume the output had before it was muted, and unmutes.
        settings.set_software_output_slider(&device_uid, next_volume(remembered_volume, &key));
    }
    let muted = settings.is_output_muted(&device_uid);
    let shown_volume = settings.software_output_volume.get(&device_uid).copied().unwrap_or(1.0);
    if let Err(message) = settings::save(path, &settings) {
        eprintln!("could not save settings: {message}");
    }
    crate::hud::show(&default_output_name(), shown_volume, muted);
    true
}

unsafe extern "C-unwind" fn on_event(_proxy: CGEventTapProxy, event_type: CGEventType, event: NonNull<CGEvent>, _info: *mut c_void) -> *mut CGEvent {
    if event_type == CGEventType::TapDisabledByTimeout || event_type == CGEventType::TapDisabledByUserInput {
        let port = TAP_PORT.load(Ordering::SeqCst);
        if let Some(port) = unsafe { port.as_ref() } {
            CGEvent::tap_enable(port, true);
        }
        return event.as_ptr();
    }
    if event_type.0 == SYSTEM_DEFINED && handle_media_key(unsafe { event.as_ref() }) {
        return null_mut(); // swallowed
    }
    event.as_ptr()
}

/// A running tap. Dropping it switches the keys back to macOS.
pub struct MediaKeys {
    port: CFRetained<CFMachPort>,
    source: CFRetained<CFRunLoopSource>,
}

impl MediaKeys {
    /// Err when macOS refuses the tap, which almost always means the Accessibility permission is missing.
    pub fn start(settings_path: PathBuf) -> Result<MediaKeys, String> {
        let _ = SETTINGS_PATH.set(settings_path);
        let mask = 1u64 << SYSTEM_DEFINED;
        let port = unsafe {
            CGEvent::tap_create(
                CGEventTapLocation::SessionEventTap,
                CGEventTapPlacement::HeadInsertEventTap,
                CGEventTapOptions::Default,
                mask,
                Some(on_event),
                null_mut(),
            )
        }
        .ok_or("macOS refused the event tap: Laras needs the Accessibility permission")?;
        let source = CFMachPort::new_run_loop_source(None, Some(&port), 0).ok_or("could not make a run loop source")?;
        let run_loop = CFRunLoop::main().ok_or("no main run loop")?;
        run_loop.add_source(Some(&source), unsafe { kCFRunLoopCommonModes });
        CGEvent::tap_enable(&port, true);
        TAP_PORT.store(&*port as *const CFMachPort as *mut CFMachPort, Ordering::SeqCst);
        Ok(MediaKeys { port, source })
    }
}

impl Drop for MediaKeys {
    fn drop(&mut self) {
        TAP_PORT.store(null_mut(), Ordering::SeqCst);
        CGEvent::tap_enable(&self.port, false);
        if let Some(run_loop) = CFRunLoop::main() {
            run_loop.remove_source(Some(&self.source), unsafe { kCFRunLoopCommonModes });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What macOS sends: key code in the high 16 bits, 0xA00 for down and 0xB00 for up in the low ones.
    fn data1(key_code: i64, is_down: bool) -> i64 {
        (key_code << 16) | if is_down { 0xA00 } else { 0xB00 }
    }

    #[test]
    fn volume_keys_are_decoded_with_their_state() {
        assert_eq!(decode(data1(KEY_SOUND_UP, true)), Some((VolumeKey::Up, true)));
        assert_eq!(decode(data1(KEY_SOUND_DOWN, false)), Some((VolumeKey::Down, false)));
    }

    #[test]
    fn the_mute_key_is_decoded_and_does_not_move_the_slider() {
        assert_eq!(decode(data1(KEY_MUTE, true)), Some((VolumeKey::Mute, true)));
        assert_eq!(next_volume(0.5, &VolumeKey::Mute), 0.5);
    }

    #[test]
    fn other_media_keys_are_ignored() {
        let brightness = 2;
        let play_pause = 16;
        assert_eq!(decode(data1(brightness, true)), None);
        assert_eq!(decode(data1(play_pause, true)), None);
    }

    #[test]
    fn a_key_press_moves_the_slider_one_step_and_stays_inside_0_to_1() {
        assert_eq!(next_volume(0.5, &VolumeKey::Up), 0.5 + STEP);
        assert_eq!(next_volume(0.5, &VolumeKey::Down), 0.5 - STEP);
        assert_eq!(next_volume(1.0, &VolumeKey::Up), 1.0);
        assert_eq!(next_volume(0.0, &VolumeKey::Down), 0.0);
    }
}
