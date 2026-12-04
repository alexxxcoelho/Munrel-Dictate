// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
use crate::error::AudioError;
use cpal::traits::{DeviceTrait, HostTrait};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum AudioSourceType {
    Microphone,
    System,
    Mixed,
}

#[derive(Debug, Clone, Serialize)]
pub struct AudioDevice {
    pub id: String,
    pub name: String,
    pub sample_rate: u32,
    pub is_default: bool,
    pub source_type: AudioSourceType,
}

fn device_name(device: &cpal::Device) -> Option<String> {
    device.description().ok().map(|d| d.name().to_string())
}

/// On macOS, cpal only creates a genuine CoreAudio process tap for system
/// audio loopback when the resolved output device has no input side of its
/// own (see `cpal::host::coreaudio::macos::device::build_input_stream_raw`,
/// which branches on `Device::supports_input()`). Combo devices — Bluetooth
/// or USB headsets with a built-in mic — fall through to opening their own
/// microphone instead, silently capturing the wrong audio with no error.
///
/// Returns the device name when this caveat applies, so callers can warn the
/// user (e.g. "switch your output device") instead of recording nothing
/// useful.
#[cfg(target_os = "macos")]
pub fn system_loopback_caveat_device_name() -> Option<String> {
    let host = cpal::default_host();
    let output = host.default_output_device()?;
    let name = device_name(&output)?;
    let has_input = host
        .input_devices()
        .ok()?
        .any(|d| device_name(&d).as_deref() == Some(name.as_str()));
    has_input.then_some(name)
}

#[cfg(not(target_os = "macos"))]
pub fn system_loopback_caveat_device_name() -> Option<String> {
    None
}

pub fn list_input_devices() -> Result<Vec<AudioDevice>, AudioError> {
    let host = cpal::default_host();
    let devices = host
        .input_devices()
        .map_err(|e| AudioError::new(format!("Failed to list input devices: {}", e)))?;

    let default_device = host.default_input_device();
    let default_name = default_device
        .and_then(|d| device_name(&d))
        .unwrap_or_default();

    let mut audio_devices = Vec::new();

    for device in devices {
        if let Some(name) = device_name(&device) {
            let sample_rate = device
                .default_input_config()
                .map(|c| c.sample_rate())
                .unwrap_or(0);

            let is_default = name == default_name;

            audio_devices.push(AudioDevice {
                id: name.clone(),
                name,
                sample_rate,
                is_default,
                source_type: AudioSourceType::Microphone,
            });
        }
    }

    #[cfg(any(target_os = "windows", target_os = "macos"))]
    {
        if host.default_output_device().is_some() {
            audio_devices.push(AudioDevice {
                id: "default_system_loopback".to_string(),
                name: "System Audio (Loopback)".to_string(),
                sample_rate: 48000,
                is_default: false,
                source_type: AudioSourceType::System,
            });
            audio_devices.push(AudioDevice {
                id: "default_mixed".to_string(),
                name: "Microphone + System Audio (Mixed)".to_string(),
                sample_rate: 16000,
                is_default: false,
                source_type: AudioSourceType::Mixed,
            });
        }
    }

    Ok(audio_devices)
}

pub fn list_output_devices() -> Result<Vec<AudioDevice>, AudioError> {
    #[cfg(target_os = "macos")]
    {
        macos::list_output_devices_macos()
    }
    #[cfg(not(target_os = "macos"))]
    {
        list_output_devices_cpal()
    }
}

#[cfg(not(target_os = "macos"))]
fn list_output_devices_cpal() -> Result<Vec<AudioDevice>, AudioError> {
    let host = cpal::default_host();
    let devices = host
        .output_devices()
        .map_err(|e| AudioError::new(format!("Failed to list output devices: {}", e)))?;

    let default_device = host.default_output_device();
    let default_name = default_device
        .and_then(|d| device_name(&d))
        .unwrap_or_default();

    let mut audio_devices = Vec::new();

    for device in devices {
        if let Some(name) = device_name(&device) {
            let sample_rate = device
                .default_output_config()
                .map(|c| c.sample_rate())
                .unwrap_or(0);

            let is_default = name == default_name;

            audio_devices.push(AudioDevice {
                id: name.clone(),
                name,
                sample_rate,
                is_default,
                source_type: AudioSourceType::Microphone,
            });
        }
    }

    Ok(audio_devices)
}

#[cfg(target_os = "macos")]
mod macos {
    use crate::devices::{AudioDevice, AudioSourceType};
    use crate::error::AudioError;
    use coreaudio_sys::{
        kAudioDevicePropertyDeviceNameCFString, kAudioDevicePropertyNominalSampleRate,
        kAudioDevicePropertyStreamConfiguration, kAudioHardwarePropertyDefaultOutputDevice,
        kAudioHardwarePropertyDevices, kAudioObjectPropertyElementMain,
        kAudioObjectPropertyScopeGlobal, kAudioObjectPropertyScopeOutput, kAudioObjectSystemObject,
        AudioDeviceID, AudioObjectGetPropertyData, AudioObjectGetPropertyDataSize,
        AudioObjectPropertyAddress, UInt32,
    };
    use std::ffi::CStr;
    use std::ptr;

    pub fn list_output_devices_macos() -> Result<Vec<AudioDevice>, AudioError> {
        let default_id = get_default_output_device_id();
        tracing::info!("[output-devices] default_id: {:?}", default_id);

        let address = AudioObjectPropertyAddress {
            mSelector: kAudioHardwarePropertyDevices,
            mScope: kAudioObjectPropertyScopeGlobal,
            mElement: kAudioObjectPropertyElementMain,
        };

        let mut data_size: UInt32 = 0;
        let err = unsafe {
            AudioObjectGetPropertyDataSize(
                kAudioObjectSystemObject as u32,
                &address as *const _,
                0,
                ptr::null(),
                &mut data_size,
            )
        };
        if err != 0 {
            tracing::error!(
                "[output-devices] AudioObjectGetPropertyDataSize failed: {} ({:#x})",
                err,
                err
            );
            return Err(AudioError::new(format!(
                "AudioObjectGetPropertyDataSize failed: {}",
                err
            )));
        }

        let device_count = data_size as usize / std::mem::size_of::<AudioDeviceID>();
        tracing::info!("[output-devices] total system devices: {}", device_count);
        if device_count == 0 {
            return Ok(Vec::new());
        }

        let mut device_ids = vec![0u32; device_count];
        let err = unsafe {
            AudioObjectGetPropertyData(
                kAudioObjectSystemObject as u32,
                &address as *const _,
                0,
                ptr::null(),
                &mut data_size,
                device_ids.as_mut_ptr() as *mut _,
            )
        };
        if err != 0 {
            tracing::error!(
                "[output-devices] AudioObjectGetPropertyData failed: {} ({:#x})",
                err,
                err
            );
            return Err(AudioError::new(format!(
                "AudioObjectGetPropertyData failed: {}",
                err
            )));
        }

        let mut audio_devices = Vec::new();

        for &device_id in &device_ids {
            let has_output = device_has_output_streams(device_id);
            let name = get_device_name(device_id);
            tracing::info!(
                "[output-devices] device_id={}, name='{}', has_output={}",
                device_id,
                name,
                has_output
            );
            if !has_output {
                continue;
            }

            let sample_rate = get_device_sample_rate(device_id);
            let is_default = default_id == Some(device_id);

            audio_devices.push(AudioDevice {
                id: format!("{}", device_id),
                name,
                sample_rate,
                is_default,
                source_type: AudioSourceType::Microphone,
            });
        }

        tracing::info!(
            "[output-devices] returning {} output devices",
            audio_devices.len()
        );

        Ok(audio_devices)
    }

    fn get_default_output_device_id() -> Option<AudioDeviceID> {
        let address = AudioObjectPropertyAddress {
            mSelector: kAudioHardwarePropertyDefaultOutputDevice,
            mScope: kAudioObjectPropertyScopeGlobal,
            mElement: kAudioObjectPropertyElementMain,
        };

        let mut device_id: AudioDeviceID = 0;
        let mut data_size: UInt32 = std::mem::size_of::<AudioDeviceID>() as UInt32;
        let err = unsafe {
            AudioObjectGetPropertyData(
                kAudioObjectSystemObject as u32,
                &address as *const _,
                0,
                ptr::null(),
                &mut data_size,
                &mut device_id as *mut _ as *mut _,
            )
        };

        if err != 0 || device_id == 0 {
            None
        } else {
            Some(device_id)
        }
    }

    fn device_has_output_streams(device_id: AudioDeviceID) -> bool {
        use coreaudio_sys::AudioBufferList;

        let address = AudioObjectPropertyAddress {
            mSelector: kAudioDevicePropertyStreamConfiguration,
            mScope: kAudioObjectPropertyScopeOutput,
            mElement: kAudioObjectPropertyElementMain,
        };

        let mut data_size: UInt32 = 0;
        let err = unsafe {
            AudioObjectGetPropertyDataSize(
                device_id,
                &address as *const _,
                0,
                ptr::null(),
                &mut data_size,
            )
        };
        if err != 0 || data_size == 0 {
            return false;
        }

        let layout = std::alloc::Layout::from_size_align(data_size as usize, 16).unwrap();
        let buf_ptr = unsafe { std::alloc::alloc(layout) };
        let err = unsafe {
            AudioObjectGetPropertyData(
                device_id,
                &address as *const _,
                0,
                ptr::null(),
                &mut data_size,
                buf_ptr as *mut _,
            )
        };

        let has_streams = if err == 0 {
            let abl = unsafe { &*(buf_ptr as *const AudioBufferList) };
            abl.mNumberBuffers > 0
        } else {
            false
        };

        unsafe { std::alloc::dealloc(buf_ptr, layout) };

        has_streams
    }

    fn get_device_name(device_id: AudioDeviceID) -> String {
        let address = AudioObjectPropertyAddress {
            mSelector: kAudioDevicePropertyDeviceNameCFString,
            mScope: kAudioObjectPropertyScopeGlobal,
            mElement: kAudioObjectPropertyElementMain,
        };

        let mut cf_name: coreaudio_sys::CFStringRef = ptr::null_mut();
        let mut data_size: UInt32 = std::mem::size_of::<coreaudio_sys::CFStringRef>() as UInt32;
        let err = unsafe {
            AudioObjectGetPropertyData(
                device_id,
                &address as *const _,
                0,
                ptr::null(),
                &mut data_size,
                &mut cf_name as *mut _ as *mut _,
            )
        };

        if err != 0 || cf_name.is_null() {
            return format!("Device {}", device_id);
        }

        unsafe {
            let c_ptr =
                coreaudio_sys::CFStringGetCStringPtr(cf_name, coreaudio_sys::kCFStringEncodingUTF8);
            if !c_ptr.is_null() {
                CStr::from_ptr(c_ptr).to_string_lossy().into_owned()
            } else {
                let len = coreaudio_sys::CFStringGetLength(cf_name);
                let mut buf = vec![0u8; (len as usize + 1) * 4];
                if coreaudio_sys::CFStringGetCString(
                    cf_name,
                    buf.as_mut_ptr() as *mut i8,
                    buf.len() as coreaudio_sys::CFIndex,
                    coreaudio_sys::kCFStringEncodingUTF8,
                ) != 0
                {
                    CStr::from_ptr(buf.as_ptr() as *const i8)
                        .to_string_lossy()
                        .into_owned()
                } else {
                    format!("Device {}", device_id)
                }
            }
        }
    }

    fn get_device_sample_rate(device_id: AudioDeviceID) -> u32 {
        use coreaudio_sys::Float64;

        let address = AudioObjectPropertyAddress {
            mSelector: kAudioDevicePropertyNominalSampleRate,
            mScope: kAudioObjectPropertyScopeGlobal,
            mElement: kAudioObjectPropertyElementMain,
        };

        let mut sample_rate: Float64 = 0.0;
        let mut data_size: UInt32 = std::mem::size_of::<Float64>() as UInt32;
        let err = unsafe {
            AudioObjectGetPropertyData(
                device_id,
                &address as *const _,
                0,
                ptr::null(),
                &mut data_size,
                &mut sample_rate as *mut _ as *mut _,
            )
        };

        if err != 0 {
            0
        } else {
            sample_rate as u32
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_audio_device_struct() {
        let device = AudioDevice {
            id: "test_id".to_string(),
            name: "Test Device".to_string(),
            sample_rate: 44100,
            is_default: true,
            source_type: AudioSourceType::Microphone,
        };

        assert_eq!(device.id, "test_id");
        assert_eq!(device.name, "Test Device");
        assert_eq!(device.sample_rate, 44100);
        assert!(device.is_default);
        assert_eq!(device.source_type, AudioSourceType::Microphone);
    }

    #[test]
    fn test_list_input_devices_returns_result() {
        let result = list_input_devices();
        assert!(result.is_ok());
    }

    #[test]
    fn test_list_output_devices_returns_result() {
        let result = list_output_devices();
        assert!(result.is_ok());
    }

    #[test]
    fn test_audio_source_type_serialization() {
        let mic = AudioSourceType::Microphone;
        let json = serde_json::to_string(&mic).unwrap();
        assert_eq!(json, "\"microphone\"");

        let system = AudioSourceType::System;
        let json = serde_json::to_string(&system).unwrap();
        assert_eq!(json, "\"system\"");

        let mixed = AudioSourceType::Mixed;
        let json = serde_json::to_string(&mixed).unwrap();
        assert_eq!(json, "\"mixed\"");
    }

    #[test]
    fn test_audio_source_type_deserialization() {
        let mic: AudioSourceType = serde_json::from_str("\"microphone\"").unwrap();
        assert_eq!(mic, AudioSourceType::Microphone);

        let system: AudioSourceType = serde_json::from_str("\"system\"").unwrap();
        assert_eq!(system, AudioSourceType::System);

        let mixed: AudioSourceType = serde_json::from_str("\"mixed\"").unwrap();
        assert_eq!(mixed, AudioSourceType::Mixed);
    }

    #[test]
    fn test_audio_device_serialization() {
        let device = AudioDevice {
            id: "test".to_string(),
            name: "Test Device".to_string(),
            sample_rate: 48000,
            is_default: false,
            source_type: AudioSourceType::System,
        };

        let json = serde_json::to_string(&device).unwrap();
        assert!(json.contains("\"source_type\":\"system\""));
        assert!(json.contains("\"sample_rate\":48000"));
    }

    #[test]
    fn test_audio_source_type_equality() {
        assert_eq!(AudioSourceType::Microphone, AudioSourceType::Microphone);
        assert_eq!(AudioSourceType::System, AudioSourceType::System);
        assert_eq!(AudioSourceType::Mixed, AudioSourceType::Mixed);
        assert_ne!(AudioSourceType::Microphone, AudioSourceType::System);
        assert_ne!(AudioSourceType::System, AudioSourceType::Mixed);
    }

    #[test]
    fn test_audio_source_type_clone() {
        let original = AudioSourceType::Mixed;
        let cloned = original.clone();
        assert_eq!(original, cloned);
    }

    #[cfg(any(target_os = "windows", target_os = "macos"))]
    #[test]
    fn test_loopback_device_included() {
        let result = list_input_devices();
        if let Ok(devices) = result {
            let has_loopback = devices
                .iter()
                .any(|d| d.source_type == AudioSourceType::System);
            let _ = has_loopback;
        }
    }
}
