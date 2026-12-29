// The engine: keeps one tap per app that needs it, and nothing for apps at 100%.
// Reads settings.json (reloads when it changes) and checks running apps once a second.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;
use std::thread::Thread;
use std::time::{Duration, Instant, SystemTime};

use objc2::rc::autoreleasepool;
use objc2_core_audio::AudioObjectID;

use crate::audio::{default_output_device_uid, describe_processes, AudioProcess};
use crate::devices::{self, Device};
use crate::eq::BAND_COUNT;
use crate::settings::{self, target_outputs, top_output, top_priority, AppSettings, Settings};
use crate::tap::{start_tap, Tap};

/// How often running apps are scanned. A settings change made by this process wakes the engine right away.
const CHECK_EVERY: Duration = Duration::from_secs(1);
/// A slider saves many times a second, so the engine rests this long after picking up a change.
const AFTER_SETTINGS_CHANGE: Duration = Duration::from_millis(100);
/// A running tap keeps the audio hardware on, and then the Mac never idle sleeps.
const KEEP_SILENT_TAP_FOR: Duration = Duration::from_secs(30);
const RETRY_FAILED_TAP_AFTER: Duration = Duration::from_secs(5);
/// A tap at 100% stays alive this long before it is released. Building or destroying a tap
/// mutes the app for a moment (an audible click), so dragging back and forth over 97% must not do it each time.
const KEEP_TAP_AT_UNITY_FOR: Duration = Duration::from_secs(3);

static ENGINE_THREAD: OnceLock<Thread> = OnceLock::new();

/// Makes the engine look at the settings now instead of at its next scan.
pub fn wake() {
    if let Some(engine_thread) = ENGINE_THREAD.get() {
        engine_thread.unpark();
    }
}

/// "com.ardia.browser" matches itself and its helpers ("com.ardia.browser.helper"),
/// but not "com.ardia.browser2".
pub fn bundle_matches_app(app_key: &str, process_bundle_id: &str) -> bool {
    if app_key.is_empty() {
        return false; // processes without a bundle id must never match
    }
    process_bundle_id == app_key || process_bundle_id.strip_prefix(app_key).is_some_and(|rest| rest.starts_with('.'))
}

/// Every app the engine looks at: the ones in settings, plus any other app with an audio process
/// (at default settings), because the software output volume has to reach all of them.
fn apps_to_manage(settings: &Settings, process_bundle_ids: &[String]) -> BTreeMap<String, AppSettings> {
    let mut apps = settings.apps.clone();
    let mut bundle_ids: Vec<&String> = process_bundle_ids.iter().filter(|id| !id.is_empty() && !is_system_service(id)).collect();
    // Sorted, so "com.x" comes before "com.x.helper" and the helper is covered by its app instead of tapped twice.
    bundle_ids.sort();
    for bundle_id in bundle_ids {
        let covered = apps.keys().any(|key| bundle_matches_app(key, bundle_id));
        if !covered {
            apps.insert(bundle_id.clone(), AppSettings::default());
        }
    }
    apps
}

/// What the software output volume does to an app on these devices. Devices with their own volume control are
/// left alone. A tap has one gain for all its devices, so with several the quietest software volume wins.
fn output_gain(settings: &Settings, device_uids: &[String], outputs: &[Device]) -> f32 {
    let mut gain = 1.0_f32;
    for uid in device_uids {
        let has_hardware_volume = outputs.iter().find(|device| &device.uid == uid).is_some_and(|device| devices::volume(device.id).is_some());
        if !has_hardware_volume {
            gain = gain.min(settings.software_output_gain(uid));
        }
    }
    gain
}

/// Apple services that show up as audio clients but are not apps the user mixes. Compared in lower case,
/// because macOS 27 reports "com.apple.MediaRemoteUIService" (FineTune #493).
const SYSTEM_SERVICE_PREFIXES: [&str; 1] = ["com.apple.mediaremote"];

pub fn is_system_service(bundle_id: &str) -> bool {
    let lowercase = bundle_id.to_lowercase();
    SYSTEM_SERVICE_PREFIXES.iter().any(|prefix| lowercase.starts_with(prefix))
}

/// False for a name made only of spaces and invisible marks (macOS 27 names the same service "\u{200E}").
pub fn has_visible_text(name: &str) -> bool {
    let invisible = |c: char| {
        c.is_whitespace() || c.is_control() || matches!(c, '\u{200B}'..='\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2060}'..='\u{2064}' | '\u{FEFF}')
    };
    name.chars().any(|c| !invisible(c))
}

/// Why an app must be left alone right now, or None when it is safe to tap.
/// `follows_default` is false for an app the user sent to chosen devices: it is moved on purpose,
/// so playing somewhere else than the default output is expected.
/// `volume_changed` is true when the user turned this app down, up or off.
fn leave_untapped_reason(
    processes: &[&AudioProcess],
    allowed_output_ids: &[AudioObjectID],
    follows_default: bool,
    volume_changed: bool,
) -> Option<&'static str> {
    // An app that records while it plays is on a call. Re-rendering its sound through our aggregate delays it
    // past what macOS echo cancellation expects, and macOS then ducks the call very quiet (FineTune #501, #483).
    // A volume the user set on purpose is worth that risk. An EQ or the software output volume alone is not.
    if !volume_changed && processes.iter().any(|process| process.is_capturing) {
        return Some("on a call");
    }
    if !follows_default {
        return None;
    }
    // The tap is clocked by the default output. If the app plays somewhere else (a hidden USB device behind a
    // Bluetooth output), the tap would hear nothing while muting the app (FineTune #491).
    let known_devices: Vec<&AudioProcess> = processes.iter().copied().filter(|process| !process.output_device_ids.is_empty()).collect();
    let plays_on_allowed = known_devices.iter().any(|process| process.output_device_ids.iter().any(|id| allowed_output_ids.contains(id)));
    if !known_devices.is_empty() && !plays_on_allowed {
        return Some("plays to a device other than the default output");
    }
    None
}

/// True when the app is silent and can do without a tap until it plays again. Only for an app at 100% on the
/// default output: a muted, lowered or routed app would be loud or on the wrong device for a moment on resume.
fn can_release_silent_tap(processes: &[&AudioProcess], gain: f32, follows_default: bool) -> bool {
    let is_playing = processes.iter().any(|process| process.is_playing);
    !is_playing && gain == 1.0 && follows_default
}

struct RunningTap {
    tap: Tap,
    process_ids: Vec<AudioObjectID>,
    /// The output devices (UIDs) the tap plays on. A tap is bound to them, so another list means a new tap.
    device_uids: Vec<String>,
    /// Sample rate of the first device when the tap was built. The EQ and volume ramp are worked out for it.
    sample_rate: f64,
}

struct Engine {
    taps: HashMap<String, RunningTap>,
    output_uid: Option<String>,
    retry_after: HashMap<String, Instant>,
    at_unity_since: HashMap<String, Instant>,
    silent_since: HashMap<String, Instant>,
    known_output_uids: Vec<String>,
    known_input_uids: Vec<String>,
    started_at: Instant,
}

impl Engine {
    fn log(&self, message: &str) {
        println!("[{:>6}s] {message}", self.started_at.elapsed().as_secs());
    }

    /// The app is back at 100%: pass its sound through untouched, and only drop the tap if it stays that way.
    fn release_tap_after_grace(&mut self, key: &str, gain: f32) {
        let Some(running) = self.taps.get(key) else {
            return;
        };
        running.tap.set_gain(gain);
        running.tap.set_eq(&[0.0; BAND_COUNT]); // needs_tap is false, so the EQ is flat
        let since = *self.at_unity_since.entry(key.to_string()).or_insert_with(Instant::now);
        if since.elapsed() >= KEEP_TAP_AT_UNITY_FOR {
            self.taps.remove(key);
            self.at_unity_since.remove(key);
            self.log(&format!("tap off  {key}"));
        }
    }

    /// When a device is plugged in or removed, go to the most wanted one that is present.
    /// Only on a change of the device list, so switching by hand in System Settings is left alone.
    fn apply_device_priority(&mut self, settings: &Settings) {
        let outputs = devices::output_devices().unwrap_or_default();
        let mut output_uids: Vec<String> = outputs.iter().map(|device| device.uid.clone()).collect();
        output_uids.sort();
        if output_uids != self.known_output_uids {
            self.known_output_uids = output_uids.clone();
            let bluetooth_uids: Vec<String> = outputs.iter().filter(|device| devices::is_bluetooth(device.transport)).map(|device| device.uid.clone()).collect();
            if let Some(top) = top_output(&settings.output_priority, &bluetooth_uids, &output_uids) {
                if let Some(device) = outputs.iter().find(|device| &device.uid == top) {
                    if devices::default_output().ok() != Some(device.id) {
                        self.log(&format!("output priority: switching to {}", device.name));
                        let _ = devices::set_default_output(device.id);
                    }
                }
            }
        }

        let inputs = devices::input_devices().unwrap_or_default();
        let mut input_uids: Vec<String> = inputs.iter().map(|device| device.uid.clone()).collect();
        input_uids.sort();
        if input_uids != self.known_input_uids {
            self.known_input_uids = input_uids.clone();
            if let Some(top) = top_priority(&settings.input_priority, &input_uids) {
                if let Some(device) = inputs.iter().find(|device| &device.uid == top) {
                    if devices::default_input().ok() != Some(device.id) {
                        self.log(&format!("mic priority: switching to {}", device.name));
                        let _ = devices::set_default_input(device.id);
                    }
                }
            }
        }
    }

    fn sync(&mut self, settings: &Settings) {
        self.output_uid = default_output_device_uid().ok();
        let Some(default_uid) = self.output_uid.clone() else {
            return;
        };
        let outputs = devices::output_devices().unwrap_or_default();
        let present_uids: Vec<String> = outputs.iter().map(|device| device.uid.clone()).collect();

        let processes = match describe_processes() {
            Ok(processes) => processes,
            Err(message) => {
                self.log(&format!("could not list audio processes: {message}"));
                return;
            }
        };

        let bundle_ids: Vec<String> = processes.iter().map(|process| process.bundle_id.clone()).collect();
        let apps = apps_to_manage(settings, &bundle_ids);

        // Apps removed from settings lose their tap.
        let removed: Vec<String> = self.taps.keys().filter(|key| !apps.contains_key(*key)).cloned().collect();
        for key in removed {
            self.taps.remove(&key);
            self.log(&format!("tap off  {key} (removed from settings)"));
        }

        let default_output_id = devices::default_output().ok();
        let mut allowed_output_ids: Vec<AudioObjectID> = default_output_id.into_iter().collect();
        if let Some(id) = default_output_id {
            // A Multi-Output may report its devices instead of itself.
            allowed_output_ids.extend(devices::sub_devices(id).iter().map(|device| device.id));
        }

        for (key, app) in &apps {
            // The first device of a tap is its clock: wired before wireless.
            let device_uids = devices::wired_first(&target_outputs(&app.output, &present_uids, &default_uid), &outputs);
            let clock_device = outputs.iter().find(|device| device_uids.first() == Some(&device.uid));
            let sample_rate = clock_device.map_or(0.0, |device| devices::sample_rate(device.id));
            let app_output_gain = output_gain(settings, &device_uids, &outputs);
            let gain = app.gain() * app_output_gain;
            let needs_tap = app.needs_tap() || app_output_gain != 1.0;
            let matching: Vec<&AudioProcess> = processes.iter().filter(|process| bundle_matches_app(key, &process.bundle_id)).collect();
            let mut process_ids: Vec<AudioObjectID> = matching.iter().map(|process| process.object_id).collect();
            process_ids.sort();

            if let Some(reason) = leave_untapped_reason(&matching, &allowed_output_ids, app.follows_default_output(), app.gain() != 1.0) {
                self.at_unity_since.remove(key);
                if self.taps.remove(key).is_some() {
                    self.log(&format!("tap off  {key} ({reason}, left untouched)"));
                }
                continue;
            }

            if process_ids.is_empty() {
                self.at_unity_since.remove(key);
                if self.taps.remove(key).is_some() {
                    self.log(&format!("tap off  {key}"));
                }
                continue;
            }

            // A tap plays on the devices it was built for. If they changed (the default output moved, a device
            // was plugged in or the user picked others), start over now instead of playing on the old ones.
            if self.taps.get(key).is_some_and(|running| running.device_uids != device_uids || running.sample_rate != sample_rate) {
                self.taps.remove(key);
                self.at_unity_since.remove(key);
                self.log(&format!("tap off  {key} (output devices or sample rate changed)"));
            }

            if !needs_tap {
                self.release_tap_after_grace(key, gain);
                continue;
            }
            self.at_unity_since.remove(key);

            if can_release_silent_tap(&matching, gain, app.follows_default_output()) {
                if !self.taps.contains_key(key) {
                    continue; // nothing to hear yet
                }
                let since = *self.silent_since.entry(key.clone()).or_insert_with(Instant::now);
                if since.elapsed() >= KEEP_SILENT_TAP_FOR {
                    self.taps.remove(key);
                    self.log(&format!("tap off  {key} (silent)"));
                    continue;
                }
            } else {
                self.silent_since.remove(key);
            }

            if let Some(running) = self.taps.get(key) {
                // Helpers that quit are harmless. Only a new process needs a new tap.
                if process_ids.iter().all(|id| running.process_ids.contains(id)) {
                    running.tap.set_gain(gain);
                    running.tap.set_eq(&app.eq_gains);
                    continue;
                }
                self.taps.remove(key);
            }

            if self.retry_after.get(key).is_some_and(|when| Instant::now() < *when) {
                continue;
            }
            match start_tap(&process_ids, &device_uids, gain, &app.eq_gains) {
                Ok(tap) => {
                    self.log(&format!("tap on   {key} ({} processes, {} devices), gain {:.2}", process_ids.len(), device_uids.len(), gain));
                    self.retry_after.remove(key);
                    self.taps.insert(key.clone(), RunningTap { tap, process_ids, device_uids, sample_rate });
                }
                Err(message) => {
                    self.log(&format!("tap FAILED {key}: {message}"));
                    self.retry_after.insert(key.clone(), Instant::now() + RETRY_FAILED_TAP_AFTER);
                }
            }
        }
    }
}

pub fn run(settings_path: &Path, quit: &AtomicBool) -> Result<(), String> {
    let mut engine = Engine { taps: HashMap::new(), output_uid: None, retry_after: HashMap::new(), at_unity_since: HashMap::new(), silent_since: HashMap::new(), known_output_uids: Vec::new(), known_input_uids: Vec::new(), started_at: Instant::now() };
    let mut settings = settings::load(settings_path)?;
    let mut settings_modified: Option<SystemTime> = None;
    engine.log(&format!("running, settings: {}", settings_path.display()));
    let _ = ENGINE_THREAD.set(std::thread::current());

    let mut last_scan = Instant::now() - CHECK_EVERY;
    while !quit.load(Ordering::SeqCst) {
        let mut settings_changed = false;
        let modified = std::fs::metadata(settings_path).and_then(|meta| meta.modified()).ok();
        if modified != settings_modified {
            match settings::load(settings_path) {
                Ok(loaded) => {
                    settings = loaded;
                    engine.retry_after.clear();
                    settings_changed = true;
                    engine.log(&format!("settings loaded ({} apps)", settings.apps.len()));
                }
                // Keep the old settings: a typo must not turn into "everyone back to 100%".
                Err(message) => engine.log(&format!("keeping old settings: {message}")),
            }
            settings_modified = modified;
        }
        if settings_changed || last_scan.elapsed() >= CHECK_EVERY {
            // This thread has no run loop, so nothing else frees what Core Audio autoreleases.
            autoreleasepool(|_| {
                engine.sync(&settings);
                engine.apply_device_priority(&settings);
            });
            last_scan = Instant::now();
        }
        if settings_changed {
            std::thread::sleep(AFTER_SETTINGS_CHANGE);
        }
        std::thread::park_timeout(CHECK_EVERY);
    }

    engine.log("stopping, releasing all taps");
    Ok(()) // engine drops here, which destroys every tap
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn app_matches_itself_and_its_helpers() {
        assert!(bundle_matches_app("com.ardia.browser", "com.ardia.browser"));
        assert!(bundle_matches_app("com.ardia.browser", "com.ardia.browser.helper"));
        assert!(bundle_matches_app("com.ardia.browser", "com.ardia.browser.helper.renderer"));
    }

    #[test]
    fn app_does_not_match_a_different_app_with_a_similar_name() {
        assert!(!bundle_matches_app("com.ardia.browser", "com.ardia.browser2"));
        assert!(!bundle_matches_app("com.ardia.browser", "com.ardia"));
        assert!(!bundle_matches_app("com.ardia.browser", ""));
    }

    #[test]
    fn other_audio_apps_are_managed_at_default_settings_and_helpers_are_not_tapped_twice() {
        let mut settings = Settings::default();
        settings.apps.insert("com.ardia.browser".to_string(), AppSettings { volume: 0.5, ..AppSettings::default() });
        let processes: Vec<String> =
            ["com.ardia.browser.helper", "com.tv.player.helper", "com.tv.player", "", "com.other"].map(String::from).to_vec();
        let apps = apps_to_manage(&settings, &processes);
        let keys: Vec<&String> = apps.keys().collect();
        assert_eq!(keys, ["com.ardia.browser", "com.other", "com.tv.player"]);
        assert_eq!(apps["com.ardia.browser"].volume, 0.5);
        assert_eq!(apps["com.tv.player"], AppSettings::default());
    }

    fn process(is_capturing: bool, output_device_ids: Vec<AudioObjectID>) -> AudioProcess {
        AudioProcess { object_id: 1, pid: 1, bundle_id: "com.x".to_string(), is_playing: true, is_capturing, output_device_ids }
    }

    #[test]
    fn an_app_that_records_is_on_a_call_and_stays_untapped() {
        let on_call = process(true, vec![10]);
        assert_eq!(leave_untapped_reason(&[&on_call], &[10], true, false), Some("on a call"));
        let only_playing = process(false, vec![10]);
        assert_eq!(leave_untapped_reason(&[&only_playing], &[10], true, false), None);
    }

    #[test]
    fn an_app_on_a_call_is_tapped_when_the_user_changed_its_volume() {
        let on_call = process(true, vec![10]);
        assert_eq!(leave_untapped_reason(&[&on_call], &[10], true, true), None);
    }

    #[test]
    fn an_app_playing_to_another_device_stays_untapped() {
        let hidden_usb = process(false, vec![99]);
        assert!(leave_untapped_reason(&[&hidden_usb], &[10], true, false).is_some());
        // one helper on the default output is enough: the tap hears that one
        let helper_on_default = process(false, vec![10]);
        assert_eq!(leave_untapped_reason(&[&hidden_usb, &helper_on_default], &[10], true, false), None);
    }

    #[test]
    fn an_app_sent_to_chosen_devices_may_play_anywhere_but_is_still_left_alone_on_a_call() {
        let elsewhere = process(false, vec![99]);
        assert_eq!(leave_untapped_reason(&[&elsewhere], &[10], false, false), None);
        let on_call = process(true, vec![99]);
        assert_eq!(leave_untapped_reason(&[&on_call], &[10], false, false), Some("on a call"));
    }

    #[test]
    fn an_app_with_unknown_devices_is_tapped_as_before() {
        let not_playing_yet = process(false, vec![]);
        assert_eq!(leave_untapped_reason(&[&not_playing_yet], &[10], true, false), None);
        assert_eq!(leave_untapped_reason(&[], &[10], true, false), None);
    }

    #[test]
    fn only_a_silent_app_at_full_volume_on_the_default_output_can_lose_its_tap() {
        let playing = process(false, vec![10]);
        let silent = AudioProcess { is_playing: false, ..process(false, vec![10]) };
        assert!(can_release_silent_tap(&[&silent], 1.0, true));
        assert!(!can_release_silent_tap(&[&silent, &playing], 1.0, true));
        assert!(!can_release_silent_tap(&[&silent], 0.0, true)); // muted
        assert!(!can_release_silent_tap(&[&silent], 1.0, false)); // routed
    }

    #[test]
    fn media_remote_service_is_a_system_service_in_any_letter_case() {
        assert!(is_system_service("com.apple.MediaRemoteUIService"));
        assert!(is_system_service("com.apple.mediaremoted"));
        assert!(!is_system_service("com.apple.Music"));
        assert!(!is_system_service("com.apple.WebKit.GPU"));
    }

    #[test]
    fn a_name_of_invisible_marks_is_not_visible_text() {
        assert!(!has_visible_text("\u{200E}"));
        assert!(!has_visible_text(" \u{200B}\u{FEFF} "));
        assert!(!has_visible_text(""));
        assert!(has_visible_text("Spotify"));
        assert!(has_visible_text("\u{200E}Spotify"));
    }

    #[test]
    fn empty_app_key_matches_nothing() {
        assert!(!bundle_matches_app("", ""));
        assert!(!bundle_matches_app("", "com.ardia.browser"));
    }
}
