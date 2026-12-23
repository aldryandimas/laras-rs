// The engine: keeps one tap per app that needs it, and nothing for apps at 100%.
// Reads settings.json (reloads when it changes) and checks running apps twice a second.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime};

use objc2_core_audio::AudioObjectID;

use crate::audio::{default_output_device_uid, describe_processes};
use crate::devices;
use crate::settings::{self, AppSettings, Settings};
use crate::tap::{start_tap, Tap};

/// How often running apps are scanned. A settings change is picked up sooner (every 100 ms).
const CHECK_EVERY: Duration = Duration::from_millis(500);
const SETTINGS_CHECK_EVERY: Duration = Duration::from_millis(100);
const RETRY_FAILED_TAP_AFTER: Duration = Duration::from_secs(5);
/// A tap at 100% stays alive this long before it is released. Building or destroying a tap
/// mutes the app for a moment (an audible click), so dragging back and forth over 97% must not do it each time.
const KEEP_TAP_AT_UNITY_FOR: Duration = Duration::from_secs(3);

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
    let mut bundle_ids: Vec<&String> = process_bundle_ids.iter().filter(|id| !id.is_empty()).collect();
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

/// Outputs with their own volume control are left alone. The rest get the software volume from settings.
fn output_gain(settings: &Settings, output_uid: &Option<String>) -> f32 {
    let has_hardware_volume = devices::default_output().is_ok_and(|id| devices::volume(id).is_some());
    match output_uid {
        Some(uid) if !has_hardware_volume => settings.software_output_gain(uid),
        _ => 1.0,
    }
}

struct RunningTap {
    tap: Tap,
    process_ids: Vec<AudioObjectID>,
}

struct Engine {
    taps: HashMap<String, RunningTap>,
    output_uid: Option<String>,
    retry_after: HashMap<String, Instant>,
    at_unity_since: HashMap<String, Instant>,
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
        let since = *self.at_unity_since.entry(key.to_string()).or_insert_with(Instant::now);
        if since.elapsed() >= KEEP_TAP_AT_UNITY_FOR {
            self.taps.remove(key);
            self.at_unity_since.remove(key);
            self.log(&format!("tap off  {key}"));
        }
    }

    fn sync(&mut self, settings: &Settings) {
        // Taps are bound to the output device they were created on. If it changed, start over.
        let output_uid = default_output_device_uid().ok();
        if output_uid != self.output_uid {
            if !self.taps.is_empty() {
                self.log("output device changed, rebuilding taps");
            }
            self.taps.clear();
            self.output_uid = output_uid;
        }

        let processes = match describe_processes() {
            Ok(processes) => processes,
            Err(message) => {
                self.log(&format!("could not list audio processes: {message}"));
                return;
            }
        };

        let bundle_ids: Vec<String> = processes.iter().map(|process| process.bundle_id.clone()).collect();
        let apps = apps_to_manage(settings, &bundle_ids);
        let output_gain = output_gain(settings, &self.output_uid);

        // Apps removed from settings lose their tap.
        let removed: Vec<String> = self.taps.keys().filter(|key| !apps.contains_key(*key)).cloned().collect();
        for key in removed {
            self.taps.remove(&key);
            self.log(&format!("tap off  {key} (removed from settings)"));
        }

        for (key, app) in &apps {
            let gain = app.gain() * output_gain;
            let needs_tap = app.needs_tap() || output_gain != 1.0;
            let mut process_ids: Vec<AudioObjectID> = processes
                .iter()
                .filter(|process| bundle_matches_app(key, &process.bundle_id))
                .map(|process| process.object_id)
                .collect();
            process_ids.sort();

            if process_ids.is_empty() {
                self.at_unity_since.remove(key);
                if self.taps.remove(key).is_some() {
                    self.log(&format!("tap off  {key}"));
                }
                continue;
            }

            if !needs_tap {
                self.release_tap_after_grace(key, gain);
                continue;
            }
            self.at_unity_since.remove(key);

            if let Some(running) = self.taps.get(key) {
                // Helpers that quit are harmless. Only a new process needs a new tap.
                if process_ids.iter().all(|id| running.process_ids.contains(id)) {
                    running.tap.set_gain(gain);
                    continue;
                }
                self.taps.remove(key);
            }

            if self.retry_after.get(key).is_some_and(|when| Instant::now() < *when) {
                continue;
            }
            match start_tap(&process_ids, gain) {
                Ok(tap) => {
                    self.log(&format!("tap on   {key} ({} processes), gain {:.2}", process_ids.len(), gain));
                    self.retry_after.remove(key);
                    self.taps.insert(key.clone(), RunningTap { tap, process_ids });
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
    let mut engine = Engine { taps: HashMap::new(), output_uid: None, retry_after: HashMap::new(), at_unity_since: HashMap::new(), started_at: Instant::now() };
    let mut settings = settings::load(settings_path)?;
    let mut settings_modified: Option<SystemTime> = None;
    engine.log(&format!("running, settings: {}", settings_path.display()));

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
            engine.sync(&settings);
            last_scan = Instant::now();
        }
        std::thread::sleep(SETTINGS_CHECK_EVERY);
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
        settings.apps.insert("com.ardia.browser".to_string(), AppSettings { volume: 0.5, muted: false, boost: 1 });
        let processes: Vec<String> =
            ["com.ardia.browser.helper", "com.tv.player.helper", "com.tv.player", "", "com.other"].map(String::from).to_vec();
        let apps = apps_to_manage(&settings, &processes);
        let keys: Vec<&String> = apps.keys().collect();
        assert_eq!(keys, ["com.ardia.browser", "com.other", "com.tv.player"]);
        assert_eq!(apps["com.ardia.browser"].volume, 0.5);
        assert_eq!(apps["com.tv.player"], AppSettings::default());
    }

    #[test]
    fn empty_app_key_matches_nothing() {
        assert!(!bundle_matches_app("", ""));
        assert!(!bundle_matches_app("", "com.ardia.browser"));
    }
}
