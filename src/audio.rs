// Reading Core Audio properties: processes, default output device.

use std::ffi::c_void;
use std::ptr::NonNull;

use objc2::rc::Retained;
use objc2_core_audio::*;
use objc2_core_foundation::{CFRetained, CFString};
use objc2_foundation::{NSArray, NSString};

fn property_address(selector: u32) -> AudioObjectPropertyAddress {
    scoped_address(selector, kAudioObjectPropertyScopeGlobal)
}

pub fn scoped_address(selector: u32, scope: u32) -> AudioObjectPropertyAddress {
    AudioObjectPropertyAddress { mSelector: selector, mScope: scope, mElement: kAudioObjectPropertyElementMain }
}

/// Reads a fixed-size property that lives in the input or output scope (e.g. volume).
pub fn read_scoped_property<T: Copy + Default>(object: AudioObjectID, selector: u32, scope: u32) -> Result<T, String> {
    let mut address = scoped_address(selector, scope);
    let mut value = T::default();
    let mut size = std::mem::size_of::<T>() as u32;
    let status = unsafe {
        AudioObjectGetPropertyData(object, NonNull::from(&mut address), 0, std::ptr::null(), NonNull::from(&mut size), NonNull::from(&mut value).cast())
    };
    if status != 0 {
        return Err(format!("reading property {selector:#x} failed: OSStatus {status}"));
    }
    Ok(value)
}

/// Writes a fixed-size property (default device, volume).
pub fn write_property<T: Copy>(object: AudioObjectID, selector: u32, scope: u32, value: T) -> Result<(), String> {
    let mut address = scoped_address(selector, scope);
    let status = unsafe {
        AudioObjectSetPropertyData(
            object,
            NonNull::from(&mut address),
            0,
            std::ptr::null(),
            std::mem::size_of::<T>() as u32,
            NonNull::from(&value).cast(),
        )
    };
    if status != 0 {
        return Err(format!("writing property {selector:#x} failed: OSStatus {status}"));
    }
    Ok(())
}

/// Size in bytes of a property, 0 if the object does not have it.
pub fn property_size(object: AudioObjectID, selector: u32, scope: u32) -> u32 {
    let mut address = scoped_address(selector, scope);
    let mut size: u32 = 0;
    let status = unsafe {
        AudioObjectGetPropertyDataSize(object, NonNull::from(&mut address), 0, std::ptr::null(), NonNull::from(&mut size))
    };
    if status != 0 { 0 } else { size }
}

/// Reads an array of AudioObjectIDs (device list).
pub fn read_object_list(object: AudioObjectID, selector: u32) -> Result<Vec<AudioObjectID>, String> {
    read_object_list_in_scope(object, selector, kAudioObjectPropertyScopeGlobal)
}

pub fn read_object_list_in_scope(object: AudioObjectID, selector: u32, scope: u32) -> Result<Vec<AudioObjectID>, String> {
    let size = property_size(object, selector, scope);
    let count = size as usize / std::mem::size_of::<AudioObjectID>();
    if count == 0 {
        return Ok(Vec::new());
    }
    let mut items = vec![0 as AudioObjectID; count];
    let mut address = scoped_address(selector, scope);
    let mut size = size;
    let status = unsafe {
        AudioObjectGetPropertyData(
            object,
            NonNull::from(&mut address),
            0,
            std::ptr::null(),
            NonNull::from(&mut size),
            NonNull::new(items.as_mut_ptr() as *mut c_void).unwrap(),
        )
    };
    if status != 0 {
        return Err(format!("reading list {selector:#x} failed: OSStatus {status}"));
    }
    Ok(items)
}

/// Reads a fixed-size property (u32, i32, f64, AudioObjectID...) from an audio object.
pub fn read_property<T: Copy + Default>(object: AudioObjectID, selector: u32) -> Result<T, String> {
    let mut address = property_address(selector);
    let mut value = T::default();
    let mut size = std::mem::size_of::<T>() as u32;
    let status = unsafe {
        AudioObjectGetPropertyData(
            object,
            NonNull::from(&mut address),
            0,
            std::ptr::null(),
            NonNull::from(&mut size),
            NonNull::from(&mut value).cast(),
        )
    };
    if status != 0 {
        return Err(format!("reading property {selector:#x} failed: OSStatus {status}"));
    }
    Ok(value)
}

/// Reads a string property (device UID, bundle ID). Core Audio hands over a +1 CFString.
pub fn read_string_property(object: AudioObjectID, selector: u32) -> Result<String, String> {
    let mut address = property_address(selector);
    let mut string_ref: *const CFString = std::ptr::null();
    let mut size = std::mem::size_of::<*const CFString>() as u32;
    let status = unsafe {
        AudioObjectGetPropertyData(
            object,
            NonNull::from(&mut address),
            0,
            std::ptr::null(),
            NonNull::from(&mut size),
            NonNull::from(&mut string_ref).cast(),
        )
    };
    if status != 0 || string_ref.is_null() {
        return Err(format!("reading string property {selector:#x} failed: OSStatus {status}"));
    }
    // Take ownership of the +1 reference so it is released when `owned` drops.
    let owned = unsafe { CFRetained::from_raw(NonNull::new_unchecked(string_ref as *mut CFString)) };
    Ok(owned.to_string())
}

/// Reads a CFArray of CFStrings (e.g. the sub-device UIDs of an aggregate). Core Audio hands over a +1 array.
pub fn read_string_list_property(object: AudioObjectID, selector: u32) -> Result<Vec<String>, String> {
    let mut address = property_address(selector);
    let mut array_ref: *const NSArray<NSString> = std::ptr::null();
    let mut size = std::mem::size_of::<*const NSArray<NSString>>() as u32;
    let status = unsafe {
        AudioObjectGetPropertyData(
            object,
            NonNull::from(&mut address),
            0,
            std::ptr::null(),
            NonNull::from(&mut size),
            NonNull::from(&mut array_ref).cast(),
        )
    };
    if status != 0 || array_ref.is_null() {
        return Err(format!("reading string list {selector:#x} failed: OSStatus {status}"));
    }
    // CFArray and NSArray are the same object. Taking the +1 reference releases it when `owned` drops.
    let owned = unsafe { Retained::from_raw(array_ref as *mut NSArray<NSString>) }.ok_or("empty list")?;
    Ok(owned.iter().map(|item| item.to_string()).collect())
}

fn all_audio_processes() -> Result<Vec<AudioObjectID>, String> {
    let system_object = kAudioObjectSystemObject as AudioObjectID;
    let mut address = property_address(kAudioHardwarePropertyProcessObjectList);
    let mut size: u32 = 0;
    let status = unsafe {
        AudioObjectGetPropertyDataSize(system_object, NonNull::from(&mut address), 0, std::ptr::null(), NonNull::from(&mut size))
    };
    if status != 0 {
        return Err(format!("process list size failed: OSStatus {status}"));
    }
    let count = size as usize / std::mem::size_of::<AudioObjectID>();
    if count == 0 {
        return Ok(Vec::new());
    }
    let mut processes = vec![0 as AudioObjectID; count];
    let status = unsafe {
        AudioObjectGetPropertyData(
            system_object,
            NonNull::from(&mut address),
            0,
            std::ptr::null(),
            NonNull::from(&mut size),
            NonNull::new(processes.as_mut_ptr() as *mut c_void).unwrap(),
        )
    };
    if status != 0 {
        return Err(format!("process list failed: OSStatus {status}"));
    }
    Ok(processes)
}

pub struct AudioProcess {
    pub object_id: AudioObjectID,
    pub pid: i32,
    pub bundle_id: String,
    pub is_playing: bool,
    /// Has a live input stream: the app is on a call or recording.
    pub is_capturing: bool,
    /// Devices the app plays to. Can differ from the default output (e.g. a hidden USB device behind a Bluetooth one).
    pub output_device_ids: Vec<AudioObjectID>,
}

pub fn describe_processes() -> Result<Vec<AudioProcess>, String> {
    let mut result = Vec::new();
    for object_id in all_audio_processes()? {
        let pid: i32 = read_property(object_id, kAudioProcessPropertyPID).unwrap_or(-1);
        let bundle_id = read_string_property(object_id, kAudioProcessPropertyBundleID).unwrap_or_default();
        let is_playing: u32 = read_property(object_id, kAudioProcessPropertyIsRunningOutput).unwrap_or(0);
        let is_capturing: u32 = read_property(object_id, kAudioProcessPropertyIsRunningInput).unwrap_or(0);
        let output_device_ids =
            read_object_list_in_scope(object_id, kAudioProcessPropertyDevices, kAudioObjectPropertyScopeOutput).unwrap_or_default();
        result.push(AudioProcess { object_id, pid, bundle_id, is_playing: is_playing != 0, is_capturing: is_capturing != 0, output_device_ids });
    }
    Ok(result)
}

pub fn default_output_device_uid() -> Result<String, String> {
    let device: AudioObjectID = read_property(
        kAudioObjectSystemObject as AudioObjectID,
        kAudioHardwarePropertyDefaultOutputDevice,
    )?;
    read_string_property(device, kAudioDevicePropertyDeviceUID)
}
