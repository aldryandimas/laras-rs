// Audio devices: list outputs and mics, pick the default, read and set output volume.

use objc2_core_audio::*;

use crate::audio::{
    property_size, read_object_list, read_property, read_scoped_property, read_string_list_property, read_string_property,
    write_property,
};

/// Main volume of a device. Not exported by the bindings (it lives in a deprecated header).
const VIRTUAL_MAIN_VOLUME: u32 = 0x766d7663; // 'vmvc'

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum DeviceKind {
    Mac,
    Tv,
    Speaker,
}

#[derive(Clone, Debug)]
pub struct Device {
    pub id: AudioObjectID,
    pub uid: String,
    pub name: String,
    pub transport: u32,
}

impl Device {
    pub fn kind(&self) -> DeviceKind {
        kind_for_transport(self.transport)
    }

    /// Plugged-in or wireless gear. The output list and mic picker only show up when one exists.
    pub fn is_external(&self) -> bool {
        self.transport != kAudioDeviceTransportTypeBuiltIn
    }
}

pub fn kind_for_transport(transport: u32) -> DeviceKind {
    if transport == kAudioDeviceTransportTypeBuiltIn {
        DeviceKind::Mac
    } else if transport == kAudioDeviceTransportTypeHDMI || transport == kAudioDeviceTransportTypeDisplayPort {
        DeviceKind::Tv
    } else {
        DeviceKind::Speaker
    }
}

pub fn is_bluetooth(transport: u32) -> bool {
    transport == kAudioDeviceTransportTypeBluetooth || transport == kAudioDeviceTransportTypeBluetoothLE
}

/// Bluetooth and AirPlay run late and drift, so they must not be the clock of a multi-device tap.
pub fn is_wireless(transport: u32) -> bool {
    is_bluetooth(transport)
        || transport == kAudioDeviceTransportTypeAirPlay
}

/// Puts wired devices before wireless ones, otherwise keeps the order. The first device of a tap is its clock.
pub fn wired_first(uids: &[String], known_devices: &[Device]) -> Vec<String> {
    let mut wired = Vec::new();
    let mut wireless = Vec::new();
    for uid in uids {
        let transport = known_devices.iter().find(|device| &device.uid == uid).map_or(0, |device| device.transport);
        if is_wireless(transport) {
            wireless.push(uid.clone());
        } else {
            wired.push(uid.clone());
        }
    }
    wired.extend(wireless);
    wired
}

/// Puts Bluetooth devices before the others, otherwise keeps the order. This is the order the output list shows.
pub fn bluetooth_first(uids: &[String], known_devices: &[Device]) -> Vec<String> {
    let mut ordered = uids.to_vec();
    ordered.sort_by_key(|uid| !known_devices.iter().any(|device| &device.uid == uid && is_bluetooth(device.transport)));
    ordered
}

fn system_object() -> AudioObjectID {
    kAudioObjectSystemObject as AudioObjectID
}

fn devices_with_streams_in(scope: u32) -> Result<Vec<Device>, String> {
    let mut devices = Vec::new();
    for id in read_object_list(system_object(), kAudioHardwarePropertyDevices)? {
        if property_size(id, kAudioDevicePropertyStreams, scope) == 0 {
            continue; // no streams in this direction
        }
        let name = read_string_property(id, kAudioObjectPropertyName).unwrap_or_default();
        if name.starts_with("Laras") {
            continue; // our own aggregate devices
        }
        let uid = read_string_property(id, kAudioDevicePropertyDeviceUID).unwrap_or_default();
        let transport: u32 = read_property(id, kAudioDevicePropertyTransportType).unwrap_or(0);
        devices.push(Device { id, uid, name, transport });
    }
    Ok(devices)
}

pub fn output_devices() -> Result<Vec<Device>, String> {
    devices_with_streams_in(kAudioObjectPropertyScopeOutput)
}

pub fn input_devices() -> Result<Vec<Device>, String> {
    devices_with_streams_in(kAudioObjectPropertyScopeInput)
}

/// The devices inside a Multi-Output (aggregate) device. Empty for any other device.
pub fn sub_devices(aggregate_id: AudioObjectID) -> Vec<Device> {
    if property_size(aggregate_id, kAudioAggregateDevicePropertyFullSubDeviceList, kAudioObjectPropertyScopeGlobal) == 0 {
        return Vec::new();
    }
    let uids = read_string_list_property(aggregate_id, kAudioAggregateDevicePropertyFullSubDeviceList).unwrap_or_default();
    let outputs = output_devices().unwrap_or_default();
    // Keep the order of the aggregate, not of the system device list.
    let mut sub_devices = Vec::new();
    for uid in uids {
        if let Some(device) = outputs.iter().find(|device| device.uid == uid) {
            sub_devices.push(device.clone());
        }
    }
    sub_devices
}

pub fn default_output() -> Result<AudioObjectID, String> {
    read_property(system_object(), kAudioHardwarePropertyDefaultOutputDevice)
}

pub fn default_input() -> Result<AudioObjectID, String> {
    read_property(system_object(), kAudioHardwarePropertyDefaultInputDevice)
}

pub fn set_default_output(id: AudioObjectID) -> Result<(), String> {
    write_property(system_object(), kAudioHardwarePropertyDefaultOutputDevice, kAudioObjectPropertyScopeGlobal, id)
}

pub fn set_default_input(id: AudioObjectID) -> Result<(), String> {
    write_property(system_object(), kAudioHardwarePropertyDefaultInputDevice, kAudioObjectPropertyScopeGlobal, id)
}

/// Changes under a running tap, e.g. a Bluetooth headset drops to 16 kHz when its mic opens.
pub fn sample_rate(id: AudioObjectID) -> f64 {
    read_property(id, kAudioDevicePropertyNominalSampleRate).unwrap_or(0.0)
}

/// 0.0 to 1.0, or None when the device has no volume control (some HDMI screens).
pub fn volume(id: AudioObjectID) -> Option<f32> {
    read_scoped_property::<f32>(id, VIRTUAL_MAIN_VOLUME, kAudioObjectPropertyScopeOutput).ok()
}

pub fn set_volume(id: AudioObjectID, volume: f32) -> Result<(), String> {
    write_property(id, VIRTUAL_MAIN_VOLUME, kAudioObjectPropertyScopeOutput, volume.clamp(0.0, 1.0))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transport_decides_the_icon() {
        assert_eq!(kind_for_transport(kAudioDeviceTransportTypeBuiltIn), DeviceKind::Mac);
        assert_eq!(kind_for_transport(kAudioDeviceTransportTypeHDMI), DeviceKind::Tv);
        assert_eq!(kind_for_transport(kAudioDeviceTransportTypeDisplayPort), DeviceKind::Tv);
        assert_eq!(kind_for_transport(kAudioDeviceTransportTypeUSB), DeviceKind::Speaker);
        assert_eq!(kind_for_transport(kAudioDeviceTransportTypeBluetooth), DeviceKind::Speaker);
    }

    fn device(uid: &str, transport: u32) -> Device {
        Device { id: 1, uid: uid.to_string(), name: uid.to_string(), transport }
    }

    #[test]
    fn wired_devices_go_before_wireless_ones_and_keep_their_order() {
        let known = [
            device("pods", kAudioDeviceTransportTypeBluetooth),
            device("tv", kAudioDeviceTransportTypeHDMI),
            device("cam", kAudioDeviceTransportTypeUSB),
            device("speaker", kAudioDeviceTransportTypeAirPlay),
        ];
        let uids: Vec<String> = ["pods", "tv", "speaker", "cam"].map(String::from).to_vec();
        assert_eq!(wired_first(&uids, &known), ["tv", "cam", "pods", "speaker"]);
    }

    #[test]
    fn bluetooth_devices_go_first_and_keep_their_order() {
        let known = [
            device("mac", kAudioDeviceTransportTypeBuiltIn),
            device("buds", kAudioDeviceTransportTypeBluetooth),
            device("speaker", kAudioDeviceTransportTypeBluetoothLE),
        ];
        let uids: Vec<String> = ["mac", "buds", "gone", "speaker"].map(String::from).to_vec();
        assert_eq!(bluetooth_first(&uids, &known), ["buds", "speaker", "mac", "gone"]);
    }

    #[test]
    fn a_device_we_do_not_know_counts_as_wired() {
        let uids: Vec<String> = ["gone".to_string()].to_vec();
        assert_eq!(wired_first(&uids, &[]), ["gone"]);
    }

    #[test]
    fn only_built_in_devices_are_not_external() {
        let mac = Device { id: 1, uid: String::new(), name: "MacBook Speakers".into(), transport: kAudioDeviceTransportTypeBuiltIn };
        let cam = Device { id: 2, uid: String::new(), name: "Meeting Cam".into(), transport: kAudioDeviceTransportTypeUSB };
        assert!(!mac.is_external());
        assert!(cam.is_external());
    }
}
