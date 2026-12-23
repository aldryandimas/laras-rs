// Laras phase 1: tap one app, change its volume from the command line.
//
// Usage:
//   laras-rs list                       show processes that talk to Core Audio
//   laras-rs tap --pid 1234 [--volume 0.5]
//   laras-rs tap --bundle com.vlc [--volume 0.5]
//
// While running, type a number (0.0 to 4.0) + Enter to change the volume, or q to quit.
// Same flow as FineTune's ProcessTapController: process tap -> aggregate device -> IOProc.

use std::ffi::c_void;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;

use block2::RcBlock;
use dispatch2::DispatchQueue;
use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2::AllocAnyThread;
use objc2_core_audio::*;
use objc2_core_audio_types::{AudioBufferList, AudioTimeStamp};
use objc2_core_foundation::{CFDictionary, CFString};
use objc2_foundation::{NSArray, NSDictionary, NSNumber, NSString, NSUUID};

static QUIT: AtomicBool = AtomicBool::new(false);

// Proof that audio flows: how often the IOProc ran, and the loudest input sample (f32 bits).
static CALLBACK_COUNT: AtomicU64 = AtomicU64::new(0);
static INPUT_PEAK: AtomicU32 = AtomicU32::new(0);

extern "C" fn handle_signal(_signal: i32) {
    QUIT.store(true, Ordering::SeqCst);
}

// ---------- reading Core Audio properties ----------

fn property_address(selector: u32) -> AudioObjectPropertyAddress {
    AudioObjectPropertyAddress {
        mSelector: selector,
        mScope: kAudioObjectPropertyScopeGlobal,
        mElement: kAudioObjectPropertyElementMain,
    }
}

/// Reads a fixed-size property (u32, i32, AudioObjectID...) from an audio object.
fn read_property<T: Copy + Default>(object: AudioObjectID, selector: u32) -> Result<T, String> {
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
fn read_string_property(object: AudioObjectID, selector: u32) -> Result<String, String> {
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
    let owned = unsafe { objc2_core_foundation::CFRetained::from_raw(NonNull::new_unchecked(string_ref as *mut CFString)) };
    Ok(owned.to_string())
}

/// All process objects that Core Audio knows about.
fn all_audio_processes() -> Result<Vec<AudioObjectID>, String> {
    let mut address = property_address(kAudioHardwarePropertyProcessObjectList);
    let mut size: u32 = 0;
    let status = unsafe {
        AudioObjectGetPropertyDataSize(
            kAudioObjectSystemObject as AudioObjectID,
            NonNull::from(&mut address),
            0,
            std::ptr::null(),
            NonNull::from(&mut size),
        )
    };
    if status != 0 {
        return Err(format!("process list size failed: OSStatus {status}"));
    }
    let count = size as usize / std::mem::size_of::<AudioObjectID>();
    let mut processes = vec![0 as AudioObjectID; count];
    let status = unsafe {
        AudioObjectGetPropertyData(
            kAudioObjectSystemObject as AudioObjectID,
            NonNull::from(&mut address),
            0,
            std::ptr::null(),
            NonNull::from(&mut size),
            NonNull::new(processes.as_mut_ptr() as *mut c_void).ok_or("empty process list")?,
        )
    };
    if status != 0 {
        return Err(format!("process list failed: OSStatus {status}"));
    }
    Ok(processes)
}

struct AudioProcess {
    object_id: AudioObjectID,
    pid: i32,
    bundle_id: String,
}

fn describe_processes() -> Result<Vec<AudioProcess>, String> {
    let mut result = Vec::new();
    for object_id in all_audio_processes()? {
        let pid: i32 = read_property(object_id, kAudioProcessPropertyPID).unwrap_or(-1);
        let bundle_id = read_string_property(object_id, kAudioProcessPropertyBundleID).unwrap_or_default();
        result.push(AudioProcess { object_id, pid, bundle_id });
    }
    Ok(result)
}

// ---------- the tap ----------

/// Everything we created. Dropping it tears the tap down in reverse order.
struct Tap {
    tap_id: AudioObjectID,
    aggregate_id: AudioObjectID,
    io_proc_id: AudioDeviceIOProcID,
    started: bool,
}

impl Drop for Tap {
    fn drop(&mut self) {
        unsafe {
            if self.started {
                AudioDeviceStop(self.aggregate_id, self.io_proc_id);
            }
            if self.io_proc_id.is_some() {
                AudioDeviceDestroyIOProcID(self.aggregate_id, self.io_proc_id);
            }
            if self.aggregate_id != 0 {
                AudioHardwareDestroyAggregateDevice(self.aggregate_id);
            }
            if self.tap_id != 0 {
                AudioHardwareDestroyProcessTap(self.tap_id);
            }
        }
    }
}

fn default_output_device_uid() -> Result<String, String> {
    let device: AudioObjectID = read_property(
        kAudioObjectSystemObject as AudioObjectID,
        kAudioHardwarePropertyDefaultOutputDevice,
    )?;
    read_string_property(device, kAudioDevicePropertyDeviceUID)
}

/// Builds the aggregate device description: the output device is the clock, the tap is the input.
fn aggregate_description(output_uid: &str, tap_uuid: &str) -> Retained<NSDictionary<NSString, AnyObject>> {
    let text = |value: &str| NSString::from_str(value);
    let key = |value: &std::ffi::CStr| NSString::from_str(value.to_str().unwrap());
    let yes = NSNumber::new_bool(true);
    let no = NSNumber::new_bool(false);

    let sub_device = NSDictionary::from_slices(
        &[&*key(kAudioSubDeviceUIDKey)],
        &[&*text(output_uid) as &AnyObject],
    );
    let sub_tap = NSDictionary::from_slices(
        &[&*key(kAudioSubTapUIDKey), &*key(kAudioSubTapDriftCompensationKey)],
        &[&*text(tap_uuid) as &AnyObject, &*yes as &AnyObject],
    );
    let sub_devices = NSArray::from_retained_slice(&[sub_device]);
    let sub_taps = NSArray::from_retained_slice(&[sub_tap]);
    let aggregate_uid = NSUUID::new().UUIDString();

    NSDictionary::from_slices(
        &[
            &*key(kAudioAggregateDeviceNameKey),
            &*key(kAudioAggregateDeviceUIDKey),
            &*key(kAudioAggregateDeviceMainSubDeviceKey),
            &*key(kAudioAggregateDeviceClockDeviceKey),
            &*key(kAudioAggregateDeviceIsPrivateKey),
            &*key(kAudioAggregateDeviceIsStackedKey),
            &*key(kAudioAggregateDeviceTapAutoStartKey),
            &*key(kAudioAggregateDeviceSubDeviceListKey),
            &*key(kAudioAggregateDeviceTapListKey),
        ],
        &[
            &*text("Laras-rs") as &AnyObject,
            &*aggregate_uid as &AnyObject,
            &*text(output_uid) as &AnyObject,
            &*text(output_uid) as &AnyObject,
            &*yes as &AnyObject,
            &*no as &AnyObject,
            &*yes as &AnyObject,
            &*sub_devices as &AnyObject,
            &*sub_taps as &AnyObject,
        ],
    )
}

/// Copies tapped audio to the output, multiplied by the gain. Runs on the audio thread:
/// no allocation, no locks, only atomics.
fn process_audio(input: &AudioBufferList, output: &mut AudioBufferList, gain: &AtomicU32, smoothed: &AtomicU32, ramp: f32) {
    CALLBACK_COUNT.fetch_add(1, Ordering::Relaxed);
    let mut peak = f32::from_bits(INPUT_PEAK.load(Ordering::Relaxed));
    let target = f32::from_bits(gain.load(Ordering::Relaxed));
    let mut current = f32::from_bits(smoothed.load(Ordering::Relaxed));

    let input_buffers = unsafe { std::slice::from_raw_parts(input.mBuffers.as_ptr(), input.mNumberBuffers as usize) };
    let output_buffers = unsafe { std::slice::from_raw_parts_mut(output.mBuffers.as_mut_ptr(), output.mNumberBuffers as usize) };

    for (index, out) in output_buffers.iter_mut().enumerate() {
        let out_samples = out.mDataByteSize as usize / 4;
        let out_data = out.mData as *mut f32;
        if out_data.is_null() {
            continue;
        }
        let Some(inp) = input_buffers.get(index) else {
            unsafe { std::ptr::write_bytes(out_data, 0, out_samples) };
            continue;
        };
        let in_samples = (inp.mDataByteSize as usize / 4).min(out_samples);
        let in_data = inp.mData as *const f32;

        // Every buffer ramps from the same starting gain, so channels stay in step.
        let mut buffer_gain = current;
        for sample_index in 0..in_samples {
            buffer_gain += (target - buffer_gain) * ramp;
            let sample = unsafe { *in_data.add(sample_index) };
            peak = peak.max(sample.abs());
            unsafe { *out_data.add(sample_index) = sample * buffer_gain };
        }
        if in_samples < out_samples {
            unsafe { std::ptr::write_bytes(out_data.add(in_samples), 0, out_samples - in_samples) };
        }
        current = buffer_gain;
    }
    smoothed.store(current.to_bits(), Ordering::Relaxed);
    INPUT_PEAK.store(peak.to_bits(), Ordering::Relaxed);
}

fn start_tap(process_ids: &[AudioObjectID], gain: Arc<AtomicU32>) -> Result<Tap, String> {
    let mut tap = Tap { tap_id: 0, aggregate_id: 0, io_proc_id: None, started: false };

    // 1. Process tap, muting the app's own output while tapped.
    let numbers: Vec<Retained<NSNumber>> = process_ids.iter().map(|id| NSNumber::new_u32(*id)).collect();
    let process_array = NSArray::from_retained_slice(&numbers);
    let description = unsafe {
        CATapDescription::initStereoMixdownOfProcesses(CATapDescription::alloc(), &process_array)
    };
    let tap_uuid = NSUUID::new();
    unsafe {
        description.setUUID(&tap_uuid);
        description.setMuteBehavior(CATapMuteBehavior::MutedWhenTapped);
        description.setPrivate(true);
    }
    let status = unsafe { AudioHardwareCreateProcessTap(Some(&description), &mut tap.tap_id) };
    if status != 0 {
        return Err(format!("AudioHardwareCreateProcessTap failed: OSStatus {status} (audio recording permission?)"));
    }

    // 2. Aggregate device on the default output, with the tap as input.
    let output_uid = default_output_device_uid()?;
    let aggregate = aggregate_description(&output_uid, &tap_uuid.UUIDString().to_string());
    let aggregate_dict: &CFDictionary = unsafe { &*(Retained::as_ptr(&aggregate) as *const CFDictionary) };
    let status = unsafe { AudioHardwareCreateAggregateDevice(aggregate_dict, NonNull::from(&mut tap.aggregate_id)) };
    if status != 0 {
        return Err(format!("AudioHardwareCreateAggregateDevice failed: OSStatus {status}"));
    }

    // 3. IOProc that applies the gain.
    let sample_rate: f64 = read_property(tap.aggregate_id, kAudioDevicePropertyNominalSampleRate).unwrap_or(48000.0);
    let ramp = 1.0 - (-1.0 / (sample_rate as f32 * 0.030)).exp(); // 30 ms, same as FineTune
    let smoothed = Arc::new(AtomicU32::new(gain.load(Ordering::Relaxed)));
    let block = RcBlock::new(move |_now: NonNull<AudioTimeStamp>,
                                   input: NonNull<AudioBufferList>,
                                   _input_time: NonNull<AudioTimeStamp>,
                                   output: NonNull<AudioBufferList>,
                                   _output_time: NonNull<AudioTimeStamp>| {
        unsafe { process_audio(input.as_ref(), &mut *output.as_ptr(), &gain, &smoothed, ramp) };
    });
    let queue = DispatchQueue::new("laras.audio", None);
    let status = unsafe {
        AudioDeviceCreateIOProcIDWithBlock(
            NonNull::from(&mut tap.io_proc_id),
            tap.aggregate_id,
            Some(&queue),
            RcBlock::as_ptr(&block),
        )
    };
    if status != 0 {
        return Err(format!("AudioDeviceCreateIOProcIDWithBlock failed: OSStatus {status}"));
    }

    let status = unsafe { AudioDeviceStart(tap.aggregate_id, tap.io_proc_id) };
    if status != 0 {
        return Err(format!("AudioDeviceStart failed: OSStatus {status}"));
    }
    tap.started = true;
    std::mem::forget(block); // ponytail: the block must outlive the device; the process exit frees it
    Ok(tap)
}

// ---------- command line ----------

fn find_processes(pid: Option<i32>, bundle: Option<&str>) -> Result<Vec<AudioObjectID>, String> {
    let found: Vec<AudioObjectID> = describe_processes()?
        .into_iter()
        .filter(|process| match (pid, bundle) {
            (Some(wanted), _) => process.pid == wanted,
            (None, Some(prefix)) => process.bundle_id.starts_with(prefix),
            (None, None) => false,
        })
        .map(|process| process.object_id)
        .collect();
    if found.is_empty() {
        return Err("no matching audio process (is it playing? try `laras-rs list`)".to_string());
    }
    Ok(found)
}

fn argument_value<'a>(args: &'a [String], name: &str) -> Option<&'a str> {
    args.iter().position(|arg| arg == name).and_then(|index| args.get(index + 1)).map(|value| value.as_str())
}

fn run() -> Result<(), String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(|arg| arg.as_str()) {
        Some("list") => {
            for process in describe_processes()? {
                println!("pid {:>6}  {}", process.pid, process.bundle_id);
            }
            Ok(())
        }
        Some("tap") => {
            let pid = argument_value(&args, "--pid").map(|value| value.parse::<i32>().map_err(|e| e.to_string())).transpose()?;
            let bundle = argument_value(&args, "--bundle");
            let volume: f32 = argument_value(&args, "--volume").map(|value| value.parse().map_err(|_| "bad --volume".to_string())).transpose()?.unwrap_or(1.0);

            let processes = find_processes(pid, bundle)?;
            println!("tapping {} process(es), volume {volume}", processes.len());

            let gain = Arc::new(AtomicU32::new(volume.to_bits()));
            let _tap = start_tap(&processes, gain.clone())?; // dropped (and cleaned up) at the end of this block

            unsafe {
                libc::signal(libc::SIGINT, handle_signal as *const () as usize);
                libc::signal(libc::SIGTERM, handle_signal as *const () as usize);
            }
            println!("running. type a volume (0.0-4.0) + Enter, or q to quit");
            let stdin = std::io::stdin();
            let mut line = String::new();
            while !QUIT.load(Ordering::SeqCst) {
                line.clear();
                if stdin.read_line(&mut line).map_err(|e| e.to_string())? == 0 {
                    break; // stdin closed
                }
                let text = line.trim();
                if text == "q" {
                    break;
                }
                match text.parse::<f32>() {
                    Ok(value) if (0.0..=4.0).contains(&value) => {
                        gain.store(value.to_bits(), Ordering::Relaxed);
                        println!("volume {value}");
                    }
                    _ => println!("enter a number from 0.0 to 4.0, or q"),
                }
            }
            println!(
                "stopping, cleaning up (IOProc ran {} times, loudest input sample {:.3})",
                CALLBACK_COUNT.load(Ordering::Relaxed),
                f32::from_bits(INPUT_PEAK.load(Ordering::Relaxed))
            );
            Ok(())
        }
        _ => Err("usage: laras-rs list | laras-rs tap (--pid N | --bundle PREFIX) [--volume V]".to_string()),
    }
}

fn main() {
    if let Err(message) = run() {
        eprintln!("error: {message}");
        std::process::exit(1);
    }
}
