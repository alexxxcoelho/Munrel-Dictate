// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! Windows Core Audio implementation of capture-endpoint volume.
//!
//! `IMMDeviceEnumerator` -> `IMMDevice` -> `IAudioEndpointVolume`. Pure COM
//! through `windows-rs`, with no native linking to add to the build.

use super::EndpointVolume;
use crate::error::AudioError;
use windows::core::PCWSTR;
use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
use windows::Win32::Media::Audio::Endpoints::IAudioEndpointVolume;
use windows::Win32::Media::Audio::{eCapture, eConsole, IMMDeviceEnumerator, MMDeviceEnumerator};
use windows::Win32::System::Com::StructuredStorage::PropVariantToStringAlloc;
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CLSCTX_ALL, COINIT_APARTMENTTHREADED, STGM_READ,
};

/// Initialise COM for this thread, tolerating an existing apartment.
///
/// `RPC_E_CHANGED_MODE` means the thread is already initialised in the other
/// apartment model — harmless here, since every call below is apartment
/// agnostic. Treating it as fatal would make this module unusable inside a
/// host that already called `CoInitializeEx` (i.e. any Tauri app).
fn ensure_com() {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
    }
}

fn friendly_name(device: &windows::Win32::Media::Audio::IMMDevice) -> String {
    unsafe {
        let Ok(store) = device.OpenPropertyStore(STGM_READ) else {
            return String::new();
        };
        let Ok(value) = store.GetValue(&PKEY_Device_FriendlyName) else {
            return String::new();
        };
        match PropVariantToStringAlloc(&value) {
            Ok(pwstr) => {
                let s = pwstr.to_string().unwrap_or_default();
                windows::Win32::System::Com::CoTaskMemFree(Some(pwstr.0 as *const _));
                s
            }
            Err(_) => String::new(),
        }
    }
}

fn open() -> Result<
    (
        windows::Win32::Media::Audio::IMMDevice,
        IAudioEndpointVolume,
    ),
    AudioError,
> {
    ensure_com();
    unsafe {
        let enumerator: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
                .map_err(|e| AudioError::new(format!("MMDeviceEnumerator unavailable: {e}")))?;
        let device = enumerator
            .GetDefaultAudioEndpoint(eCapture, eConsole)
            .map_err(|e| AudioError::new(format!("no default capture endpoint: {e}")))?;
        let volume: IAudioEndpointVolume = device
            .Activate(CLSCTX_ALL, None)
            .map_err(|e| AudioError::new(format!("IAudioEndpointVolume unavailable: {e}")))?;
        Ok((device, volume))
    }
}

fn snapshot(
    device: &windows::Win32::Media::Audio::IMMDevice,
    volume: &IAudioEndpointVolume,
) -> Result<EndpointVolume, AudioError> {
    unsafe {
        let endpoint_id = device
            .GetId()
            .map_err(|e| AudioError::new(format!("cannot read endpoint id: {e}")))
            .and_then(|id| {
                let s = PCWSTR(id.0).to_string().unwrap_or_default();
                windows::Win32::System::Com::CoTaskMemFree(Some(id.0 as *const _));
                Ok(s)
            })?;
        let scalar = volume
            .GetMasterVolumeLevelScalar()
            .map_err(|e| AudioError::new(format!("cannot read level: {e}")))?;
        let level_db = volume
            .GetMasterVolumeLevel()
            .map_err(|e| AudioError::new(format!("cannot read level (dB): {e}")))?;
        let mut min_db = 0.0f32;
        let mut max_db = 0.0f32;
        let mut increment_db = 0.0f32;
        volume
            .GetVolumeRange(&mut min_db, &mut max_db, &mut increment_db)
            .map_err(|e| AudioError::new(format!("cannot read volume range: {e}")))?;
        let hardware_support = volume
            .QueryHardwareSupport()
            .map_err(|e| AudioError::new(format!("cannot query hardware support: {e}")))?;

        Ok(EndpointVolume {
            endpoint_id,
            friendly_name: friendly_name(device),
            scalar,
            level_db,
            min_db,
            max_db,
            increment_db,
            hardware_support,
        })
    }
}

/// Read the default capture endpoint's level. Never mutates anything.
pub fn read_default_capture() -> Result<EndpointVolume, AudioError> {
    let (device, volume) = open()?;
    snapshot(&device, &volume)
}

/// Set the default capture endpoint's level and return the resulting state.
///
/// Callers must have persisted a [`super::RestorePoint`] first — this
/// function deliberately does not do it for them, because the save has to be
/// durable *before* the change and a helper that did both would hide that
/// ordering.
pub fn set_default_capture_scalar(scalar: f32) -> Result<EndpointVolume, AudioError> {
    let (device, volume) = open()?;
    unsafe {
        // The event-context GUID identifies which client caused the change so
        // it can ignore its own notification. We register no callback, so a
        // null pointer is correct — the parameter is `*const GUID`, not an
        // `Option`, in this binding.
        volume
            .SetMasterVolumeLevelScalar(scalar.clamp(0.0, 1.0), std::ptr::null())
            .map_err(|e| AudioError::new(format!("cannot set level: {e}")))?;
    }
    snapshot(&device, &volume)
}
