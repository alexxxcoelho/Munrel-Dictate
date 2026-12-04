// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! Compute devices for transcription: the list of GPUs the engine can run on,
//! and the device preference setting.
//!
//! The list comes from ggml's own enumeration (`munrel_stt_v2::available_devices`),
//! so `index` is the value the device preference stores and the engine receives.
//! Empty when the build has no GPU backend.

/// One accelerator the host can offer as the transcription device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ComputeDeviceInfo {
    /// ggml's device index — the stored setting value (as a string).
    pub index: i32,
    /// On macOS the Metal device name (e.g. « Apple M3 Pro »).
    pub name: String,
    pub total_mb: Option<u64>,
    /// Integrated GPU: `total_mb` is shared system RAM, not VRAM.
    pub integrated: bool,
    /// The device `auto` resolves to right now.
    pub is_auto_choice: bool,
}

/// The GPUs transcription can run on (probes the runtime: call off the UI thread).
pub fn list_devices() -> Vec<ComputeDeviceInfo> {
    use munrel_stt_v2::{available_devices, resolve, DevicePreference};

    let devices = available_devices();
    let (_, auto_index) = resolve(&DevicePreference::Auto, &devices);
    devices
        .into_iter()
        .map(|device| ComputeDeviceInfo {
            is_auto_choice: device.index == auto_index,
            index: device.index,
            name: device.name,
            total_mb: device.total_mb,
            integrated: device.integrated,
        })
        .collect()
}

/// Applies the device preference (`auto`, `cpu` or a device index): the next
/// model load reads it, so switching needs no restart.
pub fn set_preference(value: &str) {
    munrel_stt_v2::set_preference(value);
}
