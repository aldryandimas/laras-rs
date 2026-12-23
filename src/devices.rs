// Audio devices: list outputs and mics, pick the default, read and set output volume.

use objc2_core_audio::*;

use crate::audio::{
    property_size, read_object_list, read_property, read_scoped_property, read_string_property, write_property,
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
        let transport: u32 = read_property(id, kAudioDevicePropertyTransportType).unwrap_or(0);
        devices.push(Device { id, name, transport });
    }
    Ok(devices)
}

pub fn output_devices() -> Result<Vec<Device>, String> {
    devices_with_streams_in(kAudioObjectPropertyScopeOutput)
}

pub fn input_devices() -> Result<Vec<Device>, String> {
    devices_with_streams_in(kAudioObjectPropertyScopeInput)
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

    #[test]
    fn only_built_in_devices_are_not_external() {
        let mac = Device { id: 1, name: "MacBook Speakers".into(), transport: kAudioDeviceTransportTypeBuiltIn };
        let cam = Device { id: 2, name: "Meeting Cam".into(), transport: kAudioDeviceTransportTypeUSB };
        assert!(!mac.is_external());
        assert!(cam.is_external());
    }
}
