// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! Native macOS system audio capture via CoreAudio Process Tap.
//!
//! Uses `CATapDescription::initStereoGlobalTapButExcludeProcesses` paired with
//! a private aggregate device (invisible in System Settings and destroyed on
//! stop) and a direct CoreAudio IOProc. This captures all system audio output
//! regardless of whether the default output device also exposes an input side.

use std::ffi::{c_void, CStr};
use std::mem::MaybeUninit;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;

use munrel_audio::buffer::ChunkProducer;
use munrel_audio::LevelTap;
use objc2::AnyThread;
use objc2_core_audio::{
    kAudioAggregateDeviceClockDeviceKey, kAudioAggregateDeviceIsPrivateKey,
    kAudioAggregateDeviceIsStackedKey, kAudioAggregateDeviceMainSubDeviceKey,
    kAudioAggregateDeviceNameKey, kAudioAggregateDeviceSubDeviceListKey,
    kAudioAggregateDeviceTapAutoStartKey, kAudioAggregateDeviceTapListKey,
    kAudioAggregateDeviceUIDKey, kAudioDevicePropertyDeviceUID,
    kAudioHardwarePropertyDefaultOutputDevice, kAudioHardwarePropertyTranslatePIDToProcessObject,
    kAudioObjectPropertyElementMain, kAudioObjectPropertyScopeGlobal, kAudioObjectSystemObject,
    kAudioObjectUnknown, kAudioSubDeviceUIDKey, kAudioSubTapDriftCompensationKey,
    kAudioSubTapUIDKey, kAudioTapPropertyFormat, AudioDeviceCreateIOProcID,
    AudioDeviceDestroyIOProcID, AudioDeviceIOProcID, AudioDeviceStart, AudioDeviceStop,
    AudioHardwareCreateAggregateDevice, AudioHardwareCreateProcessTap,
    AudioHardwareDestroyAggregateDevice, AudioHardwareDestroyProcessTap,
    AudioObjectGetPropertyData, AudioObjectID, AudioObjectPropertyAddress, CATapDescription,
    CATapMuteBehavior,
};
use objc2_core_audio_types::{
    kAudioFormatFlagIsFloat, kAudioFormatFlagIsNonInterleaved, AudioBufferList,
    AudioStreamBasicDescription, AudioTimeStamp,
};
use objc2_core_foundation::{
    kCFAllocatorDefault, kCFTypeArrayCallBacks, kCFTypeDictionaryKeyCallBacks,
    kCFTypeDictionaryValueCallBacks, CFArray, CFDictionary, CFMutableDictionary, CFRetained,
    CFString,
};
use objc2_foundation::{NSArray, NSNumber, NSString};

use crate::error::LiveError;

static TAP_INSTANCE_COUNTER: AtomicU32 = AtomicU32::new(0);

#[derive(Clone, Copy, Debug)]
struct TapFormat {
    sample_rate: u32,
    channels: usize,
    is_float: bool,
    bits_per_channel: u32,
    is_non_interleaved: bool,
}

struct TapCallbackState {
    producer: ChunkProducer,
    level: Arc<AtomicU32>,
    tap: Arc<LevelTap>,
    stop_flag: Arc<AtomicBool>,
    pause_flag: Arc<AtomicBool>,
    format: TapFormat,
    mono_scratch: Vec<f32>,
    callbacks: u64,
    non_zero_callbacks: u64,
    peak: f32,
}

/// Captures global system audio on macOS 14.2+ using a private CoreAudio
/// Process Tap and aggregate device.
pub(super) struct MacosSystemAudioTap {
    tap_id: AudioObjectID,
    aggregate_device_id: AudioObjectID,
    io_proc_id: Option<AudioDeviceIOProcID>,
    callback_ctx: *mut TapCallbackState,
    sample_rate: u32,
    stopped: bool,
}

impl MacosSystemAudioTap {
    pub(super) fn start(
        producer: ChunkProducer,
        level: Arc<AtomicU32>,
        tap: Arc<LevelTap>,
        stop_flag: Arc<AtomicBool>,
        pause_flag: Arc<AtomicBool>,
    ) -> Result<Self, LiveError> {
        let pid = std::process::id();
        let instance = TAP_INSTANCE_COUNTER.fetch_add(1, Ordering::Relaxed);

        let own_process_obj = current_process_audio_object(pid as i32);
        let excluded = match own_process_obj {
            Some(obj_id) => NSArray::from_retained_slice(&[NSNumber::new_u32(obj_id)]),
            None => NSArray::new(),
        };

        let tap_desc = unsafe {
            CATapDescription::initStereoGlobalTapButExcludeProcesses(
                CATapDescription::alloc(),
                &excluded,
            )
        };
        unsafe {
            tap_desc.setMuteBehavior(CATapMuteBehavior::Unmuted);
            tap_desc.setPrivate(true);
            tap_desc.setName(&NSString::from_str(&format!(
                "Munrel System Audio Tap {pid}.{instance}"
            )));
        }

        let mut tap_id: MaybeUninit<AudioObjectID> = MaybeUninit::uninit();
        let status =
            unsafe { AudioHardwareCreateProcessTap(Some(tap_desc.as_ref()), tap_id.as_mut_ptr()) };
        if status != 0 {
            return Err(LiveError::audio(format!(
                "Failed to create CoreAudio system audio tap (OSStatus {status})"
            )));
        }
        let tap_id = unsafe { tap_id.assume_init() };

        let format = match query_tap_format(tap_id) {
            Ok(fmt) => fmt,
            Err(err) => {
                unsafe {
                    let _ = AudioHardwareDestroyProcessTap(tap_id);
                }
                return Err(err);
            }
        };

        let tap_uid = unsafe { tap_desc.UUID().UUIDString() };
        let output_uid = default_output_device_uid();
        let has_clock_device = output_uid.is_some();
        let agg_uid = format!("ch.munrel.SystemAudioAggregate.{pid}.{instance}");
        let agg_name = format!("Munrel System Audio Aggregate {pid}.{instance}");
        let aggregate_props =
            build_aggregate_device_properties(tap_uid, output_uid, &agg_uid, &agg_name);

        let mut aggregate_device_id: AudioObjectID = kAudioObjectUnknown;
        let status = unsafe {
            AudioHardwareCreateAggregateDevice(
                aggregate_props.as_ref(),
                NonNull::from(&mut aggregate_device_id),
            )
        };
        if status != 0 || aggregate_device_id == kAudioObjectUnknown {
            unsafe {
                let _ = AudioHardwareDestroyProcessTap(tap_id);
            }
            return Err(LiveError::audio(format!(
                "Failed to create CoreAudio aggregate device for system tap (OSStatus {status})"
            )));
        }

        let state = Box::new(TapCallbackState {
            producer,
            level,
            tap,
            stop_flag,
            pause_flag,
            format,
            mono_scratch: Vec::with_capacity(2048),
            callbacks: 0,
            non_zero_callbacks: 0,
            peak: 0.0,
        });
        let ctx_ptr = Box::into_raw(state);

        let mut io_proc_id: AudioDeviceIOProcID = None;
        let status = unsafe {
            AudioDeviceCreateIOProcID(
                aggregate_device_id,
                Some(io_proc),
                ctx_ptr.cast(),
                NonNull::from(&mut io_proc_id),
            )
        };
        if status != 0 || io_proc_id.is_none() {
            unsafe {
                drop(Box::from_raw(ctx_ptr));
                let _ = AudioHardwareDestroyAggregateDevice(aggregate_device_id);
                let _ = AudioHardwareDestroyProcessTap(tap_id);
            }
            return Err(LiveError::audio(format!(
                "Failed to register CoreAudio tap IOProc (OSStatus {status})"
            )));
        }

        let status = unsafe { AudioDeviceStart(aggregate_device_id, io_proc_id) };
        if status != 0 {
            unsafe {
                let _ = AudioDeviceDestroyIOProcID(aggregate_device_id, io_proc_id);
                drop(Box::from_raw(ctx_ptr));
                let _ = AudioHardwareDestroyAggregateDevice(aggregate_device_id);
                let _ = AudioHardwareDestroyProcessTap(tap_id);
            }
            return Err(LiveError::audio(format!(
                "Failed to start CoreAudio system audio tap (OSStatus {status})"
            )));
        }

        tracing::info!(
            sample_rate = format.sample_rate,
            channels = format.channels,
            bits_per_channel = format.bits_per_channel,
            is_float = format.is_float,
            is_non_interleaved = format.is_non_interleaved,
            excluded_self = own_process_obj.is_some(),
            has_clock_device,
            "macOS CoreAudio system audio tap started"
        );

        Ok(Self {
            tap_id,
            aggregate_device_id,
            io_proc_id: Some(io_proc_id),
            callback_ctx: ctx_ptr,
            sample_rate: format.sample_rate,
            stopped: false,
        })
    }

    pub(super) fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    pub(super) fn stop(&mut self) {
        if self.stopped {
            return;
        }
        self.stopped = true;
        if let Some(io_proc_id) = self.io_proc_id.take() {
            unsafe {
                let _ = AudioDeviceStop(self.aggregate_device_id, io_proc_id);
                let _ = AudioDeviceDestroyIOProcID(self.aggregate_device_id, io_proc_id);
            }
        }
        if !self.callback_ctx.is_null() {
            let state = unsafe { &*self.callback_ctx };
            tracing::info!(
                callbacks = state.callbacks,
                non_zero_callbacks = state.non_zero_callbacks,
                peak = state.peak,
                "macOS CoreAudio system audio tap stats"
            );
            if state.callbacks == 0 {
                tracing::warn!("macOS CoreAudio system audio tap received 0 callbacks");
            } else if state.non_zero_callbacks == 0 {
                tracing::warn!(
                    "macOS CoreAudio system audio tap received only silence (all zeros) — check macOS Privacy & Security > System Audio Recording Only permission"
                );
            }
        }
        tracing::info!("macOS CoreAudio system audio tap stopped");
    }
}

impl Drop for MacosSystemAudioTap {
    fn drop(&mut self) {
        self.stop();
        // Free callback state strictly after AudioDeviceStop + AudioDeviceDestroyIOProcID.
        if !self.callback_ctx.is_null() {
            unsafe {
                drop(Box::from_raw(self.callback_ctx));
            }
            self.callback_ctx = std::ptr::null_mut();
        }
        unsafe {
            let _ = AudioHardwareDestroyAggregateDevice(self.aggregate_device_id);
            let _ = AudioHardwareDestroyProcessTap(self.tap_id);
        }
    }
}

fn current_process_audio_object(pid: i32) -> Option<AudioObjectID> {
    let address = AudioObjectPropertyAddress {
        mSelector: kAudioHardwarePropertyTranslatePIDToProcessObject,
        mScope: kAudioObjectPropertyScopeGlobal,
        mElement: kAudioObjectPropertyElementMain,
    };
    let mut process_obj_id: AudioObjectID = kAudioObjectUnknown;
    let mut size = std::mem::size_of::<AudioObjectID>() as u32;
    let pid_value = pid;
    let status = unsafe {
        AudioObjectGetPropertyData(
            kAudioObjectSystemObject as AudioObjectID,
            NonNull::from(&address),
            std::mem::size_of::<i32>() as u32,
            (&pid_value as *const i32).cast(),
            NonNull::from(&mut size),
            NonNull::from(&mut process_obj_id).cast(),
        )
    };
    if status == 0 && process_obj_id != kAudioObjectUnknown {
        Some(process_obj_id)
    } else {
        None
    }
}

fn query_tap_format(tap_id: AudioObjectID) -> Result<TapFormat, LiveError> {
    let address = AudioObjectPropertyAddress {
        mSelector: kAudioTapPropertyFormat,
        mScope: kAudioObjectPropertyScopeGlobal,
        mElement: kAudioObjectPropertyElementMain,
    };
    let mut asbd: AudioStreamBasicDescription = unsafe { std::mem::zeroed() };
    let mut size = std::mem::size_of::<AudioStreamBasicDescription>() as u32;
    let status = unsafe {
        AudioObjectGetPropertyData(
            tap_id,
            NonNull::from(&address),
            0,
            std::ptr::null(),
            NonNull::from(&mut size),
            NonNull::from(&mut asbd).cast(),
        )
    };
    if status != 0 {
        return Err(LiveError::audio(format!(
            "Failed to query CoreAudio tap format (OSStatus {status})"
        )));
    }
    let sample_rate = if asbd.mSampleRate.is_finite() && asbd.mSampleRate > 0.0 {
        asbd.mSampleRate.round() as u32
    } else {
        48000
    };
    Ok(TapFormat {
        sample_rate: sample_rate.max(1),
        channels: (asbd.mChannelsPerFrame as usize).max(1),
        is_float: (asbd.mFormatFlags & kAudioFormatFlagIsFloat) != 0,
        bits_per_channel: asbd.mBitsPerChannel,
        is_non_interleaved: (asbd.mFormatFlags & kAudioFormatFlagIsNonInterleaved) != 0,
    })
}

fn to_cfstring(cstr: &'static CStr) -> CFRetained<CFString> {
    unsafe {
        CFString::with_c_string(
            kCFAllocatorDefault,
            cstr.as_ptr(),
            0x08000100, /* kCFStringEncodingUTF8 */
        )
    }
    .unwrap()
}

fn default_output_device_uid() -> Option<objc2::rc::Retained<NSString>> {
    let default_addr = AudioObjectPropertyAddress {
        mSelector: kAudioHardwarePropertyDefaultOutputDevice,
        mScope: kAudioObjectPropertyScopeGlobal,
        mElement: kAudioObjectPropertyElementMain,
    };
    let mut device_id: AudioObjectID = kAudioObjectUnknown;
    let mut size = std::mem::size_of::<AudioObjectID>() as u32;
    let status = unsafe {
        AudioObjectGetPropertyData(
            kAudioObjectSystemObject as AudioObjectID,
            NonNull::from(&default_addr),
            0,
            std::ptr::null(),
            NonNull::from(&mut size),
            NonNull::from(&mut device_id).cast(),
        )
    };
    if status != 0 || device_id == kAudioObjectUnknown {
        return None;
    }

    let uid_addr = AudioObjectPropertyAddress {
        mSelector: kAudioDevicePropertyDeviceUID,
        mScope: kAudioObjectPropertyScopeGlobal,
        mElement: kAudioObjectPropertyElementMain,
    };
    let mut cf_uid: *mut c_void = std::ptr::null_mut();
    let mut uid_size = std::mem::size_of::<*mut c_void>() as u32;
    let status = unsafe {
        AudioObjectGetPropertyData(
            device_id,
            NonNull::from(&uid_addr),
            0,
            std::ptr::null(),
            NonNull::from(&mut uid_size),
            NonNull::from(&mut cf_uid).cast(),
        )
    };
    if status != 0 || cf_uid.is_null() {
        return None;
    }
    // AudioObjectGetPropertyData returns a +1 retained CFString.
    unsafe { objc2::rc::Retained::from_raw(cf_uid as *mut NSString) }
}

fn build_aggregate_device_properties(
    tap_uid: objc2::rc::Retained<NSString>,
    output_uid: Option<objc2::rc::Retained<NSString>>,
    agg_uid: &str,
    agg_name: &str,
) -> CFRetained<CFDictionary> {
    let tap_entry = unsafe {
        let dict = CFMutableDictionary::new(
            kCFAllocatorDefault,
            2,
            &kCFTypeDictionaryKeyCallBacks,
            &kCFTypeDictionaryValueCallBacks,
        )
        .unwrap();

        CFMutableDictionary::set_value(
            Some(dict.as_ref()),
            &*to_cfstring(kAudioSubTapUIDKey) as *const _ as *const c_void,
            &*tap_uid as *const _ as *const c_void,
        );
        CFMutableDictionary::set_value(
            Some(dict.as_ref()),
            &*to_cfstring(kAudioSubTapDriftCompensationKey) as *const _ as *const c_void,
            &*NSNumber::new_bool(true) as *const _ as *const c_void,
        );
        dict
    };
    let tap_entries = [tap_entry];
    let taps = unsafe {
        CFArray::new(
            kCFAllocatorDefault,
            tap_entries.as_ptr() as *mut *const c_void,
            tap_entries.len() as _,
            &kCFTypeArrayCallBacks,
        )
        .unwrap()
    };

    let sub_devices = output_uid.as_ref().map(|uid| unsafe {
        let sub_entry = CFMutableDictionary::new(
            kCFAllocatorDefault,
            1,
            &kCFTypeDictionaryKeyCallBacks,
            &kCFTypeDictionaryValueCallBacks,
        )
        .unwrap();
        CFMutableDictionary::set_value(
            Some(sub_entry.as_ref()),
            &*to_cfstring(kAudioSubDeviceUIDKey) as *const _ as *const c_void,
            &**uid as *const _ as *const c_void,
        );
        let list = [sub_entry];
        CFArray::new(
            kCFAllocatorDefault,
            list.as_ptr() as *mut *const c_void,
            list.len() as _,
            &kCFTypeArrayCallBacks,
        )
        .unwrap()
    });

    unsafe {
        let dict = CFMutableDictionary::new(
            kCFAllocatorDefault,
            0,
            &kCFTypeDictionaryKeyCallBacks,
            &kCFTypeDictionaryValueCallBacks,
        )
        .unwrap();

        CFMutableDictionary::set_value(
            Some(dict.as_ref()),
            &*to_cfstring(kAudioAggregateDeviceNameKey) as *const _ as *const c_void,
            &*CFString::from_str(agg_name) as *const _ as *const c_void,
        );
        CFMutableDictionary::set_value(
            Some(dict.as_ref()),
            &*to_cfstring(kAudioAggregateDeviceUIDKey) as *const _ as *const c_void,
            &*CFString::from_str(agg_uid) as *const _ as *const c_void,
        );
        CFMutableDictionary::set_value(
            Some(dict.as_ref()),
            &*to_cfstring(kAudioAggregateDeviceTapListKey) as *const _ as *const c_void,
            &*taps as *const _ as *const c_void,
        );
        CFMutableDictionary::set_value(
            Some(dict.as_ref()),
            &*to_cfstring(kAudioAggregateDeviceTapAutoStartKey) as *const _ as *const c_void,
            &*NSNumber::new_bool(true) as *const _ as *const c_void,
        );
        CFMutableDictionary::set_value(
            Some(dict.as_ref()),
            &*to_cfstring(kAudioAggregateDeviceIsPrivateKey) as *const _ as *const c_void,
            &*NSNumber::new_bool(true) as *const _ as *const c_void,
        );
        CFMutableDictionary::set_value(
            Some(dict.as_ref()),
            &*to_cfstring(kAudioAggregateDeviceIsStackedKey) as *const _ as *const c_void,
            &*NSNumber::new_bool(false) as *const _ as *const c_void,
        );
        if let (Some(uid), Some(sub_list)) = (output_uid.as_ref(), sub_devices.as_ref()) {
            CFMutableDictionary::set_value(
                Some(dict.as_ref()),
                &*to_cfstring(kAudioAggregateDeviceMainSubDeviceKey) as *const _ as *const c_void,
                &**uid as *const _ as *const c_void,
            );
            CFMutableDictionary::set_value(
                Some(dict.as_ref()),
                &*to_cfstring(kAudioAggregateDeviceClockDeviceKey) as *const _ as *const c_void,
                &**uid as *const _ as *const c_void,
            );
            CFMutableDictionary::set_value(
                Some(dict.as_ref()),
                &*to_cfstring(kAudioAggregateDeviceSubDeviceListKey) as *const _ as *const c_void,
                &**sub_list as *const _ as *const c_void,
            );
        }

        CFRetained::cast_unchecked::<CFDictionary>(dict)
    }
}

unsafe extern "C-unwind" fn io_proc(
    _in_device: AudioObjectID,
    _in_now: NonNull<AudioTimeStamp>,
    in_input_data: NonNull<AudioBufferList>,
    _in_input_time: NonNull<AudioTimeStamp>,
    _out_output_data: NonNull<AudioBufferList>,
    _in_output_time: NonNull<AudioTimeStamp>,
    in_client_data: *mut c_void,
) -> i32 {
    if in_client_data.is_null() {
        return 0;
    }
    let state = unsafe { &mut *(in_client_data as *mut TapCallbackState) };
    if state.stop_flag.load(Ordering::Relaxed) {
        return 0;
    }
    if state.pause_flag.load(Ordering::Relaxed) {
        state.level.store(0f32.to_bits(), Ordering::Relaxed);
        state.tap.reset();
        return 0;
    }

    let buffer_list = unsafe { in_input_data.as_ref() };
    let num_buffers = buffer_list.mNumberBuffers as usize;
    if num_buffers == 0 {
        return 0;
    }
    let buffers = unsafe { std::slice::from_raw_parts(buffer_list.mBuffers.as_ptr(), num_buffers) };
    let mut stack_slices: [&[u8]; 16] = [&[]; 16];
    let count = num_buffers.min(stack_slices.len());
    for (dst, buf) in stack_slices[..count].iter_mut().zip(buffers.iter()) {
        *dst = if buf.mData.is_null() || buf.mDataByteSize == 0 {
            &[]
        } else {
            unsafe {
                std::slice::from_raw_parts(buf.mData as *const u8, buf.mDataByteSize as usize)
            }
        };
    }

    downmix_buffers_to_mono(
        &stack_slices[..count],
        state.format,
        &mut state.mono_scratch,
    );

    state.callbacks = state.callbacks.saturating_add(1);
    if !state.mono_scratch.is_empty() {
        let mut sum_sq = 0.0f32;
        let mut frame_peak = 0.0f32;
        for &s in &state.mono_scratch {
            sum_sq += s * s;
            let a = s.abs();
            if a > frame_peak {
                frame_peak = a;
            }
        }
        if frame_peak > 0.0 {
            state.non_zero_callbacks = state.non_zero_callbacks.saturating_add(1);
            if frame_peak > state.peak {
                state.peak = frame_peak;
            }
        }
        let rms = (sum_sq / state.mono_scratch.len() as f32).sqrt();
        let normalized = (rms * 5.0).min(1.0);
        state.level.store(normalized.to_bits(), Ordering::Relaxed);
        state.tap.push(&state.mono_scratch);
        state.producer.push(&state.mono_scratch);
    }

    0
}

fn downmix_buffers_to_mono(buffers: &[&[u8]], format: TapFormat, out: &mut Vec<f32>) {
    out.clear();
    if buffers.is_empty() {
        return;
    }

    if format.is_float && format.bits_per_channel == 32 {
        if format.is_non_interleaved || buffers.len() > 1 {
            let frames = buffers.iter().map(|b| b.len() / 4).min().unwrap_or(0);
            if frames == 0 {
                return;
            }
            let inv_ch = 1.0 / buffers.len() as f32;
            out.reserve(frames);
            for frame in 0..frames {
                let offset = frame * 4;
                let mut sum = 0.0f32;
                for buf in buffers {
                    let bytes: [u8; 4] = [
                        buf[offset],
                        buf[offset + 1],
                        buf[offset + 2],
                        buf[offset + 3],
                    ];
                    sum += f32::from_ne_bytes(bytes);
                }
                out.push(sum * inv_ch);
            }
        } else {
            let buf = buffers[0];
            let channels = format.channels.max(1);
            let total_samples = buf.len() / 4;
            let frames = total_samples / channels;
            if frames == 0 {
                return;
            }
            let inv_ch = 1.0 / channels as f32;
            out.reserve(frames);
            for frame in 0..frames {
                let mut sum = 0.0f32;
                for ch in 0..channels {
                    let offset = (frame * channels + ch) * 4;
                    let bytes: [u8; 4] = [
                        buf[offset],
                        buf[offset + 1],
                        buf[offset + 2],
                        buf[offset + 3],
                    ];
                    sum += f32::from_ne_bytes(bytes);
                }
                out.push(sum * inv_ch);
            }
        }
        return;
    }

    if !format.is_float && format.bits_per_channel == 16 {
        let buf = buffers[0];
        let channels = format.channels.max(1);
        let frames = (buf.len() / 2) / channels;
        if frames == 0 {
            return;
        }
        let inv_ch = 1.0 / channels as f32;
        out.reserve(frames);
        for frame in 0..frames {
            let mut sum = 0.0f32;
            for ch in 0..channels {
                let offset = (frame * channels + ch) * 2;
                let sample = i16::from_ne_bytes([buf[offset], buf[offset + 1]]);
                sum += sample as f32 / i16::MAX as f32;
            }
            out.push(sum * inv_ch);
        }
        return;
    }

    if !format.is_float && format.bits_per_channel == 32 {
        let buf = buffers[0];
        let channels = format.channels.max(1);
        let frames = (buf.len() / 4) / channels;
        if frames == 0 {
            return;
        }
        let inv_ch = 1.0 / channels as f32;
        out.reserve(frames);
        for frame in 0..frames {
            let mut sum = 0.0f32;
            for ch in 0..channels {
                let offset = (frame * channels + ch) * 4;
                let sample = i32::from_ne_bytes([
                    buf[offset],
                    buf[offset + 1],
                    buf[offset + 2],
                    buf[offset + 3],
                ]);
                sum += sample as f32 / i32::MAX as f32;
            }
            out.push(sum * inv_ch);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn f32_bytes(samples: &[f32]) -> Vec<u8> {
        samples.iter().flat_map(|s| s.to_ne_bytes()).collect()
    }

    fn i16_bytes(samples: &[i16]) -> Vec<u8> {
        samples.iter().flat_map(|s| s.to_ne_bytes()).collect()
    }

    #[test]
    fn downmixes_interleaved_stereo_f32() {
        let raw = f32_bytes(&[0.5, -0.5, 0.2, 0.6, 1.0, 0.0]);
        let fmt = TapFormat {
            sample_rate: 48000,
            channels: 2,
            is_float: true,
            bits_per_channel: 32,
            is_non_interleaved: false,
        };
        let mut out = Vec::new();
        downmix_buffers_to_mono(&[&raw], fmt, &mut out);
        assert_eq!(out.len(), 3);
        assert!((out[0] - 0.0).abs() < 1e-6);
        assert!((out[1] - 0.4).abs() < 1e-6);
        assert!((out[2] - 0.5).abs() < 1e-6);
    }

    #[test]
    fn downmixes_non_interleaved_stereo_f32() {
        let left = f32_bytes(&[0.2, 0.8]);
        let right = f32_bytes(&[0.6, 0.0]);
        let fmt = TapFormat {
            sample_rate: 48000,
            channels: 2,
            is_float: true,
            bits_per_channel: 32,
            is_non_interleaved: true,
        };
        let mut out = Vec::new();
        downmix_buffers_to_mono(&[&left, &right], fmt, &mut out);
        assert_eq!(out.len(), 2);
        assert!((out[0] - 0.4).abs() < 1e-6);
        assert!((out[1] - 0.4).abs() < 1e-6);
    }

    #[test]
    fn downmixes_interleaved_stereo_i16() {
        let raw = i16_bytes(&[i16::MAX, 0, -i16::MAX, i16::MAX]);
        let fmt = TapFormat {
            sample_rate: 48000,
            channels: 2,
            is_float: false,
            bits_per_channel: 16,
            is_non_interleaved: false,
        };
        let mut out = Vec::new();
        downmix_buffers_to_mono(&[&raw], fmt, &mut out);
        assert_eq!(out.len(), 2);
        assert!((out[0] - 0.5).abs() < 1e-4);
        assert!((out[1] - 0.0).abs() < 1e-4);
    }

    #[test]
    fn handles_empty_buffers() {
        let fmt = TapFormat {
            sample_rate: 48000,
            channels: 2,
            is_float: true,
            bits_per_channel: 32,
            is_non_interleaved: false,
        };
        let mut out = vec![1.0, 2.0];
        downmix_buffers_to_mono(&[], fmt, &mut out);
        assert!(out.is_empty());

        out.push(1.0);
        downmix_buffers_to_mono(&[&[]], fmt, &mut out);
        assert!(out.is_empty());
    }
}
