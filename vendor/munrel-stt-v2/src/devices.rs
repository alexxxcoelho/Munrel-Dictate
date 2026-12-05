// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! Compute-device selection for the transcribe.cpp runtimes.

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ComputeDevice {
    pub index: i32,
    pub name: String,
    pub total_mb: Option<u64>,
    /// An integrated GPU shares system RAM, so its `total_mb` is the host's
    /// memory, not VRAM — never a reason to prefer it over a discrete card.
    pub integrated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum DevicePreference {
    #[default]
    Auto,
    Cpu,
    Device(i32),
}

impl DevicePreference {
    pub fn parse(value: &str) -> Self {
        match value.trim().to_ascii_lowercase().as_str() {
            "cpu" => Self::Cpu,
            "auto" | "" => Self::Auto,
            other => other
                .parse::<i32>()
                .ok()
                .filter(|index| *index >= 0)
                .map_or(Self::Auto, Self::Device),
        }
    }

    pub fn as_config_value(&self) -> String {
        match self {
            Self::Auto => "auto".to_owned(),
            Self::Cpu => "cpu".to_owned(),
            Self::Device(index) => index.to_string(),
        }
    }
}

static PREFERENCE: std::sync::RwLock<DevicePreference> =
    std::sync::RwLock::new(DevicePreference::Auto);

pub fn set_preference(value: &str) {
    if let Ok(mut preference) = PREFERENCE.write() {
        *preference = DevicePreference::parse(value);
    }
}

pub fn preference() -> DevicePreference {
    PREFERENCE
        .read()
        .map(|value| value.clone())
        .unwrap_or_default()
}

#[cfg(any(
    feature = "transcribe-cpp-vulkan",
    feature = "transcribe-cpp-metal",
    feature = "transcribe-cpp-metal-static",
    feature = "transcribe-cpp-cpu"
))]
pub fn available_devices() -> Vec<ComputeDevice> {
    transcribe_cpp::devices()
        .into_iter()
        // CPU and host accelerators are not "the GPU the user picked"; listing
        // them would let automatic selection land on system RAM.
        .filter(|device| {
            matches!(
                device.device_type,
                transcribe_cpp::DeviceType::Gpu | transcribe_cpp::DeviceType::Igpu
            )
        })
        .map(|device| ComputeDevice {
            index: device.index.unwrap_or(0) as i32,
            name: if device.description.trim().is_empty() {
                device.name.clone()
            } else {
                device.description.clone()
            },
            total_mb: (device.memory_total > 0).then_some(device.memory_total / 1_048_576),
            integrated: device.device_type == transcribe_cpp::DeviceType::Igpu,
        })
        .collect()
}

#[cfg(not(any(
    feature = "transcribe-cpp-vulkan",
    feature = "transcribe-cpp-metal",
    feature = "transcribe-cpp-metal-static",
    feature = "transcribe-cpp-cpu"
)))]
pub fn available_devices() -> Vec<ComputeDevice> {
    Vec::new()
}

pub fn resolve(preference: &DevicePreference, devices: &[ComputeDevice]) -> (bool, i32) {
    if devices.is_empty() {
        return (false, 0);
    }
    match preference {
        DevicePreference::Cpu => (false, 0),
        DevicePreference::Device(index) if devices.iter().any(|device| device.index == *index) => {
            (true, *index)
        }
        _ => {
            // Mirrors transcribe.cpp's AUTO probe order (every discrete GPU
            // before any integrated one, each in registry order) so the
            // label for the automatic choice names the device the engine really loads
            // on. Memory is deliberately not a criterion: an iGPU reports
            // the host RAM as its capacity and would win against any card.
            let index = devices
                .iter()
                .min_by_key(|device| (device.integrated, device.index))
                .map_or(0, |device| device.index);
            (true, index)
        }
    }
}

/// The user's device preference as transcribe.cpp needs it.
///
/// transcribe.cpp takes the Device itself, so an explicit choice is honoured
/// exactly rather than reduced to a backend-specific index.
/// Returns `(prefer_gpu, device)`; `device` is `None` for Auto, for CPU, and
/// when the chosen index is gone.
#[cfg(any(
    feature = "transcribe-cpp-vulkan",
    feature = "transcribe-cpp-metal",
    feature = "transcribe-cpp-metal-static",
    feature = "transcribe-cpp-cpu"
))]
pub fn resolve_transcribe_cpp_device(
    preference: &DevicePreference,
) -> (bool, Option<transcribe_cpp::Device>) {
    let raw = transcribe_cpp::devices();
    let listed = available_devices();
    let (use_gpu, index) = resolve(preference, &listed);
    if !use_gpu {
        return (false, None);
    }
    let device = matches!(preference, DevicePreference::Device(_))
        .then(|| raw.into_iter().find(|d| d.index == Some(index as usize)))
        .flatten();
    (true, device)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn device(index: i32, name: &str, total_mb: u64, integrated: bool) -> ComputeDevice {
        ComputeDevice {
            index,
            name: name.into(),
            total_mb: Some(total_mb),
            integrated,
        }
    }

    #[test]
    fn automatic_selection_prefers_a_discrete_gpu_over_a_bigger_integrated_one() {
        // An integrated GPU advertises the shared system RAM as its capacity;
        // a discrete card must still win.
        let devices = vec![
            device(0, "AMD Radeon(TM) Graphics", 48_128, true),
            device(1, "AMD Radeon RX 7900 XT", 32_768, false),
        ];
        assert_eq!(resolve(&DevicePreference::Auto, &devices), (true, 1));
    }

    #[test]
    fn automatic_selection_follows_registry_order_like_transcribe_cpp() {
        let devices = vec![
            device(0, "Card A", 8_192, false),
            device(1, "Card B", 16_384, false),
        ];
        assert_eq!(resolve(&DevicePreference::Auto, &devices), (true, 0));
    }

    #[test]
    fn automatic_selection_falls_back_to_the_integrated_gpu_alone() {
        let devices = vec![device(0, "AMD Radeon(TM) Graphics", 48_128, true)];
        assert_eq!(resolve(&DevicePreference::Auto, &devices), (true, 0));
    }
}
