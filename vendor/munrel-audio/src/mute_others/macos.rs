// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! macOS: mute the default output device (Core Audio `kAudioDevicePropertyMute`
//! on the output scope). There is no public per-application volume, so this
//! is the closest a normal app can get; the target id is the device UID so a
//! restore after a crash still finds it when the default changed meanwhile.

use super::{Mixer, Target};
use crate::error::AudioError;
use coreaudio_sys::{
    kAudioDevicePropertyDeviceUID, kAudioDevicePropertyMute,
    kAudioHardwarePropertyDefaultOutputDevice, kAudioHardwarePropertyTranslateUIDToDevice,
    kAudioObjectPropertyElementMain, kAudioObjectPropertyScopeGlobal,
    kAudioObjectPropertyScopeOutput, kAudioObjectSystemObject, AudioDeviceID,
    AudioObjectGetPropertyData, AudioObjectHasProperty, AudioObjectIsPropertySettable,
    AudioObjectPropertyAddress, AudioObjectSetPropertyData, Boolean, CFStringRef, UInt32,
};
use std::os::raw::c_void;

pub struct DefaultOutput;

fn address(selector: u32, scope: u32) -> AudioObjectPropertyAddress {
    AudioObjectPropertyAddress {
        mSelector: selector,
        mScope: scope,
        mElement: kAudioObjectPropertyElementMain,
    }
}

fn default_output() -> Result<AudioDeviceID, AudioError> {
    let address = address(
        kAudioHardwarePropertyDefaultOutputDevice,
        kAudioObjectPropertyScopeGlobal,
    );
    let mut device: AudioDeviceID = 0;
    let mut size = std::mem::size_of::<AudioDeviceID>() as UInt32;
    // SAFETY: the out pointer is a live AudioDeviceID of the size passed.
    let status = unsafe {
        AudioObjectGetPropertyData(
            kAudioObjectSystemObject as u32,
            &address,
            0,
            std::ptr::null(),
            &mut size,
            &mut device as *mut AudioDeviceID as *mut c_void,
        )
    };
    if status != 0 || device == 0 {
        return Err(AudioError::new(format!(
            "no default output device ({status})"
        )));
    }
    Ok(device)
}

fn device_uid(device: AudioDeviceID) -> Option<String> {
    let address = address(
        kAudioDevicePropertyDeviceUID,
        kAudioObjectPropertyScopeGlobal,
    );
    let mut uid: CFStringRef = std::ptr::null();
    let mut size = std::mem::size_of::<CFStringRef>() as UInt32;
    // SAFETY: Core Audio writes a retained CFStringRef into `uid`.
    let status = unsafe {
        AudioObjectGetPropertyData(
            device,
            &address,
            0,
            std::ptr::null(),
            &mut size,
            &mut uid as *mut CFStringRef as *mut c_void,
        )
    };
    if status != 0 || uid.is_null() {
        return None;
    }
    let text = cf_string(uid);
    // SAFETY: the property returns a +1 reference.
    unsafe { coreaudio_sys::CFRelease(uid as *const c_void) };
    text
}

fn cf_string(value: CFStringRef) -> Option<String> {
    use coreaudio_sys::{
        kCFStringEncodingUTF8, CFStringGetCString, CFStringGetLength,
        CFStringGetMaximumSizeForEncoding,
    };
    // SAFETY: `value` is a live CFString; the buffer is sized by Core Foundation.
    unsafe {
        let length = CFStringGetLength(value);
        let capacity = CFStringGetMaximumSizeForEncoding(length, kCFStringEncodingUTF8) + 1;
        let mut buffer = vec![0u8; capacity.max(1) as usize];
        if CFStringGetCString(
            value,
            buffer.as_mut_ptr() as *mut _,
            capacity,
            kCFStringEncodingUTF8,
        ) == 0
        {
            return None;
        }
        let end = buffer.iter().position(|b| *b == 0).unwrap_or(buffer.len());
        String::from_utf8(buffer[..end].to_vec()).ok()
    }
}

fn device_for_uid(uid: &str) -> Option<AudioDeviceID> {
    let current = default_output().ok()?;
    if device_uid(current).as_deref() == Some(uid) {
        return Some(current);
    }
    // Not the default any more: ask Core Audio for the device by UID.
    let address = address(
        kAudioHardwarePropertyTranslateUIDToDevice,
        kAudioObjectPropertyScopeGlobal,
    );
    let uid_ref = cf_from_str(uid)?;
    let mut device: AudioDeviceID = 0;
    let mut size = std::mem::size_of::<AudioDeviceID>() as UInt32;
    // SAFETY: the qualifier is a CFStringRef of the size passed.
    let status = unsafe {
        AudioObjectGetPropertyData(
            kAudioObjectSystemObject as u32,
            &address,
            std::mem::size_of::<CFStringRef>() as UInt32,
            &uid_ref as *const CFStringRef as *const c_void,
            &mut size,
            &mut device as *mut AudioDeviceID as *mut c_void,
        )
    };
    // SAFETY: created below with a +1 reference.
    unsafe { coreaudio_sys::CFRelease(uid_ref as *const c_void) };
    (status == 0 && device != 0).then_some(device)
}

fn cf_from_str(text: &str) -> Option<CFStringRef> {
    use coreaudio_sys::{kCFAllocatorDefault, kCFStringEncodingUTF8, CFStringCreateWithBytes};
    // SAFETY: the bytes outlive the call; Core Foundation copies them.
    let value = unsafe {
        CFStringCreateWithBytes(
            kCFAllocatorDefault,
            text.as_ptr(),
            text.len() as _,
            kCFStringEncodingUTF8,
            0,
        )
    };
    (!value.is_null()).then_some(value)
}

fn mute_address() -> AudioObjectPropertyAddress {
    address(kAudioDevicePropertyMute, kAudioObjectPropertyScopeOutput)
}

fn can_mute(device: AudioDeviceID) -> bool {
    let address = mute_address();
    let mut settable: Boolean = 0;
    // SAFETY: plain property queries on a device id.
    unsafe {
        AudioObjectHasProperty(device, &address) != 0
            && AudioObjectIsPropertySettable(device, &address, &mut settable) == 0
            && settable != 0
    }
}

fn read_mute(device: AudioDeviceID) -> Result<bool, AudioError> {
    let address = mute_address();
    let mut value: UInt32 = 0;
    let mut size = std::mem::size_of::<UInt32>() as UInt32;
    // SAFETY: the out pointer is a live UInt32 of the size passed.
    let status = unsafe {
        AudioObjectGetPropertyData(
            device,
            &address,
            0,
            std::ptr::null(),
            &mut size,
            &mut value as *mut UInt32 as *mut c_void,
        )
    };
    if status != 0 {
        return Err(AudioError::new(format!(
            "cannot read output mute ({status})"
        )));
    }
    Ok(value != 0)
}

impl Mixer for DefaultOutput {
    fn targets(&self) -> Result<Vec<Target>, AudioError> {
        let device = default_output()?;
        if !can_mute(device) {
            // HDMI and some USB outputs have no mute control: nothing to do.
            return Ok(Vec::new());
        }
        let Some(id) = device_uid(device) else {
            return Ok(Vec::new());
        };
        Ok(vec![Target {
            id,
            muted: read_mute(device)?,
        }])
    }

    fn set_muted(&self, id: &str, muted: bool) -> Result<(), AudioError> {
        let device = device_for_uid(id).ok_or_else(|| AudioError::new("output device gone"))?;
        let address = mute_address();
        let value: UInt32 = muted as UInt32;
        // SAFETY: the input pointer is a live UInt32 of the size passed.
        let status = unsafe {
            AudioObjectSetPropertyData(
                device,
                &address,
                0,
                std::ptr::null(),
                std::mem::size_of::<UInt32>() as UInt32,
                &value as *const UInt32 as *const c_void,
            )
        };
        if status != 0 {
            return Err(AudioError::new(format!(
                "cannot set output mute ({status})"
            )));
        }
        Ok(())
    }
}
