// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial

//! Audio device pickers and the microphone test button, shared by every app
//! that shows a « Microphone » / « Output » select and a « Test » button
//! (settings, first-run).
//!
//! * [`input_rows`] / [`output_rows`] — the select rows: the system default
//!   first, then the devices (microphones before the computer-audio sources),
//!   and the stored choice when the device is gone, so a select never shows
//!   blank. Labels are [`DeviceLabel`]s: the app words them in its language.
//! * [`MicTestButton`] — one button, four phases: « Test » records
//!   [`crate::device_test::MIC_TEST_SECS`] seconds, a click while recording
//!   stops early, « Play » plays the clip back, a click while playing stops.
//!   Phases and notices go to the app through a callback, from any thread.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::capture::{AudioDevice, AudioSourceType};
use crate::device_test::{meter_level, Clip, MicTest};

/// What a device row shows; the app turns it into words.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DeviceLabel {
    /// « System default » (id `""`).
    SystemDefault,
    /// A device under its own name.
    Named(String),
    /// The computer's own sound (loopback).
    ComputerAudio,
    /// The default microphone plus the computer's sound.
    MicPlusComputerAudio,
    /// A named microphone plus the computer's sound (a stored `X_mixed` id).
    NamedPlusComputerAudio(String),
    /// A stored device that is not connected now (its id).
    Unplugged(String),
}

/// One row of a device select: the value to store and what to show.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeviceRow {
    pub id: String,
    pub label: DeviceLabel,
}

fn default_row() -> DeviceRow {
    DeviceRow {
        id: String::new(),
        label: DeviceLabel::SystemDefault,
    }
}

/// A stored id the list does not know: `X_mixed` is « X + computer audio ».
fn stored_input_label(id: &str) -> DeviceLabel {
    match id.strip_suffix("_mixed") {
        Some("default") => DeviceLabel::MicPlusComputerAudio,
        Some(mic) => DeviceLabel::NamedPlusComputerAudio(mic.to_string()),
        None => DeviceLabel::Unplugged(id.to_string()),
    }
}

/// Appends the stored choice when it is not listed (unplugged, or a mixed source).
fn keep_stored(
    rows: &mut Vec<DeviceRow>,
    stored: Option<&str>,
    label: impl Fn(&str) -> DeviceLabel,
) {
    if let Some(stored) = stored.filter(|v| !v.is_empty() && !rows.iter().any(|r| r.id == *v)) {
        rows.push(DeviceRow {
            id: stored.to_string(),
            label: label(stored),
        });
    }
}

/// Input select rows: default, microphones, then the computer-audio sources,
/// then the stored choice if it is not connected.
pub fn input_rows(devices: Vec<AudioDevice>, stored: Option<&str>) -> Vec<DeviceRow> {
    let mut rows = vec![default_row()];
    let (mics, system): (Vec<_>, Vec<_>) = devices
        .into_iter()
        .partition(|d| d.source_type == AudioSourceType::Microphone);
    rows.extend(mics.into_iter().map(|d| DeviceRow {
        id: d.id,
        label: DeviceLabel::Named(d.name),
    }));
    rows.extend(system.into_iter().map(|d| DeviceRow {
        id: d.id,
        label: match d.source_type {
            AudioSourceType::Mixed => DeviceLabel::MicPlusComputerAudio,
            _ => DeviceLabel::ComputerAudio,
        },
    }));
    keep_stored(&mut rows, stored, stored_input_label);
    rows
}

/// Output select rows: default, the devices, then the stored choice if gone.
pub fn output_rows(devices: Vec<AudioDevice>, stored: Option<&str>) -> Vec<DeviceRow> {
    let mut rows = vec![default_row()];
    rows.extend(devices.into_iter().map(|d| DeviceRow {
        id: d.id,
        label: DeviceLabel::Named(d.name),
    }));
    keep_stored(&mut rows, stored, |id| {
        DeviceLabel::Unplugged(id.to_string())
    });
    rows
}

/// A stored device value as the settings keep it (JSON-quoted or not).
/// The row of the stored device in a list of ids (`""` = the system default,
/// row 0); a device the list lacks also falls back to row 0.
pub fn current_row<S: AsRef<str>>(ids: &[S], stored: Option<&str>) -> i32 {
    let stored = stored.map(clean_stored).unwrap_or_default();
    ids.iter()
        .position(|id| id.as_ref() == stored)
        .map_or(0, |row| row as i32)
}

pub fn clean_stored(value: &str) -> String {
    value.trim().trim_matches('"').to_string()
}

/// The phase the test button shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MicTestPhase {
    Idle,
    Recording,
    Recorded,
    Playing,
}

impl MicTestPhase {
    /// The value a UI property carries (`idle` | `recording` | `recorded` | `playing`).
    pub fn as_str(self) -> &'static str {
        match self {
            MicTestPhase::Idle => "idle",
            MicTestPhase::Recording => "recording",
            MicTestPhase::Recorded => "recorded",
            MicTestPhase::Playing => "playing",
        }
    }
}

/// What the app should tell the user about the test; it words it itself.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MicTestNotice {
    /// Nothing to say (clears an earlier notice).
    Clear,
    /// A recording is running: the microphone is already in use.
    Busy,
    /// The device could not be opened (the error text).
    Unavailable(String),
    /// The clip is empty.
    NoSound,
    /// The clip is almost silent: level or permission.
    Quiet,
    /// The recording failed (the error text).
    Failed(String),
    /// The playback failed (the error text).
    PlaybackFailed(String),
}

/// Peak under which a clip counts as silent.
pub const QUIET_PEAK: f32 = 0.01;

/// The notice for a finished clip, `None` when it is fine.
pub fn clip_notice(samples: usize, peak: f32) -> Option<MicTestNotice> {
    if samples == 0 {
        Some(MicTestNotice::NoSound)
    } else if peak < QUIET_PEAK {
        Some(MicTestNotice::Quiet)
    } else {
        None
    }
}

/// What one click does, given the phase (pure; [`MicTestButton::click`] runs it).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClickEffect {
    /// Refused: another recording holds the microphone.
    RefuseBusy,
    StartRecording,
    StopRecording,
    StartPlayback,
    StopPlayback,
}

pub fn click_effect(phase: MicTestPhase, recording_elsewhere: bool) -> ClickEffect {
    match phase {
        MicTestPhase::Idle if recording_elsewhere => ClickEffect::RefuseBusy,
        MicTestPhase::Idle => ClickEffect::StartRecording,
        MicTestPhase::Recording => ClickEffect::StopRecording,
        MicTestPhase::Recorded => ClickEffect::StartPlayback,
        MicTestPhase::Playing => ClickEffect::StopPlayback,
    }
}

/// An event for the app (phase change or notice), sent from any thread.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MicTestEvent {
    Phase(MicTestPhase),
    Notice(MicTestNotice),
    /// The meter while recording, in thousandths (0–1000, already on the
    /// decibel scale of `meter_level`); 0 when the recording ends.
    Level(u16),
}

enum State {
    Idle,
    Recording(Arc<AtomicBool>),
    Recorded(Clip),
    Playing(Arc<AtomicBool>),
}

impl State {
    fn phase(&self) -> MicTestPhase {
        match self {
            State::Idle => MicTestPhase::Idle,
            State::Recording(_) => MicTestPhase::Recording,
            State::Recorded(_) => MicTestPhase::Recorded,
            State::Playing(_) => MicTestPhase::Playing,
        }
    }
}

type Sink = Arc<dyn Fn(MicTestEvent) + Send + Sync>;

/// The microphone test button: record, stop, play back, stop. One per app.
pub struct MicTestButton {
    state: Arc<Mutex<State>>,
    sink: Sink,
}

impl MicTestButton {
    /// `sink` receives every phase change and notice (from worker threads:
    /// hop to the UI thread there).
    pub fn new(sink: impl Fn(MicTestEvent) + Send + Sync + 'static) -> Self {
        MicTestButton {
            state: Arc::new(Mutex::new(State::Idle)),
            sink: Arc::new(sink),
        }
    }

    pub fn phase(&self) -> MicTestPhase {
        self.state
            .lock()
            .map(|s| s.phase())
            .unwrap_or(MicTestPhase::Idle)
    }

    /// One click, whatever the phase. `device` = the stored input id (`""` =
    /// system default); `recording_elsewhere` = a take holds the microphone.
    pub fn click(&self, device: &str, recording_elsewhere: bool) {
        let Ok(mut state) = self.state.lock() else {
            return;
        };
        let sink = self.sink.clone();
        match click_effect(state.phase(), recording_elsewhere) {
            ClickEffect::RefuseBusy => sink(MicTestEvent::Notice(MicTestNotice::Busy)),
            ClickEffect::StartRecording => {
                let stop = Arc::new(AtomicBool::new(false));
                *state = State::Recording(stop.clone());
                drop(state);
                sink(MicTestEvent::Notice(MicTestNotice::Clear));
                sink(MicTestEvent::Phase(MicTestPhase::Recording));
                let device = clean_stored(device);
                let shared = self.state.clone();
                std::thread::spawn(move || record(device, stop, shared, sink));
            }
            ClickEffect::StopRecording | ClickEffect::StopPlayback => {
                if let State::Recording(stop) | State::Playing(stop) = &*state {
                    stop.store(true, Ordering::SeqCst);
                }
            }
            ClickEffect::StartPlayback => {
                let State::Recorded(clip) = std::mem::replace(&mut *state, State::Idle) else {
                    return;
                };
                let stop = Arc::new(AtomicBool::new(false));
                *state = State::Playing(stop.clone());
                drop(state);
                sink(MicTestEvent::Phase(MicTestPhase::Playing));
                let shared = self.state.clone();
                std::thread::spawn(move || play(clip, stop, shared, sink));
            }
        }
    }
}

fn set(state: &Mutex<State>, next: State, sink: &Sink) {
    let phase = next.phase();
    if let Ok(mut s) = state.lock() {
        *s = next;
    }
    sink(MicTestEvent::Phase(phase));
}

fn record(device: String, stop: Arc<AtomicBool>, state: Arc<Mutex<State>>, sink: Sink) {
    let device = (!device.is_empty()).then_some(device);
    let test = match MicTest::start(device.as_deref()) {
        Ok(test) => test,
        Err(e) => {
            set(&state, State::Idle, &sink);
            sink(MicTestEvent::Notice(MicTestNotice::Unavailable(
                e.to_string(),
            )));
            return;
        }
    };
    while !stop.load(Ordering::SeqCst) && !test.is_done() {
        std::thread::sleep(Duration::from_millis(50));
        sink(MicTestEvent::Level(
            (meter_level(test.level()) * 1000.0).round() as u16,
        ));
    }
    sink(MicTestEvent::Level(0));
    match test.finish() {
        Ok(clip) => {
            let notice = clip_notice(clip.samples.len(), clip.peak());
            if notice == Some(MicTestNotice::NoSound) {
                set(&state, State::Idle, &sink);
            } else {
                set(&state, State::Recorded(clip), &sink);
            }
            if let Some(notice) = notice {
                sink(MicTestEvent::Notice(notice));
            }
        }
        Err(e) => {
            set(&state, State::Idle, &sink);
            sink(MicTestEvent::Notice(MicTestNotice::Failed(e.to_string())));
        }
    }
}

fn play(clip: Clip, stop: Arc<AtomicBool>, state: Arc<Mutex<State>>, sink: Sink) {
    match clip.play() {
        Ok(playback) => {
            let until = Instant::now() + clip.duration() + Duration::from_millis(200);
            while !stop.load(Ordering::SeqCst) && Instant::now() < until {
                std::thread::sleep(Duration::from_millis(50));
            }
            drop(playback);
        }
        Err(e) => sink(MicTestEvent::Notice(MicTestNotice::PlaybackFailed(
            e.to_string(),
        ))),
    }
    // Back to « Test »: a new click records again.
    set(&state, State::Idle, &sink);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn device(id: &str, name: &str, source_type: AudioSourceType) -> AudioDevice {
        AudioDevice {
            id: id.into(),
            name: name.into(),
            sample_rate: 48_000,
            is_default: false,
            source_type,
        }
    }

    #[test]
    fn inputs_list_default_then_microphones_then_computer_audio() {
        let rows = input_rows(
            vec![
                device("loop", "Loopback", AudioSourceType::System),
                device("usb", "USB Mic", AudioSourceType::Microphone),
                device("mix", "Mix", AudioSourceType::Mixed),
                device("built-in", "Built-in", AudioSourceType::Microphone),
            ],
            None,
        );
        let ids: Vec<&str> = rows.iter().map(|r| r.id.as_str()).collect();
        assert_eq!(ids, ["", "usb", "built-in", "loop", "mix"]);
        assert_eq!(rows[0].label, DeviceLabel::SystemDefault);
        assert_eq!(rows[1].label, DeviceLabel::Named("USB Mic".into()));
        assert_eq!(rows[3].label, DeviceLabel::ComputerAudio);
        assert_eq!(rows[4].label, DeviceLabel::MicPlusComputerAudio);
    }

    #[test]
    fn the_current_row_is_the_stored_device_or_the_default() {
        let ids = ["", "usb", "HyperX"];
        assert_eq!(current_row(&ids, Some("\"HyperX\"")), 2);
        assert_eq!(current_row(&ids, Some("")), 0);
        assert_eq!(current_row(&ids, None), 0);
        assert_eq!(current_row(&ids, Some("gone")), 0);
    }

    #[test]
    fn a_stored_device_that_is_gone_stays_selectable() {
        let rows = input_rows(
            vec![device("usb", "USB Mic", AudioSourceType::Microphone)],
            Some("Headset"),
        );
        assert_eq!(
            rows.last().unwrap(),
            &DeviceRow {
                id: "Headset".into(),
                label: DeviceLabel::Unplugged("Headset".into())
            }
        );
        let rows = input_rows(Vec::new(), Some("default_mixed"));
        assert_eq!(
            rows.last().unwrap().label,
            DeviceLabel::MicPlusComputerAudio
        );
        let rows = input_rows(Vec::new(), Some("USB Mic_mixed"));
        assert_eq!(
            rows.last().unwrap().label,
            DeviceLabel::NamedPlusComputerAudio("USB Mic".into())
        );
        // Listed or empty: nothing added.
        assert_eq!(
            input_rows(
                vec![device("usb", "USB", AudioSourceType::Microphone)],
                Some("usb")
            )
            .len(),
            2
        );
        assert_eq!(input_rows(Vec::new(), Some("")).len(), 1);
    }

    #[test]
    fn outputs_keep_the_stored_device_too() {
        let rows = output_rows(
            vec![device("spk", "Speakers", AudioSourceType::Microphone)],
            Some("Phones"),
        );
        let ids: Vec<&str> = rows.iter().map(|r| r.id.as_str()).collect();
        assert_eq!(ids, ["", "spk", "Phones"]);
        assert_eq!(rows[2].label, DeviceLabel::Unplugged("Phones".into()));
    }

    #[test]
    fn stored_values_lose_their_quotes() {
        assert_eq!(clean_stored(" \"USB Mic\" "), "USB Mic");
        assert_eq!(clean_stored(""), "");
    }

    #[test]
    fn clicks_walk_the_four_phases() {
        assert_eq!(
            click_effect(MicTestPhase::Idle, false),
            ClickEffect::StartRecording
        );
        assert_eq!(
            click_effect(MicTestPhase::Idle, true),
            ClickEffect::RefuseBusy
        );
        assert_eq!(
            click_effect(MicTestPhase::Recording, true),
            ClickEffect::StopRecording
        );
        assert_eq!(
            click_effect(MicTestPhase::Recorded, false),
            ClickEffect::StartPlayback
        );
        assert_eq!(
            click_effect(MicTestPhase::Playing, false),
            ClickEffect::StopPlayback
        );
        assert_eq!(MicTestPhase::Recorded.as_str(), "recorded");
    }

    #[test]
    fn finished_clips_are_judged() {
        assert_eq!(clip_notice(0, 0.0), Some(MicTestNotice::NoSound));
        assert_eq!(clip_notice(100, 0.001), Some(MicTestNotice::Quiet));
        assert_eq!(clip_notice(100, 0.5), None);
    }

    #[test]
    fn a_busy_microphone_is_refused_without_recording() {
        let events = Arc::new(Mutex::new(Vec::new()));
        let seen = events.clone();
        let button = MicTestButton::new(move |e| seen.lock().unwrap().push(e));
        button.click("", true);
        assert_eq!(button.phase(), MicTestPhase::Idle);
        assert_eq!(
            *events.lock().unwrap(),
            vec![MicTestEvent::Notice(MicTestNotice::Busy)]
        );
    }
}
