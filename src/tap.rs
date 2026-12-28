// One process tap: process tap -> private aggregate device -> IOProc that applies gain.
// Same flow as FineTune's ProcessTapController.

use std::cell::RefCell;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;

use block2::RcBlock;
use dispatch2::DispatchQueue;
use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2::AllocAnyThread;
use objc2_core_audio::*;
use objc2_core_audio_types::{AudioBuffer, AudioBufferList, AudioTimeStamp};
use objc2_core_foundation::CFDictionary;
use objc2_foundation::{NSArray, NSDictionary, NSNumber, NSString, NSUUID};

use crate::audio::read_property;
use crate::eq::{shared_band_gains, store_band_gains, Equalizer, SharedBandGains, BAND_COUNT};
use crate::limiter::soft_limit;

type IoBlock = RcBlock<
    dyn Fn(NonNull<AudioTimeStamp>, NonNull<AudioBufferList>, NonNull<AudioTimeStamp>, NonNull<AudioBufferList>, NonNull<AudioTimeStamp>),
>;

/// Everything we created. Dropping it tears the tap down in reverse order.
/// Taps are private and owned by this process, so macOS also removes them if we are killed.
pub struct Tap {
    tap_id: AudioObjectID,
    aggregate_id: AudioObjectID,
    io_proc_id: AudioDeviceIOProcID,
    started: bool,
    _block: Option<IoBlock>, // must outlive the IOProc, dropped after Drop::drop below
    gain: Arc<AtomicU32>,
    eq_gains: Arc<SharedBandGains>,
}

impl Tap {
    /// Takes effect within about 30 ms, smoothly.
    pub fn set_gain(&self, gain: f32) {
        self.gain.store(gain.to_bits(), Ordering::Relaxed);
    }

    /// The bands ease to the new gains over a few audio buffers.
    pub fn set_eq(&self, gains_db: &[f32; BAND_COUNT]) {
        store_band_gains(&self.eq_gains, gains_db);
    }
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

/// Builds the aggregate device description: the first output device is the clock, the tap is the input.
/// Every other output device gets drift compensation, because it runs on its own clock.
fn aggregate_description(output_uids: &[String], tap_uuid: &str) -> Retained<NSDictionary<NSString, AnyObject>> {
    let text = |value: &str| NSString::from_str(value);
    let key = |value: &std::ffi::CStr| NSString::from_str(value.to_str().unwrap());
    let yes = NSNumber::new_bool(true);
    let no = NSNumber::new_bool(false);

    let mut sub_device_list = Vec::new();
    for (position, output_uid) in output_uids.iter().enumerate() {
        let is_clock = position == 0;
        let sub_device = if is_clock {
            NSDictionary::from_slices(&[&*key(kAudioSubDeviceUIDKey)], &[&*text(output_uid) as &AnyObject])
        } else {
            NSDictionary::from_slices(
                &[&*key(kAudioSubDeviceUIDKey), &*key(kAudioSubDeviceDriftCompensationKey)],
                &[&*text(output_uid) as &AnyObject, &*yes as &AnyObject],
            )
        };
        sub_device_list.push(sub_device);
    }
    let sub_tap = NSDictionary::from_slices(
        &[&*key(kAudioSubTapUIDKey), &*key(kAudioSubTapDriftCompensationKey)],
        &[&*text(tap_uuid) as &AnyObject, &*yes as &AnyObject],
    );
    let sub_devices = NSArray::from_retained_slice(&sub_device_list);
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
            &*text(&output_uids[0]) as &AnyObject,
            &*text(&output_uids[0]) as &AnyObject,
            &*yes as &AnyObject,
            &*no as &AnyObject,
            &*yes as &AnyObject,
            &*sub_devices as &AnyObject,
            &*sub_taps as &AnyObject,
        ],
    )
}

/// The aggregate lists the input streams of its output devices first (a USB headset or BlackHole has a mic side),
/// and the tap last: one interleaved stereo buffer, or two mono ones.
fn tap_buffers(buffers: &[AudioBuffer]) -> &[AudioBuffer] {
    let Some(last) = buffers.last() else {
        return buffers;
    };
    let tap_buffer_count = if last.mNumberChannels == 1 { 2 } else { 1 };
    &buffers[buffers.len().saturating_sub(tap_buffer_count)..]
}

/// Fills `destination` with the frames of `source`. A mono device gets the left and right mixed, a device with more
/// channels than the source gets silence on the extra ones, and what the source does not cover is silence.
fn copy_frames(source: &AudioBuffer, destination: &mut AudioBuffer) {
    let source_channels = (source.mNumberChannels as usize).max(1);
    let destination_channels = (destination.mNumberChannels as usize).max(1);
    let source_frames = source.mDataByteSize as usize / 4 / source_channels;
    let destination_frames = destination.mDataByteSize as usize / 4 / destination_channels;
    let source_data = source.mData as *const f32;
    let destination_data = destination.mData as *mut f32;
    if source_data.is_null() || destination_data.is_null() {
        return;
    }

    for frame in 0..destination_frames {
        for channel in 0..destination_channels {
            let mut sample = 0.0;
            if frame < source_frames {
                if destination_channels == 1 {
                    let frame_samples = unsafe { std::slice::from_raw_parts(source_data.add(frame * source_channels), source_channels) };
                    sample = frame_samples.iter().sum::<f32>() / source_channels as f32;
                } else if channel < source_channels {
                    sample = unsafe { *source_data.add(frame * source_channels + channel) };
                } else if source_channels == 1 && channel == 1 {
                    sample = unsafe { *source_data.add(frame) };
                }
            }
            unsafe { *destination_data.add(frame * destination_channels + channel) = sample };
        }
    }
}

/// Copies tapped audio to the output: EQ, then the gain, then the limiter.
/// With several output devices the aggregate has more output buffers than input buffers. The extra ones get a copy
/// of the finished sound, so the EQ and the gain run once and every device plays exactly the same.
/// Runs on the audio thread: no allocation, no locks, only atomics.
/// `ramp` is how much of the gap to the target gain is closed per sample.
pub fn process_audio(
    input: &AudioBufferList,
    output: &mut AudioBufferList,
    gain: &AtomicU32,
    smoothed: &AtomicU32,
    ramp: f32,
    equalizer: &mut Equalizer,
) {
    let target = f32::from_bits(gain.load(Ordering::Relaxed));
    let start_gain = f32::from_bits(smoothed.load(Ordering::Relaxed));
    let mut end_gain = start_gain;

    let all_input_buffers = unsafe { std::slice::from_raw_parts(input.mBuffers.as_ptr(), input.mNumberBuffers as usize) };
    let input_buffers = tap_buffers(all_input_buffers);
    let output_buffers = unsafe { std::slice::from_raw_parts_mut(output.mBuffers.as_mut_ptr(), output.mNumberBuffers as usize) };

    for (index, out) in output_buffers.iter_mut().enumerate() {
        let out_samples = out.mDataByteSize as usize / 4;
        let out_data = out.mData as *mut f32;
        if out_data.is_null() {
            continue;
        }
        if index >= input_buffers.len() && !input_buffers.is_empty() {
            continue; // an extra device, copied below
        }
        let Some(inp) = input_buffers.get(index).filter(|buffer| !buffer.mData.is_null()) else {
            unsafe { std::ptr::write_bytes(out_data, 0, out_samples) };
            continue;
        };
        let in_data = inp.mData as *const f32;
        let in_channels = (inp.mNumberChannels as usize).max(1);
        let out_channels = (out.mNumberChannels as usize).max(1);
        let frames = (inp.mDataByteSize as usize / 4 / in_channels).min(out_samples / out_channels);
        unsafe { std::ptr::write_bytes(out_data, 0, out_samples) };

        // Every buffer ramps from the same starting gain, so channels stay in step.
        let mut buffer_gain = start_gain;
        for frame in 0..frames {
            let mut mono = 0.0;
            for channel in 0..in_channels {
                buffer_gain += (target - buffer_gain) * ramp;
                let sample = unsafe { *in_data.add(frame * in_channels + channel) };
                let equalized = equalizer.process(sample, index * in_channels + channel);
                let finished = soft_limit(equalized * buffer_gain);
                // A mono device (a Bluetooth headset in call mode) hears all channels mixed.
                if out_channels == 1 {
                    mono += finished / in_channels as f32;
                } else if channel < out_channels {
                    unsafe { *out_data.add(frame * out_channels + channel) = finished };
                }
            }
            if out_channels == 1 {
                unsafe { *out_data.add(frame) = mono };
            }
        }
        end_gain = buffer_gain;
    }
    smoothed.store(end_gain.to_bits(), Ordering::Relaxed);

    // The EQ runs once into the first device; every other device gets a copy.
    if input_buffers.is_empty() {
        return;
    }
    for index in input_buffers.len()..output_buffers.len() {
        let (finished, extra) = output_buffers.split_at_mut(index);
        copy_frames(&finished[index % input_buffers.len()], &mut extra[0]);
    }
}

/// `output_uids` are the devices the engine decided on (at least one). Reading the default again here could see a
/// different one if the output switched in between, and the tap would stay on the wrong device.
pub fn start_tap(process_ids: &[AudioObjectID], output_uids: &[String], initial_gain: f32, initial_eq: &[f32; BAND_COUNT]) -> Result<Tap, String> {
    let gain = Arc::new(AtomicU32::new(initial_gain.to_bits()));
    let eq_gains = Arc::new(shared_band_gains(initial_eq));
    let mut tap = Tap { tap_id: 0, aggregate_id: 0, io_proc_id: None, started: false, _block: None, gain: gain.clone(), eq_gains: eq_gains.clone() };

    // 1. Process tap, muting the app's own output while tapped.
    let numbers: Vec<Retained<NSNumber>> = process_ids.iter().map(|id| NSNumber::new_u32(*id)).collect();
    let process_array = NSArray::from_retained_slice(&numbers);
    let description = unsafe { CATapDescription::initStereoMixdownOfProcesses(CATapDescription::alloc(), &process_array) };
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

    // 2. Aggregate device on the output devices, with the tap as input.
    if output_uids.is_empty() {
        return Err("no output device".to_string());
    }
    let aggregate = aggregate_description(output_uids, &tap_uuid.UUIDString().to_string());
    let aggregate_dict: &CFDictionary = unsafe { &*(Retained::as_ptr(&aggregate) as *const CFDictionary) };
    let status = unsafe { AudioHardwareCreateAggregateDevice(aggregate_dict, NonNull::from(&mut tap.aggregate_id)) };
    if status != 0 {
        return Err(format!("AudioHardwareCreateAggregateDevice failed: OSStatus {status}"));
    }

    // 3. IOProc that applies the gain.
    let sample_rate: f64 = read_property(tap.aggregate_id, kAudioDevicePropertyNominalSampleRate).unwrap_or(48000.0);
    let ramp = 1.0 - (-1.0 / (sample_rate as f32 * 0.030)).exp(); // 30 ms, same as FineTune
    let smoothed = Arc::new(AtomicU32::new(initial_gain.to_bits()));
    let equalizer = RefCell::new(Equalizer::new(sample_rate, initial_eq)); // only the audio thread touches it
    let block: IoBlock = RcBlock::new(
        move |_now: NonNull<AudioTimeStamp>,
              input: NonNull<AudioBufferList>,
              _input_time: NonNull<AudioTimeStamp>,
              output: NonNull<AudioBufferList>,
              _output_time: NonNull<AudioTimeStamp>| {
            let mut equalizer = equalizer.borrow_mut();
            equalizer.follow(&eq_gains);
            unsafe { process_audio(input.as_ref(), &mut *output.as_ptr(), &gain, &smoothed, ramp, &mut equalizer) };
        },
    );
    let queue = DispatchQueue::new("laras.audio", None);
    let status = unsafe {
        AudioDeviceCreateIOProcIDWithBlock(NonNull::from(&mut tap.io_proc_id), tap.aggregate_id, Some(&queue), RcBlock::as_ptr(&block))
    };
    tap._block = Some(block);
    if status != 0 {
        return Err(format!("AudioDeviceCreateIOProcIDWithBlock failed: OSStatus {status}"));
    }

    let status = unsafe { AudioDeviceStart(tap.aggregate_id, tap.io_proc_id) };
    if status != 0 {
        return Err(format!("AudioDeviceStart failed: OSStatus {status}"));
    }
    tap.started = true;
    Ok(tap)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One interleaved buffer over `samples`.
    fn buffer_list(samples: &mut [f32]) -> AudioBufferList {
        AudioBufferList {
            mNumberBuffers: 1,
            mBuffers: [AudioBuffer {
                mNumberChannels: 2,
                mDataByteSize: (samples.len() * 4) as u32,
                mData: samples.as_mut_ptr() as *mut std::ffi::c_void,
            }],
        }
    }

    fn flat_equalizer() -> Equalizer {
        Equalizer::new(48000.0, &[0.0; BAND_COUNT])
    }

    fn run(input: &mut [f32], output: &mut [f32], gain: f32) {
        let gain_bits = AtomicU32::new(gain.to_bits());
        let smoothed = AtomicU32::new(gain.to_bits()); // already at target, no ramp
        let in_list = buffer_list(input);
        let mut out_list = buffer_list(output);
        process_audio(&in_list, &mut out_list, &gain_bits, &smoothed, 1.0, &mut flat_equalizer());
    }

    #[test]
    fn gain_scales_the_samples() {
        let mut input = [0.5, -0.5, 0.25, 0.0];
        let mut output = [9.0; 4];
        run(&mut input, &mut output, 0.5);
        assert_eq!(output, [0.25, -0.25, 0.125, 0.0]);
    }

    /// The same memory layout as an AudioBufferList that holds two buffers (the C type ends in a flexible array).
    #[repr(C)]
    struct TwoBufferList {
        count: u32,
        buffers: [AudioBuffer; 2],
    }

    /// The same for any number of buffers.
    #[repr(C)]
    struct BufferList<const N: usize> {
        count: u32,
        buffers: [AudioBuffer; N],
    }

    #[test]
    fn every_buffer_ramps_from_the_same_starting_gain() {
        // Non-interleaved audio: left and right come as two buffers. While the gain moves, both must get the same ramp.
        let mut left = [1.0f32; 4];
        let mut right = [1.0f32; 4];
        let mut out_left = [0.0f32; 4];
        let mut out_right = [0.0f32; 4];
        let buffer = |samples: &mut [f32; 4]| AudioBuffer { mNumberChannels: 1, mDataByteSize: 16, mData: samples.as_mut_ptr() as *mut std::ffi::c_void };
        let input = TwoBufferList { count: 2, buffers: [buffer(&mut left), buffer(&mut right)] };
        let mut output = TwoBufferList { count: 2, buffers: [buffer(&mut out_left), buffer(&mut out_right)] };

        let gain_bits = AtomicU32::new(1.0f32.to_bits());
        let smoothed = AtomicU32::new(0.0f32.to_bits()); // starts silent, ramps up to 1.0
        let input_list = unsafe { &*(&input as *const TwoBufferList as *const AudioBufferList) };
        let output_list = unsafe { &mut *(&mut output as *mut TwoBufferList as *mut AudioBufferList) };
        process_audio(input_list, output_list, &gain_bits, &smoothed, 0.5, &mut flat_equalizer());

        assert_eq!(out_left, out_right);
        assert!(out_left[0] < out_left[3]); // and it really was ramping
        // the next call continues from where the ramp ended, not from the start
        assert_eq!(f32::from_bits(smoothed.load(Ordering::Relaxed)), 0.9375);
    }

    #[test]
    fn extra_output_devices_play_a_copy_of_the_finished_sound() {
        // One input buffer (the tap), two output buffers (two devices).
        let mut tap_audio = [0.5f32, -0.5, 0.25, 0.0];
        let mut first_device = [9.0f32; 4];
        let mut second_device = [9.0f32; 4];
        let buffer = |samples: &mut [f32; 4]| AudioBuffer { mNumberChannels: 2, mDataByteSize: 16, mData: samples.as_mut_ptr() as *mut std::ffi::c_void };
        let input = TwoBufferList { count: 1, buffers: [buffer(&mut tap_audio), buffer(&mut [0.0; 4])] };
        let mut output = TwoBufferList { count: 2, buffers: [buffer(&mut first_device), buffer(&mut second_device)] };

        let gain_bits = AtomicU32::new(0.5f32.to_bits());
        let smoothed = AtomicU32::new(0.5f32.to_bits());
        let input_list = unsafe { &*(&input as *const TwoBufferList as *const AudioBufferList) };
        let output_list = unsafe { &mut *(&mut output as *mut TwoBufferList as *mut AudioBufferList) };
        process_audio(input_list, output_list, &gain_bits, &smoothed, 1.0, &mut flat_equalizer());

        assert_eq!(first_device, [0.25, -0.25, 0.125, 0.0]);
        assert_eq!(second_device, first_device);
    }

    #[test]
    fn a_shorter_extra_device_gets_the_start_and_a_longer_one_is_padded_with_silence() {
        let mut tap_audio = [0.5f32; 4];
        let mut first_device = [0.0f32; 4];
        let mut short_device = [9.0f32; 2];
        let mut long_device = [9.0f32; 6];
        let list = |samples: &mut [f32]| AudioBuffer { mNumberChannels: 2, mDataByteSize: (samples.len() * 4) as u32, mData: samples.as_mut_ptr() as *mut std::ffi::c_void };
        let input = TwoBufferList { count: 1, buffers: [list(&mut tap_audio), list(&mut [0.0; 4])] };
        let mut output = BufferList { count: 3, buffers: [list(&mut first_device), list(&mut short_device), list(&mut long_device)] };

        let gain_bits = AtomicU32::new(1.0f32.to_bits());
        let smoothed = AtomicU32::new(1.0f32.to_bits());
        let input_list = unsafe { &*(&input as *const TwoBufferList as *const AudioBufferList) };
        let output_list = unsafe { &mut *(&mut output as *mut BufferList<3> as *mut AudioBufferList) };
        process_audio(input_list, output_list, &gain_bits, &smoothed, 1.0, &mut flat_equalizer());

        assert_eq!(short_device, [0.5, 0.5]);
        assert_eq!(long_device, [0.5, 0.5, 0.5, 0.5, 0.0, 0.0]);
    }

    #[test]
    fn the_tap_is_the_last_input_buffer_after_the_input_streams_of_the_devices() {
        // As seen with BlackHole (stereo) and Teams Audio (mono) as output devices: their mic sides come first.
        let mut blackhole_mic = [0.0f32; 4];
        let mut teams_mic = [0.0f32; 2];
        let mut tap_audio = [0.5f32, 0.1, 0.5, 0.1]; // two frames, left 0.5 and right 0.1
        let mut blackhole_out = [9.0f32; 4];
        let mut teams_out = [9.0f32; 2];
        let buffer = |samples: &mut [f32], channels: u32| AudioBuffer { mNumberChannels: channels, mDataByteSize: (samples.len() * 4) as u32, mData: samples.as_mut_ptr() as *mut std::ffi::c_void };
        let input = BufferList { count: 3, buffers: [buffer(&mut blackhole_mic, 2), buffer(&mut teams_mic, 1), buffer(&mut tap_audio, 2)] };
        let mut output = BufferList { count: 2, buffers: [buffer(&mut blackhole_out, 2), buffer(&mut teams_out, 1)] };

        let gain_bits = AtomicU32::new(1.0f32.to_bits());
        let smoothed = AtomicU32::new(1.0f32.to_bits());
        let input_list = unsafe { &*(&input as *const BufferList<3> as *const AudioBufferList) };
        let output_list = unsafe { &mut *(&mut output as *mut BufferList<2> as *mut AudioBufferList) };
        process_audio(input_list, output_list, &gain_bits, &smoothed, 1.0, &mut flat_equalizer());

        assert_eq!(blackhole_out, [0.5, 0.1, 0.5, 0.1]);
        assert_eq!(teams_out, [0.3, 0.3]); // the mono device hears left and right mixed
    }

    #[test]
    fn a_device_with_more_channels_gets_silence_on_the_extra_ones() {
        let mut tap_audio = [0.5f32, 0.25];
        let mut first_device = [9.0f32; 2];
        let mut surround = [9.0f32; 8]; // two frames of four channels
        let buffer = |samples: &mut [f32], channels: u32| AudioBuffer { mNumberChannels: channels, mDataByteSize: (samples.len() * 4) as u32, mData: samples.as_mut_ptr() as *mut std::ffi::c_void };
        let input = BufferList { count: 1, buffers: [buffer(&mut tap_audio, 2)] };
        let mut output = BufferList { count: 2, buffers: [buffer(&mut first_device, 2), buffer(&mut surround, 4)] };

        let gain_bits = AtomicU32::new(1.0f32.to_bits());
        let smoothed = AtomicU32::new(1.0f32.to_bits());
        let input_list = unsafe { &*(&input as *const BufferList<1> as *const AudioBufferList) };
        let output_list = unsafe { &mut *(&mut output as *mut BufferList<2> as *mut AudioBufferList) };
        process_audio(input_list, output_list, &gain_bits, &smoothed, 1.0, &mut flat_equalizer());

        assert_eq!(surround, [0.5, 0.25, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0]);
    }

    #[test]
    fn a_mono_first_device_hears_left_and_right_mixed_at_normal_speed() {
        // A Bluetooth headset in call mode has one output channel. The tap is still stereo.
        let mut tap_audio = [0.5f32, 0.1, 0.3, 0.1, -0.5, -0.1]; // three frames
        let mut headset = [9.0f32; 3];
        let buffer = |samples: &mut [f32], channels: u32| AudioBuffer { mNumberChannels: channels, mDataByteSize: (samples.len() * 4) as u32, mData: samples.as_mut_ptr() as *mut std::ffi::c_void };
        let input = BufferList { count: 1, buffers: [buffer(&mut tap_audio, 2)] };
        let mut output = BufferList { count: 1, buffers: [buffer(&mut headset, 1)] };

        let gain_bits = AtomicU32::new(1.0f32.to_bits());
        let smoothed = AtomicU32::new(1.0f32.to_bits());
        let input_list = unsafe { &*(&input as *const BufferList<1> as *const AudioBufferList) };
        let output_list = unsafe { &mut *(&mut output as *mut BufferList<1> as *mut AudioBufferList) };
        process_audio(input_list, output_list, &gain_bits, &smoothed, 1.0, &mut flat_equalizer());

        assert_eq!(headset, [0.3, 0.2, -0.3]);

        // A stereo device after a mono one gets the sound on both sides.
        let mut mono_first = [9.0f32; 3];
        let mut stereo_second = [9.0f32; 6];
        let mut output = BufferList { count: 2, buffers: [buffer(&mut mono_first, 1), buffer(&mut stereo_second, 2)] };
        let output_list = unsafe { &mut *(&mut output as *mut BufferList<2> as *mut AudioBufferList) };
        process_audio(input_list, output_list, &gain_bits, &smoothed, 1.0, &mut flat_equalizer());
        assert_eq!(stereo_second, [0.3, 0.3, 0.2, 0.2, -0.3, -0.3]);
    }

    #[test]
    fn zero_gain_is_silence() {
        let mut input = [0.7, -0.7, 0.3, 0.1];
        let mut output = [9.0; 4];
        run(&mut input, &mut output, 0.0);
        assert_eq!(output, [0.0; 4]);
    }

    #[test]
    fn boosted_audio_is_limited_below_full_scale() {
        let mut input = [0.9, -0.9, 0.5, 0.1];
        let mut output = [0.0; 4];
        run(&mut input, &mut output, 2.0);
        assert!(output[0] < 1.0 && output[0] > 0.95);
        assert!(output[1] > -1.0 && output[1] < -0.95);
        assert_eq!(output[3], 0.2); // quiet samples are only boosted
    }

    #[test]
    fn output_longer_than_input_is_padded_with_silence() {
        let mut input = [0.5, 0.5];
        let mut output = [9.0; 4];
        let gain_bits = AtomicU32::new(1.0f32.to_bits());
        let smoothed = AtomicU32::new(1.0f32.to_bits());
        let mut in_list = buffer_list(&mut input);
        in_list.mBuffers[0].mDataByteSize = 8;
        let mut out_list = buffer_list(&mut output);
        process_audio(&in_list, &mut out_list, &gain_bits, &smoothed, 1.0, &mut flat_equalizer());
        assert_eq!(output, [0.5, 0.5, 0.0, 0.0]);
    }

    #[test]
    fn an_eq_cut_lowers_a_tone_in_that_band() {
        // 1 kHz at 48 kHz repeats every 48 samples. Mono buffer, one second long.
        let mut input: Vec<f32> = (0..48000).map(|n| (2.0 * std::f32::consts::PI * 1000.0 * n as f32 / 48000.0).sin() * 0.5).collect();
        let mut output = vec![0.0; 48000];
        let mut bands = [0.0; BAND_COUNT];
        bands[5] = -12.0;
        let mut equalizer = Equalizer::new(48000.0, &bands);
        let gain_bits = AtomicU32::new(1.0f32.to_bits());
        let smoothed = AtomicU32::new(1.0f32.to_bits());
        let mut in_list = buffer_list(&mut input);
        in_list.mBuffers[0].mNumberChannels = 1;
        let mut out_list = buffer_list(&mut output);
        out_list.mBuffers[0].mNumberChannels = 1;
        process_audio(&in_list, &mut out_list, &gain_bits, &smoothed, 1.0, &mut equalizer);
        let settled_peak = output[24000..].iter().fold(0.0f32, |peak, sample| peak.max(sample.abs()));
        assert!(settled_peak < 0.5 * 0.3, "0.5 cut by 12 dB should be about 0.125, got {settled_peak}");
    }

    #[test]
    fn gain_changes_smoothly_instead_of_jumping() {
        let mut input = [1.0; 8];
        let mut output = [0.0; 8];
        let gain_bits = AtomicU32::new(0.0f32.to_bits());
        let smoothed = AtomicU32::new(1.0f32.to_bits());
        let in_list = buffer_list(&mut input);
        let mut out_list = buffer_list(&mut output);
        process_audio(&in_list, &mut out_list, &gain_bits, &smoothed, 0.25, &mut flat_equalizer());
        assert!(output[0] < 1.0 && output[0] > 0.5, "first sample should only move part of the way");
        assert!(output[7] < output[0], "and keep falling toward silence");
    }
}
