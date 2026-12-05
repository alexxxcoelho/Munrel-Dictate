// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! Which GPU `llama-server` must run on.
//!
//! Without `--device`, llama.cpp splits the layers over **every** device it
//! sees, proportionally to free memory. On a machine with a discrete card and
//! an integrated GPU that is the wrong default: the iGPU reports its shared
//! system RAM as "memory" (often more than the discrete card's own VRAM), takes
//! the larger share, and generation silently drops
//! to a few tokens per second with no error anywhere.
//!
//! `llama-server --list-devices` says nothing about integrated vs discrete, so
//! the decision joins two sources by adapter name: llama's device list (the id
//! to pass) and the OS's **dedicated** video memory (the real discriminator —
//! an iGPU reserves a sliver, a discrete card its whole VRAM).
//!
//! The choice is deliberately conservative. Anything ambiguous (one device, a
//! tie, an adapter the OS did not report) returns `None`, and the caller keeps
//! llama.cpp's own default: exactly the behaviour before this module existed.

use munrel_paths::process::NoConsole;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

/// One entry of `llama-server --list-devices`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LlamaDevice {
    /// The value `--device` takes, e.g. `Vulkan0`.
    pub id: String,
    pub name: String,
    pub total_mib: u64,
    pub free_mib: u64,
}

/// One display adapter as the OS reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdapterMemory {
    pub name: String,
    /// Dedicated video memory — not shared system RAM.
    pub dedicated_bytes: u64,
}

/// Parse the output of `llama-server --list-devices`:
///
/// ```text
/// Available devices:
///   Vulkan0: AMD Radeon RX 7900 XT (32624 MiB, 31707 MiB free)
///   Vulkan1: AMD Radeon(TM) Graphics (48549 MiB, 46121 MiB free)
/// ```
///
/// Lines that do not have that shape (the header, log noise) are skipped.
pub fn parse_device_list(text: &str) -> Vec<LlamaDevice> {
    text.lines().filter_map(parse_device_line).collect()
}

fn parse_device_line(line: &str) -> Option<LlamaDevice> {
    let line = line.trim();
    let (id, rest) = line.split_once(": ")?;
    if id.is_empty() || id.contains(char::is_whitespace) {
        return None;
    }
    // The memory block is the LAST parenthesis: names carry their own, as in
    // "AMD Radeon(TM) Graphics".
    let open = rest.rfind(" (")?;
    let name = rest[..open].trim();
    let memory = rest[open + 2..].strip_suffix(')')?;
    let (total, free) = memory.split_once(", ")?;
    let total_mib = total.strip_suffix(" MiB")?.trim().parse().ok()?;
    let free_mib = free.strip_suffix(" MiB free")?.trim().parse().ok()?;
    if name.is_empty() {
        return None;
    }
    Some(LlamaDevice {
        id: id.to_string(),
        name: name.to_string(),
        total_mib,
        free_mib,
    })
}

/// Lower-case alphanumerics only, trademark marks dropped, so "AMD Radeon(TM)
/// Graphics" and "AMD Radeon Graphics" compare equal.
fn normalize(name: &str) -> String {
    name.to_lowercase()
        .replace("(tm)", "")
        .replace("(r)", "")
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .collect()
}

fn names_match(a: &str, b: &str) -> bool {
    let (a, b) = (normalize(a), normalize(b));
    !a.is_empty() && !b.is_empty() && (a == b || a.contains(&b) || b.contains(&a))
}

/// Dedicated memory of the adapter the OS knows under `name`, if any.
fn dedicated_for(name: &str, adapters: &[AdapterMemory]) -> Option<u64> {
    adapters
        .iter()
        .filter(|adapter| names_match(name, &adapter.name))
        .map(|adapter| adapter.dedicated_bytes)
        .max()
}

/// The `--device` value to pin, or `None` to leave llama.cpp's default.
///
/// Pins the device with strictly the most dedicated memory, and only when
/// every listed device could be matched to an adapter: an unmatched device
/// might be the better one, and a wrong pin is worse than the default.
pub fn choose_device(devices: &[LlamaDevice], adapters: &[AdapterMemory]) -> Option<String> {
    if devices.len() < 2 {
        return None;
    }
    let mut scored = Vec::with_capacity(devices.len());
    for device in devices {
        scored.push((device, dedicated_for(&device.name, adapters)?));
    }
    scored.sort_by_key(|scored| std::cmp::Reverse(scored.1));
    let (best, best_bytes) = scored[0];
    let second_bytes = scored[1].1;
    (best_bytes > second_bytes).then(|| best.id.clone())
}

/// Dedicated video memory of the adapter called `name`, from the OS — the
/// figure WMI's 32-bit `AdapterRAM` cannot give (it caps at 4 GiB). `None`
/// when the OS has no such adapter or the platform has no probe.
pub fn dedicated_memory_bytes(name: &str) -> Option<u64> {
    dedicated_for(name, &system_adapters()).filter(|bytes| *bytes > 0)
}

/// The device to pass as `--device` for the `llama-server` at `server_path`,
/// worked out once per process. `None` keeps llama.cpp's default.
pub fn auto_device(server_path: &Path) -> Option<String> {
    static CHOICE: OnceLock<Option<String>> = OnceLock::new();
    CHOICE
        .get_or_init(|| {
            let Some(devices) = list_devices(server_path) else {
                tracing::warn!("[scribe] could not list llama-server devices; default GPU selection");
                return None;
            };
            let adapters = system_adapters();
            let choice = choose_device(&devices, &adapters);
            match &choice {
                Some(id) => tracing::info!(device = %id, "[scribe] pinned llama-server to the dedicated GPU"),
                None => tracing::info!(
                    devices = devices.len(),
                    "[scribe] no unambiguous dedicated GPU; default GPU selection"
                ),
            }
            choice
        })
        .clone()
}

/// Run `llama-server --list-devices`. Bounded: a stuck driver must not stall
/// Scribe's start-up.
fn list_devices(server_path: &Path) -> Option<Vec<LlamaDevice>> {
    const TIMEOUT: Duration = Duration::from_secs(15);
    let mut command = Command::new(server_path);
    command
        .arg("--list-devices")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    command.no_console();
    let mut child = command.spawn().ok()?;
    let started = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if started.elapsed() < TIMEOUT => {
                std::thread::sleep(Duration::from_millis(50))
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
    // The listing is a few lines: far below a pipe buffer, so the child has
    // exited without ever blocking on a full pipe.
    let output = child.wait_with_output().ok()?;
    let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
    text.push('\n');
    text.push_str(&String::from_utf8_lossy(&output.stderr));
    Some(parse_device_list(&text))
}

#[cfg(windows)]
fn system_adapters() -> Vec<AdapterMemory> {
    use windows_sys::Win32::Foundation::ERROR_SUCCESS;
    use windows_sys::Win32::System::Registry::{
        RegCloseKey, RegEnumKeyExW, RegOpenKeyExW, RegQueryValueExW, HKEY, HKEY_LOCAL_MACHINE,
        KEY_READ,
    };

    // The "Display adapters" device class. Each numbered child is one adapter;
    // the driver stores its 64-bit dedicated memory in `HardwareInformation.qwMemorySize`.
    const CLASS: &str =
        r"SYSTEM\CurrentControlSet\Control\Class\{4d36e968-e325-11ce-bfc1-08002be10318}";
    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(Some(0)).collect()
    }

    let mut adapters = Vec::new();
    // SAFETY: plain registry reads. Every buffer is local and sized to the
    // length passed alongside it, and every opened key is closed.
    unsafe {
        let mut class_key: HKEY = std::mem::zeroed();
        if RegOpenKeyExW(
            HKEY_LOCAL_MACHINE,
            wide(CLASS).as_ptr(),
            0,
            KEY_READ,
            &mut class_key,
        ) != ERROR_SUCCESS
        {
            return adapters;
        }
        let mut index = 0u32;
        loop {
            let mut name = [0u16; 256];
            let mut name_len = name.len() as u32;
            let status = RegEnumKeyExW(
                class_key,
                index,
                name.as_mut_ptr(),
                &mut name_len,
                std::ptr::null(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            );
            if status != ERROR_SUCCESS {
                break;
            }
            index += 1;
            let child = String::from_utf16_lossy(&name[..name_len as usize]);
            // Only the numbered adapter instances ("0000", "0001", …).
            if child.len() != 4 || !child.chars().all(|c| c.is_ascii_digit()) {
                continue;
            }
            let mut adapter_key: HKEY = std::mem::zeroed();
            if RegOpenKeyExW(
                class_key,
                wide(&child).as_ptr(),
                0,
                KEY_READ,
                &mut adapter_key,
            ) != ERROR_SUCCESS
            {
                continue;
            }

            let mut desc = [0u16; 512];
            let mut desc_bytes = (desc.len() * 2) as u32;
            let mut kind = 0u32;
            let has_desc = RegQueryValueExW(
                adapter_key,
                wide("DriverDesc").as_ptr(),
                std::ptr::null(),
                &mut kind,
                desc.as_mut_ptr().cast::<u8>(),
                &mut desc_bytes,
            ) == ERROR_SUCCESS;

            let mut memory = [0u8; 8];
            let mut memory_bytes = memory.len() as u32;
            let has_memory = RegQueryValueExW(
                adapter_key,
                wide("HardwareInformation.qwMemorySize").as_ptr(),
                std::ptr::null(),
                &mut kind,
                memory.as_mut_ptr(),
                &mut memory_bytes,
            ) == ERROR_SUCCESS
                && memory_bytes == 8;
            RegCloseKey(adapter_key);

            if has_desc {
                let chars = (desc_bytes as usize / 2).min(desc.len());
                let driver_desc = String::from_utf16_lossy(&desc[..chars]);
                adapters.push(AdapterMemory {
                    name: driver_desc.trim_end_matches('\0').to_string(),
                    dedicated_bytes: if has_memory {
                        u64::from_le_bytes(memory)
                    } else {
                        0
                    },
                });
            }
        }
        RegCloseKey(class_key);
    }
    adapters
}

#[cfg(not(windows))]
fn system_adapters() -> Vec<AdapterMemory> {
    Vec::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Verbatim output of `llama-server --list-devices` (b10816).
    const REAL_LISTING: &str = "Available devices:\n  \
        Vulkan0: AMD Radeon RX 7900 XT (32624 MiB, 31707 MiB free)\n  \
        Vulkan1: AMD Radeon(TM) Graphics (48549 MiB, 46121 MiB free)\n";

    const GIB: u64 = 1 << 30;

    fn adapter(name: &str, dedicated_bytes: u64) -> AdapterMemory {
        AdapterMemory {
            name: name.to_string(),
            dedicated_bytes,
        }
    }

    #[test]
    fn parses_the_real_listing_keeping_the_trademark_in_the_name() {
        let devices = parse_device_list(REAL_LISTING);
        assert_eq!(devices.len(), 2);
        assert_eq!(devices[0].id, "Vulkan0");
        assert_eq!(devices[0].name, "AMD Radeon RX 7900 XT");
        assert_eq!((devices[0].total_mib, devices[0].free_mib), (32624, 31707));
        assert_eq!(devices[1].id, "Vulkan1");
        assert_eq!(devices[1].name, "AMD Radeon(TM) Graphics");
    }

    #[test]
    fn skips_headers_and_log_noise() {
        let noisy = "load_backend: loaded Vulkan backend\nAvailable devices:\n  CUDA0: NVIDIA GeForce RTX 4090 (24564 MiB, 23000 MiB free)\nsomething: else\n";
        let devices = parse_device_list(noisy);
        assert_eq!(devices.len(), 1);
        assert_eq!(devices[0].id, "CUDA0");
        assert!(parse_device_list("").is_empty());
    }

    #[test]
    fn pins_the_discrete_card_even_though_the_igpu_reports_more_memory() {
        let devices = parse_device_list(REAL_LISTING);
        // The iGPU's large figure is shared system RAM; only its dedicated sliver counts.
        let adapters = [
            adapter("AMD Radeon(TM) Graphics", GIB / 2),
            adapter("AMD Radeon RX 7900 XT", 32 * GIB),
        ];
        assert_eq!(
            choose_device(&devices, &adapters).as_deref(),
            Some("Vulkan0")
        );
    }

    #[test]
    fn pins_the_right_index_when_the_discrete_card_is_not_first() {
        let devices = vec![
            LlamaDevice {
                id: "Vulkan0".into(),
                name: "Intel(R) UHD Graphics".into(),
                total_mib: 16000,
                free_mib: 15000,
            },
            LlamaDevice {
                id: "Vulkan1".into(),
                name: "NVIDIA GeForce RTX 4070".into(),
                total_mib: 12000,
                free_mib: 11000,
            },
        ];
        let adapters = [
            adapter("Intel(R) UHD Graphics", GIB / 4),
            adapter("NVIDIA GeForce RTX 4070", 12 * GIB),
        ];
        assert_eq!(
            choose_device(&devices, &adapters).as_deref(),
            Some("Vulkan1")
        );
    }

    #[test]
    fn leaves_the_default_when_there_is_nothing_to_choose() {
        let one = vec![LlamaDevice {
            id: "Metal".into(),
            name: "Apple M3".into(),
            total_mib: 16000,
            free_mib: 9000,
        }];
        assert_eq!(choose_device(&one, &[adapter("Apple M3", 0)]), None);
        assert_eq!(choose_device(&[], &[]), None);
    }

    #[test]
    fn leaves_the_default_when_it_cannot_be_sure() {
        let devices = parse_device_list(REAL_LISTING);
        // No OS data at all (Linux, probe failure).
        assert_eq!(choose_device(&devices, &[]), None);
        // One device the OS never reported: it might be the better one.
        let partial = [adapter("AMD Radeon RX 7900 XT", 32 * GIB)];
        assert_eq!(choose_device(&devices, &partial), None);
        // Two identical cards: llama.cpp's own split is right.
        let twins = [
            adapter("AMD Radeon RX 7900 XT", 32 * GIB),
            adapter("AMD Radeon(TM) Graphics", 32 * GIB),
        ];
        assert_eq!(choose_device(&devices, &twins), None);
    }

    #[test]
    fn names_match_across_trademark_marks_and_spacing() {
        assert!(names_match(
            "AMD Radeon(TM) Graphics",
            "AMD Radeon Graphics"
        ));
        assert!(names_match(
            "NVIDIA GeForce RTX 4070",
            "NVIDIA GeForce RTX 4070 Laptop GPU"
        ));
        assert!(!names_match(
            "AMD Radeon RX 7900 XT",
            "AMD Radeon(TM) Graphics"
        ));
        assert!(!names_match("", "AMD Radeon Graphics"));
    }

    #[test]
    fn a_missing_server_yields_no_device_listing() {
        assert!(list_devices(Path::new("Z:/definitely/not/llama-server.exe")).is_none());
    }
}
