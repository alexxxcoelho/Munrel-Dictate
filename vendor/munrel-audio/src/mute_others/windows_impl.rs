// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! Windows: mute the other processes' audio sessions on the default output
//! device (`IAudioSessionManager2` → each `IAudioSessionControl2` →
//! `ISimpleAudioVolume`). The app's own sessions and the system sounds are
//! never listed. A target id is the session *instance* identifier, unique
//! per running session.

use super::{Mixer, Target};
use crate::error::AudioError;
use windows::core::{Interface, PWSTR};
use windows::Win32::Media::Audio::{
    eConsole, eRender, IAudioSessionControl2, IAudioSessionManager2, IMMDeviceEnumerator,
    ISimpleAudioVolume, MMDeviceEnumerator,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CLSCTX_ALL, COINIT_APARTMENTTHREADED,
};

pub struct Sessions;

fn ensure_com() {
    // An existing apartment of the other model is fine: every call below is
    // apartment agnostic (same rule as `endpoint_volume`).
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
    }
}

fn take_string(value: PWSTR) -> String {
    if value.is_null() {
        return String::new();
    }
    unsafe {
        let text = value.to_string().unwrap_or_default();
        CoTaskMemFree(Some(value.0 as *const _));
        text
    }
}

/// Every other-process session of the default render endpoint, with its
/// volume control.
fn sessions() -> Result<Vec<(String, ISimpleAudioVolume)>, AudioError> {
    ensure_com();
    let own = std::process::id();
    unsafe {
        let enumerator: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
                .map_err(|e| AudioError::new(format!("MMDeviceEnumerator unavailable: {e}")))?;
        let device = enumerator
            .GetDefaultAudioEndpoint(eRender, eConsole)
            .map_err(|e| AudioError::new(format!("no default output endpoint: {e}")))?;
        let manager: IAudioSessionManager2 = device
            .Activate(CLSCTX_ALL, None)
            .map_err(|e| AudioError::new(format!("IAudioSessionManager2 unavailable: {e}")))?;
        let list = manager
            .GetSessionEnumerator()
            .map_err(|e| AudioError::new(format!("cannot list audio sessions: {e}")))?;
        let count = list
            .GetCount()
            .map_err(|e| AudioError::new(format!("cannot count audio sessions: {e}")))?;
        let mut found = Vec::new();
        for index in 0..count {
            let Ok(control) = list.GetSession(index) else {
                continue;
            };
            let Ok(control) = control.cast::<IAudioSessionControl2>() else {
                continue;
            };
            // S_OK (0) means "this is the system sounds session".
            if control.IsSystemSoundsSession().0 == 0 {
                continue;
            }
            match control.GetProcessId() {
                Ok(pid) if pid == own || pid == 0 => continue,
                Ok(_) => {}
                Err(_) => continue,
            }
            let Ok(id) = control.GetSessionInstanceIdentifier() else {
                continue;
            };
            let id = take_string(id);
            if id.is_empty() {
                continue;
            }
            let Ok(volume) = control.cast::<ISimpleAudioVolume>() else {
                continue;
            };
            found.push((id, volume));
        }
        Ok(found)
    }
}

impl Mixer for Sessions {
    fn targets(&self) -> Result<Vec<Target>, AudioError> {
        Ok(sessions()?
            .into_iter()
            .filter_map(|(id, volume)| {
                let muted = unsafe { volume.GetMute() }.ok()?.as_bool();
                Some(Target { id, muted })
            })
            .collect())
    }

    fn set_muted(&self, id: &str, muted: bool) -> Result<(), AudioError> {
        let (_, volume) = sessions()?
            .into_iter()
            .find(|(candidate, _)| candidate == id)
            .ok_or_else(|| AudioError::new("audio session gone"))?;
        unsafe {
            volume
                .SetMute(muted, std::ptr::null())
                .map_err(|e| AudioError::new(format!("cannot set session mute: {e}")))
        }
    }
}
