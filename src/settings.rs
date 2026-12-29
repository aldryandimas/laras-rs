// settings.json: per-app volume, mute and boost. Apps not listed here are never tapped.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::eq::{self, BAND_COUNT};

/// Volume within this distance of 100% counts as 100%, so the tap can be released.
const SNAP_TO_UNITY: f32 = 0.03;

/// Where the sound of one app goes. Devices are UIDs.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
#[serde(rename_all = "snake_case")]
pub enum OutputRouting {
    /// Follows the default output, like every app does without Laras.
    #[default]
    SystemDefault,
    Single(String),
    /// The same sound on every device in the list. The first one is the clock.
    Multi(Vec<String>),
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct AppSettings {
    pub volume: f32, // 0.0 to 1.0
    pub muted: bool,
    pub boost: u8, // 1 or 2
    /// Gain in dB for the 10 EQ bands, -12 to +12. All zeros is flat.
    pub eq_gains: [f32; BAND_COUNT],
    pub output: OutputRouting,
}

impl Default for AppSettings {
    fn default() -> Self {
        AppSettings { volume: 1.0, muted: false, boost: 1, eq_gains: [0.0; BAND_COUNT], output: OutputRouting::SystemDefault }
    }
}

impl AppSettings {
    /// What the audio gets multiplied by.
    pub fn gain(&self) -> f32 {
        if self.muted {
            return 0.0;
        }
        self.volume * self.boost as f32
    }

    /// A tap is only needed while something changes the app's sound, or sends it somewhere else.
    pub fn needs_tap(&self) -> bool {
        self.muted || self.volume != 1.0 || self.boost != 1 || !eq::is_flat(&self.eq_gains) || self.output != OutputRouting::SystemDefault
    }

    pub fn follows_default_output(&self) -> bool {
        self.output == OutputRouting::SystemDefault
    }

    /// Stores the bands, keeping each one inside what the EQ supports.
    pub fn set_eq_gains(&mut self, gains_db: [f32; BAND_COUNT]) {
        self.eq_gains = gains_db.map(eq::clamp_gain);
    }

    pub fn set_volume(&mut self, volume: f32) {
        let clamped = volume.clamp(0.0, 1.0);
        self.volume = if (1.0 - clamped) < SNAP_TO_UNITY { 1.0 } else { clamped };
    }

    pub fn set_boost(&mut self, boost: u8) -> Result<(), String> {
        if boost != 1 && boost != 2 {
            return Err("boost must be 1 or 2".to_string());
        }
        self.boost = boost;
        Ok(())
    }
}

#[derive(Serialize, Deserialize, Default, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct Settings {
    pub apps: BTreeMap<String, AppSettings>,
    /// Slider position (0.0 to 1.0) of outputs without a volume control, by device UID. Missing means 100%.
    pub software_output_volume: BTreeMap<String, f32>,
    /// Device UIDs, most wanted first. Choosing a device in Laras moves it to the top.
    pub output_priority: Vec<String>,
    pub input_priority: Vec<String>,
    /// Outputs (device UIDs) that are muted with F10. Only for outputs that use the software volume.
    pub muted_outputs: Vec<String>,
    /// F11/F12 change the software volume of outputs that have no volume control of their own.
    pub media_keys: bool,
}

/// The devices an app plays on right now: the ones it chose that are plugged in.
/// An app that follows the default, or whose devices are all unplugged, plays on the default output.
pub fn target_outputs(routing: &OutputRouting, present: &[String], default_uid: &str) -> Vec<String> {
    let chosen: Vec<String> = match routing {
        OutputRouting::SystemDefault => Vec::new(),
        OutputRouting::Single(uid) => vec![uid.clone()],
        OutputRouting::Multi(uids) => uids.clone(),
    };
    let plugged_in: Vec<String> = chosen.into_iter().filter(|uid| present.contains(uid)).collect();
    if plugged_in.is_empty() {
        return vec![default_uid.to_string()];
    }
    plugged_in
}

/// (chosen, plugged in) devices of a routing, to tell the user when a chosen device is missing.
/// (0, 0) for an app that follows the default output.
pub fn chosen_device_counts(routing: &OutputRouting, present: &[String]) -> (usize, usize) {
    let chosen: Vec<&String> = match routing {
        OutputRouting::SystemDefault => Vec::new(),
        OutputRouting::Single(uid) => vec![uid],
        OutputRouting::Multi(uids) => uids.iter().collect(),
    };
    let plugged_in = chosen.iter().filter(|uid| present.contains(**uid)).count();
    (chosen.len(), plugged_in)
}

/// The Single choice that comes out of the current one: the first device of a Multi list, or the default.
pub fn switch_to_single(routing: &OutputRouting) -> OutputRouting {
    match routing {
        OutputRouting::Multi(uids) => match uids.first() {
            Some(first) => OutputRouting::Single(first.clone()),
            None => OutputRouting::SystemDefault,
        },
        other => other.clone(),
    }
}

/// The Multi choice that comes out of the current one. The app keeps playing where it played:
/// on its single device, or on the default output when it followed the default.
pub fn switch_to_multi(routing: &OutputRouting, default_uid: &str) -> OutputRouting {
    match routing {
        OutputRouting::SystemDefault => OutputRouting::Multi(vec![default_uid.to_string()]),
        OutputRouting::Single(uid) => OutputRouting::Multi(vec![uid.clone()]),
        multi => multi.clone(),
    }
}

/// Ticks or unticks a device in a Multi list. Keeps the order, and never lists a device twice.
pub fn toggle_in_multi(uids: &mut Vec<String>, uid: &str) {
    if uids.iter().any(|known| known == uid) {
        uids.retain(|known| known != uid);
    } else {
        uids.push(uid.to_string());
    }
}

/// Puts `uid` at the top of a priority list.
pub fn move_to_front(priority: &mut Vec<String>, uid: &str) {
    priority.retain(|known| known != uid);
    priority.insert(0, uid.to_string());
}

/// The priority list with every plugged-in device in it, so each one can be moved.
pub fn complete_priority(priority: &[String], present: &[String]) -> Vec<String> {
    let mut complete = priority.to_vec();
    for uid in present {
        if !complete.contains(uid) {
            complete.push(uid.clone());
        }
    }
    complete
}

/// Swaps a device with the nearest plugged-in device above (or below) it.
/// Devices that are unplugged keep their places, so a TV that is away keeps its rank.
pub fn move_among_present(priority: &mut [String], present: &[String], uid: &str, up: bool) {
    let Some(position) = priority.iter().position(|known| known == uid) else {
        return;
    };
    let mut neighbor = position;
    loop {
        if up {
            if neighbor == 0 {
                return;
            }
            neighbor -= 1;
        } else {
            neighbor += 1;
            if neighbor >= priority.len() {
                return;
            }
        }
        if present.contains(&priority[neighbor]) {
            priority.swap(position, neighbor);
            return;
        }
    }
}

/// The most wanted device that is plugged in right now.
pub fn top_priority<'a>(priority: &[String], present: &'a [String]) -> Option<&'a String> {
    for uid in priority {
        if let Some(found) = present.iter().find(|candidate| *candidate == uid) {
            return Some(found);
        }
    }
    None
}

/// The output to switch to: a connected Bluetooth device wins over the priority list.
/// The list still decides between two Bluetooth devices, and for everything else.
pub fn top_output<'a>(priority: &[String], bluetooth: &'a [String], present: &'a [String]) -> Option<&'a String> {
    top_priority(priority, bluetooth).or_else(|| bluetooth.first()).or_else(|| top_priority(priority, present))
}

impl Settings {
    /// Every app goes back to following the default output (undoes all Out button pins).
    pub fn follow_default_output_everywhere(&mut self) {
        for app in self.apps.values_mut() {
            app.output = OutputRouting::SystemDefault;
        }
    }

    /// What every app is multiplied by on this output. Square law, like FineTune: slider 50% is gain 0.25.
    pub fn software_output_gain(&self, device_uid: &str) -> f32 {
        let slider = self.software_output_slider(device_uid);
        slider * slider
    }

    pub fn is_output_muted(&self, device_uid: &str) -> bool {
        self.muted_outputs.iter().any(|muted| muted == device_uid)
    }

    /// Where the slider of an output without a volume control stands. A muted output reads 0.
    pub fn software_output_slider(&self, device_uid: &str) -> f32 {
        if self.is_output_muted(device_uid) {
            return 0.0;
        }
        self.software_output_volume.get(device_uid).copied().unwrap_or(1.0).clamp(0.0, 1.0)
    }

    /// Sets the slider and unmutes: moving the volume means you want to hear it, like on macOS.
    pub fn set_software_output_slider(&mut self, device_uid: &str, slider: f32) {
        self.software_output_volume.insert(device_uid.to_string(), slider);
        self.muted_outputs.retain(|muted| muted != device_uid);
    }

    pub fn toggle_output_mute(&mut self, device_uid: &str) {
        if self.is_output_muted(device_uid) {
            self.muted_outputs.retain(|muted| muted != device_uid);
        } else {
            self.muted_outputs.push(device_uid.to_string());
        }
    }
}

pub fn default_path() -> Result<PathBuf, String> {
    let home = std::env::var("HOME").map_err(|_| "HOME is not set".to_string())?;
    Ok(PathBuf::from(home).join("Library/Application Support/Laras-rs/settings.json"))
}

/// A missing file means no settings yet. A file that does not parse is an error,
/// so the engine keeps what it had instead of treating a typo as "reset everything".
pub fn load(path: &Path) -> Result<Settings, String> {
    if !path.exists() {
        return Ok(Settings::default());
    }
    let text = fs::read_to_string(path).map_err(|e| format!("reading {}: {e}", path.display()))?;
    serde_json::from_str(&text).map_err(|e| format!("{} is not valid: {e}", path.display()))
}

/// Writes to a temp file first, then renames, so the engine never reads half a file.
pub fn save(path: &Path, settings: &Settings) -> Result<(), String> {
    if let Some(folder) = path.parent() {
        fs::create_dir_all(folder).map_err(|e| format!("creating {}: {e}", folder.display()))?;
    }
    let text = serde_json::to_string_pretty(settings).map_err(|e| e.to_string())?;
    let temp_path = path.with_extension("json.tmp");
    fs::write(&temp_path, text).map_err(|e| format!("writing {}: {e}", temp_path.display()))?;
    fs::rename(&temp_path, path).map_err(|e| format!("renaming settings file: {e}"))?;
    crate::engine::wake();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn app(volume: f32, muted: bool, boost: u8) -> AppSettings {
        AppSettings { volume, muted, boost, ..AppSettings::default() }
    }

    #[test]
    fn untouched_app_needs_no_tap() {
        assert!(!AppSettings::default().needs_tap());
    }

    #[test]
    fn a_non_flat_eq_needs_a_tap_and_a_flat_one_does_not() {
        let mut settings = AppSettings::default();
        let mut bands = [0.0; BAND_COUNT];
        bands[2] = 3.0;
        settings.set_eq_gains(bands);
        assert!(settings.needs_tap());
        settings.set_eq_gains([0.0; BAND_COUNT]);
        assert!(!settings.needs_tap());
    }

    #[test]
    fn eq_gains_are_clamped_when_stored() {
        let mut settings = AppSettings::default();
        settings.set_eq_gains([30.0, -30.0, f32::NAN, 5.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0]);
        assert_eq!(settings.eq_gains[..4], [12.0, -12.0, 0.0, 5.0]);
    }

    #[test]
    fn lower_volume_mute_or_boost_need_a_tap() {
        assert!(app(0.5, false, 1).needs_tap());
        assert!(app(1.0, true, 1).needs_tap());
        assert!(app(1.0, false, 2).needs_tap());
    }

    #[test]
    fn gain_is_volume_times_boost_and_zero_when_muted() {
        assert_eq!(app(0.5, false, 1).gain(), 0.5);
        assert_eq!(app(0.5, false, 2).gain(), 1.0);
        assert_eq!(app(0.5, true, 2).gain(), 0.0);
    }

    #[test]
    fn volume_near_100_percent_snaps_to_100_percent() {
        let mut settings = AppSettings::default();
        settings.set_volume(0.98);
        assert_eq!(settings.volume, 1.0);
        assert!(!settings.needs_tap());
        settings.set_volume(0.9);
        assert_eq!(settings.volume, 0.9);
    }

    #[test]
    fn software_output_volume_follows_a_square_law_and_defaults_to_full() {
        let mut settings = Settings::default();
        assert_eq!(settings.software_output_gain("tv"), 1.0);
        settings.software_output_volume.insert("tv".to_string(), 0.5);
        assert_eq!(settings.software_output_gain("tv"), 0.25);
        assert_eq!(settings.software_output_gain("other"), 1.0);
    }

    #[test]
    fn choosing_a_device_moves_it_to_the_top_once() {
        let mut priority = vec!["mac".to_string(), "cam".to_string()];
        move_to_front(&mut priority, "cam");
        assert_eq!(priority, ["cam", "mac"]);
        move_to_front(&mut priority, "tv");
        assert_eq!(priority, ["tv", "cam", "mac"]);
    }

    #[test]
    fn top_priority_skips_devices_that_are_not_plugged_in() {
        let priority: Vec<String> = ["cam", "tv", "mac"].map(String::from).to_vec();
        let present: Vec<String> = ["mac", "tv"].map(String::from).to_vec();
        assert_eq!(top_priority(&priority, &present).map(String::as_str), Some("tv"));
        assert_eq!(top_priority(&priority, &[]), None);
        assert_eq!(top_priority(&[], &present), None);
    }

    #[test]
    fn choosing_the_main_output_unpins_every_app() {
        let mut settings = Settings::default();
        settings.apps.insert("com.a".to_string(), AppSettings { output: OutputRouting::Single("mac".to_string()), ..AppSettings::default() });
        settings.apps.insert("com.b".to_string(), AppSettings { output: OutputRouting::Multi(vec!["mac".to_string(), "tv".to_string()]), ..AppSettings::default() });
        settings.follow_default_output_everywhere();
        assert!(settings.apps.values().all(|app| app.output == OutputRouting::SystemDefault));
    }

    fn uids(names: &[&str]) -> Vec<String> {
        names.iter().map(|name| name.to_string()).collect()
    }

    #[test]
    fn a_connected_bluetooth_output_wins_over_the_priority_list() {
        let priority = uids(&["mac", "buds", "speaker"]);
        let present = uids(&["mac", "speaker", "buds", "new"]);
        assert_eq!(top_output(&priority, &uids(&["speaker", "buds"]), &present).map(String::as_str), Some("buds"));
        assert_eq!(top_output(&priority, &uids(&["new"]), &present).map(String::as_str), Some("new"));
        assert_eq!(top_output(&priority, &[], &present).map(String::as_str), Some("mac"));
    }

    #[test]
    fn a_muted_output_is_silent_and_remembers_its_volume() {
        let mut settings = Settings::default();
        settings.set_software_output_slider("tv", 0.5);
        settings.toggle_output_mute("tv");
        assert_eq!(settings.software_output_gain("tv"), 0.0);
        assert_eq!(settings.software_output_slider("tv"), 0.0);
        assert_eq!(settings.software_output_gain("other"), 1.0);
        settings.toggle_output_mute("tv");
        assert_eq!(settings.software_output_slider("tv"), 0.5);
    }

    #[test]
    fn moving_the_volume_unmutes_the_output() {
        let mut settings = Settings::default();
        settings.toggle_output_mute("tv");
        settings.set_software_output_slider("tv", 0.25);
        assert!(!settings.is_output_muted("tv"));
        assert_eq!(settings.software_output_slider("tv"), 0.25);
    }

    #[test]
    fn plugged_in_devices_missing_from_the_list_are_added_at_the_end() {
        assert_eq!(complete_priority(&uids(&["tv", "cam"]), &uids(&["mac", "cam"])), uids(&["tv", "cam", "mac"]));
    }

    #[test]
    fn moving_a_device_skips_unplugged_ones_and_keeps_their_rank() {
        let present = uids(&["mac", "cam"]);
        let mut priority = uids(&["tv", "mac", "cam"]);
        move_among_present(&mut priority, &present, "cam", true);
        assert_eq!(priority, uids(&["tv", "cam", "mac"]));

        // the TV is unplugged: moving the Mac up must not jump over it
        let mut priority = uids(&["tv", "cam", "mac"]);
        move_among_present(&mut priority, &present, "mac", true);
        assert_eq!(priority, uids(&["tv", "mac", "cam"]));
        move_among_present(&mut priority, &present, "cam", false); // already last
        assert_eq!(priority, uids(&["tv", "mac", "cam"]));
        move_among_present(&mut priority, &present, "mac", false);
        assert_eq!(priority, uids(&["tv", "cam", "mac"]));
    }

    #[test]
    fn moving_the_first_device_up_or_an_unknown_one_changes_nothing() {
        let present = uids(&["mac", "cam"]);
        let mut priority = uids(&["mac", "cam"]);
        move_among_present(&mut priority, &present, "mac", true);
        move_among_present(&mut priority, &present, "nope", true);
        assert_eq!(priority, uids(&["mac", "cam"]));
    }

    #[test]
    fn old_settings_files_without_output_volume_still_load() {
        let settings: Settings = serde_json::from_str(r#"{"apps":{}}"#).unwrap();
        assert!(settings.software_output_volume.is_empty());
    }

    #[test]
    fn volume_is_clamped_and_boost_is_limited_to_two() {
        let mut settings = AppSettings::default();
        settings.set_volume(-1.0);
        assert_eq!(settings.volume, 0.0);
        settings.set_volume(5.0);
        assert_eq!(settings.volume, 1.0);
        assert!(settings.set_boost(2).is_ok());
        assert!(settings.set_boost(3).is_err());
        assert_eq!(settings.boost, 2);
    }

    #[test]
    fn settings_survive_a_save_and_load() {
        let path = std::env::temp_dir().join(format!("laras-test-{}/settings.json", std::process::id()));
        let mut settings = Settings::default();
        settings.apps.insert("com.ardia.browser".to_string(), app(0.4, true, 2));
        save(&path, &settings).unwrap();
        assert_eq!(load(&path).unwrap(), settings);
        fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn missing_file_is_empty_settings_but_a_broken_file_is_an_error() {
        let folder = std::env::temp_dir().join(format!("laras-test-broken-{}", std::process::id()));
        fs::create_dir_all(&folder).unwrap();
        assert_eq!(load(&folder.join("nope.json")).unwrap(), Settings::default());
        let broken = folder.join("broken.json");
        fs::write(&broken, "{ not json").unwrap();
        assert!(load(&broken).is_err());
        fs::remove_dir_all(&folder).unwrap();
    }

    #[test]
    fn an_app_sent_to_a_device_needs_a_tap_even_at_100_percent() {
        let mut settings = AppSettings::default();
        assert!(!settings.needs_tap());
        settings.output = OutputRouting::Single("tv".to_string());
        assert!(settings.needs_tap());
        settings.output = OutputRouting::Multi(uids(&["tv", "pods"]));
        assert!(settings.needs_tap());
    }

    #[test]
    fn chosen_device_counts_tell_how_many_are_missing() {
        let present = uids(&["tv", "pods"]);
        assert_eq!(chosen_device_counts(&OutputRouting::SystemDefault, &present), (0, 0));
        assert_eq!(chosen_device_counts(&OutputRouting::Single("tv".to_string()), &present), (1, 1));
        assert_eq!(chosen_device_counts(&OutputRouting::Single("gone".to_string()), &present), (1, 0));
        assert_eq!(chosen_device_counts(&OutputRouting::Multi(uids(&["tv", "gone"])), &present), (2, 1));
    }

    #[test]
    fn target_outputs_are_the_chosen_devices_that_are_plugged_in() {
        let present = uids(&["speakers", "tv", "pods"]);
        assert_eq!(target_outputs(&OutputRouting::SystemDefault, &present, "speakers"), uids(&["speakers"]));
        assert_eq!(target_outputs(&OutputRouting::Single("tv".to_string()), &present, "speakers"), uids(&["tv"]));
        let multi = OutputRouting::Multi(uids(&["pods", "gone", "tv"]));
        assert_eq!(target_outputs(&multi, &present, "speakers"), uids(&["pods", "tv"]));
    }

    #[test]
    fn an_app_whose_devices_are_all_unplugged_falls_back_to_the_default_output() {
        let present = uids(&["speakers"]);
        assert_eq!(target_outputs(&OutputRouting::Single("tv".to_string()), &present, "speakers"), uids(&["speakers"]));
        assert_eq!(target_outputs(&OutputRouting::Multi(Vec::new()), &present, "speakers"), uids(&["speakers"]));
    }

    #[test]
    fn toggling_a_device_in_a_multi_list_adds_it_once_and_removes_it() {
        let mut list = uids(&["tv"]);
        toggle_in_multi(&mut list, "pods");
        assert_eq!(list, uids(&["tv", "pods"]));
        toggle_in_multi(&mut list, "tv");
        assert_eq!(list, uids(&["pods"]));
    }

    #[test]
    fn routing_survives_a_save_and_old_settings_without_it_still_load() {
        let multi = OutputRouting::Multi(uids(&["tv", "pods"]));
        let text = serde_json::to_string(&multi).unwrap();
        assert_eq!(serde_json::from_str::<OutputRouting>(&text).unwrap(), multi);

        let old_file = r#"{"apps": {"com.ardia.browser": {"volume": 0.5}}}"#;
        let settings: Settings = serde_json::from_str(old_file).unwrap();
        assert_eq!(settings.apps["com.ardia.browser"].output, OutputRouting::SystemDefault);
    }

    #[test]
    fn switching_to_multi_keeps_playing_where_the_app_played() {
        assert_eq!(switch_to_multi(&OutputRouting::SystemDefault, "speakers"), OutputRouting::Multi(uids(&["speakers"])));
        assert_eq!(switch_to_multi(&OutputRouting::Single("tv".to_string()), "speakers"), OutputRouting::Multi(uids(&["tv"])));
        let multi = OutputRouting::Multi(uids(&["tv", "pods"]));
        assert_eq!(switch_to_multi(&multi, "speakers"), multi);
    }

    #[test]
    fn switching_to_single_keeps_the_first_device_or_falls_back_to_the_default() {
        assert_eq!(switch_to_single(&OutputRouting::Multi(uids(&["tv", "pods"]))), OutputRouting::Single("tv".to_string()));
        assert_eq!(switch_to_single(&OutputRouting::Multi(Vec::new())), OutputRouting::SystemDefault);
        assert_eq!(switch_to_single(&OutputRouting::SystemDefault), OutputRouting::SystemDefault);
        assert_eq!(switch_to_single(&OutputRouting::Single("tv".to_string())), OutputRouting::Single("tv".to_string()));
    }
}
