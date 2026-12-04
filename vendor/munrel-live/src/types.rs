// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! Transcription result types, the diarized rendering and the STT tuning knobs.
//!
//! [`SttTuning`] holds the `stt_*` fields that the transcribe.cpp adapter
//! honours, with their defaults.

#[derive(Debug, Clone, Default)]
pub struct TranscriptionResult {
    pub text: String,
    pub detected_language: Option<String>,
    pub processing_time_ms: u64,
    pub segments: Vec<TranscriptionSegment>,
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct WordTiming {
    pub text: String,
    pub start_ms: i64,
    pub end_ms: i64,
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct TranscriptionSegment {
    pub text: String,
    pub start_ms: i64,
    pub end_ms: i64,
    pub speaker_id: u8,
    pub words: Option<Vec<WordTiming>>,
}

/// The `stt_*` knobs transcribe.cpp honours (see
/// `engine::transcribe_cpp::apply_tuning`). Defaults: entropy threshold 2.4,
/// logprob threshold -1.0, no-speech threshold 0.6, temperature increment 0.2.
#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct SttTuning {
    pub stt_enable_timestamps: bool,
    pub stt_temperature: f32,
    pub stt_temperature_inc: f32,
    pub stt_entropy_thold: f32,
    pub stt_logprob_thold: f32,
    pub stt_no_speech_thold: f32,
    /// `0` = model default.
    pub stt_max_context: i32,
}

impl Default for SttTuning {
    fn default() -> Self {
        Self {
            stt_enable_timestamps: false,
            stt_temperature: 0.0,
            stt_temperature_inc: 0.2,
            stt_entropy_thold: 2.4,
            stt_logprob_thold: -1.0,
            stt_no_speech_thold: 0.6,
            stt_max_context: 0,
        }
    }
}

/// Format a millisecond timestamp as `mm:ss`, or `h:mm:ss` from one hour up.
pub fn format_timecode(ms: i64) -> String {
    let total_secs = (ms.max(0)) / 1000;
    let hours = total_secs / 3600;
    let minutes = (total_secs % 3600) / 60;
    let seconds = total_secs % 60;
    if hours > 0 {
        format!("{}:{:02}:{:02}", hours, minutes, seconds)
    } else {
        format!("{:02}:{:02}", minutes, seconds)
    }
}

/// Shift all segment timestamps by `offset_ms` (chunk-relative → absolute).
pub fn offset_segments(segments: &mut [TranscriptionSegment], offset_ms: i64) {
    for seg in segments.iter_mut() {
        seg.start_ms += offset_ms;
        seg.end_ms += offset_ms;
    }
}

/// Format a diarized transcript from segments, grouping consecutive segments
/// by the same speaker. Each speaker block starts with the timecode of its
/// first segment: `[00:42] [Speaker 2]: …`.
pub fn format_diarized(segments: &[TranscriptionSegment]) -> String {
    if segments.is_empty() {
        return String::new();
    }
    let mut result = String::new();
    let mut current_speaker: Option<u8> = None;

    for seg in segments {
        let text = seg.text.trim();
        if text.is_empty() {
            continue;
        }
        match current_speaker {
            Some(spk) if spk == seg.speaker_id => {
                result.push(' ');
                result.push_str(text);
            }
            _ => {
                if current_speaker.is_some() {
                    result.push('\n');
                }
                result.push_str(&format!(
                    "[{}] [Speaker {}]: {}",
                    format_timecode(seg.start_ms),
                    seg.speaker_id + 1,
                    text
                ));
                current_speaker = Some(seg.speaker_id);
            }
        }
    }
    result
}

#[cfg(test)]
mod diarization_tests {
    use super::*;

    fn seg(text: &str, speaker_id: u8, start_ms: i64, end_ms: i64) -> TranscriptionSegment {
        TranscriptionSegment {
            text: text.to_string(),
            start_ms,
            end_ms,
            speaker_id,
            words: None,
        }
    }

    #[test]
    fn format_diarized_single_speaker() {
        let segs = vec![
            seg("Hello world", 0, 0, 1000),
            seg("how are you", 0, 1000, 2000),
        ];
        let out = format_diarized(&segs);
        assert_eq!(out, "[00:00] [Speaker 1]: Hello world how are you");
    }

    #[test]
    fn format_diarized_two_speakers() {
        let segs = vec![
            seg("Hi there", 0, 0, 1000),
            seg("Hello back", 1, 62_000, 63_500),
        ];
        let out = format_diarized(&segs);
        assert_eq!(
            out,
            "[00:00] [Speaker 1]: Hi there\n[01:02] [Speaker 2]: Hello back"
        );
    }

    #[test]
    fn format_diarized_hour_timecode() {
        let segs = vec![seg("late", 2, 3_723_000, 3_725_000)];
        let out = format_diarized(&segs);
        assert_eq!(out, "[1:02:03] [Speaker 3]: late");
    }

    #[test]
    fn format_diarized_speaker_returns_get_new_block() {
        // A → B → A again: three blocks, each with its own timecode.
        let segs = vec![
            seg("first", 0, 0, 1000),
            seg("second", 1, 1000, 2000),
            seg("third", 0, 2000, 3000),
        ];
        let out = format_diarized(&segs);
        assert_eq!(
            out,
            "[00:00] [Speaker 1]: first\n[00:01] [Speaker 2]: second\n[00:02] [Speaker 1]: third"
        );
    }

    #[test]
    fn format_diarized_empty() {
        assert_eq!(format_diarized(&[]), "");
    }
}
