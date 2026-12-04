// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! Silence-aware chunk planning for long-audio imports.
//!
//! Fixed-length slicing cuts files into equal chunks, often in the middle of
//! words, with no overlap. Each chunk restarts the decoder blind, and a cut
//! landing mid-sentence reliably produces missing or hallucinated text around
//! the boundary.
//!
//! [`plan_chunks`] instead searches, around each target boundary, for the
//! quietest stretch of audio (RMS over 20 ms frames) and cuts in the middle
//! of it. When no silence exists in the search window (continuous speech),
//! it falls back to a hard cut but makes the next chunk start early — an
//! overlap prefix — so no audio is ever decoded by only half a boundary;
//! the transcription layer then drops segments that end inside the prefix.
//!
//! [`OverlapPolicy::EveryCut`] carries the prefix after silence cuts too. A
//! 300 ms pause is a breath far more often than a full stop, and only a decoder
//! that hears both sides can tell a mid-sentence breath from a real sentence
//! end. The long-form decode (`long_form.rs`) probes that audio for its
//! verdict. A whole-file chunker keeps [`OverlapPolicy::HardCutsOnly`]: it
//! deduplicates by segment timestamps, which a text-only decoder does not have.

/// How the boundary in front of a chunk was chosen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CutKind {
    /// No boundary: the first chunk of the recording.
    Start,
    /// The planner found a pause of at least [`MIN_SILENCE_RUN_MS`] in its
    /// search window and cut in the middle of it.
    Silence,
    /// Continuous speech: the planner cut on the nominal length, through a
    /// word if need be.
    Hard,
}

/// After which cuts the next chunk carries an overlap prefix.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OverlapPolicy {
    /// Only where the planner cut through speech.
    HardCutsOnly,
    /// After every cut, so the decoder can hear how the previous chunk
    /// ended even across a pause.
    EveryCut,
}

/// One planned chunk of the source audio.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChunkSpec {
    /// First sample of the chunk (includes the overlap prefix, if any).
    pub start_sample: usize,
    /// One past the last sample of the chunk.
    pub end_sample: usize,
    /// Samples at the head of this chunk that repeat the previous chunk's
    /// tail: the audio the decoder hears as context. Zero for the first
    /// chunk, and after a silence cut under [`OverlapPolicy::HardCutsOnly`].
    /// Transcription segments that END inside this prefix belong to the
    /// previous chunk and must be dropped.
    pub overlap_prefix_samples: usize,
    /// How the boundary before this chunk was chosen.
    pub cut_before: CutKind,
    /// Length of the silent run the boundary before this chunk sits in
    /// (the planner cuts in its middle). Zero for a hard cut and for the
    /// first chunk. A short pause is a breath; past a couple of seconds the
    /// speaker has stopped, whatever a decoder makes of the next words.
    pub pause_samples: usize,
}

/// RMS frame length used for silence detection: 20 ms.
const FRAME_MS: usize = 20;
/// A frame below this RMS is considered silent.
const SILENCE_RMS: f32 = 0.004;
/// Minimum silent run worth cutting in: 300 ms (breath pause).
const MIN_SILENCE_RUN_MS: usize = 300;

/// Plan chunk boundaries over `samples`.
///
/// * `target_secs` — nominal chunk length (e.g. 300).
/// * `search_secs` — how far around each nominal boundary to look for
///   silence (e.g. 15 → a ±15 s window).
/// * `overlap_secs` — overlap prefix the next chunk re-hears after a cut,
///   after every cut or hard cuts only per `policy`.
///
/// Returns at least one chunk; a file shorter than `target + search` stays
/// whole.
pub fn plan_chunks(
    samples_len: usize,
    silence_probe: impl Fn(usize, usize) -> Option<SilenceCut>,
    sample_rate: u32,
    target_secs: u64,
    search_secs: u64,
    overlap_secs: f64,
    policy: OverlapPolicy,
) -> Vec<ChunkSpec> {
    let rate = sample_rate as usize;
    let target = target_secs as usize * rate;
    let search = search_secs as usize * rate;
    let overlap = (overlap_secs * rate as f64) as usize;

    let mut chunks = Vec::new();
    let mut cursor = 0usize;
    let mut pending_overlap = 0usize;
    let mut pending_cut = CutKind::Start;
    let mut pending_pause = 0usize;

    while samples_len - cursor > target + search {
        let nominal = cursor + target;
        let lo = nominal.saturating_sub(search).max(cursor + rate);
        let hi = (nominal + search).min(samples_len);

        let (cut, kind, pause) = match silence_probe(lo, hi) {
            Some(silence) => (silence.cut, CutKind::Silence, silence.run_samples),
            None => (nominal, CutKind::Hard, 0),
        };

        chunks.push(ChunkSpec {
            start_sample: cursor.saturating_sub(pending_overlap),
            end_sample: cut,
            overlap_prefix_samples: pending_overlap,
            cut_before: pending_cut,
            pause_samples: pending_pause,
        });
        cursor = cut;
        pending_overlap = match (policy, kind) {
            (OverlapPolicy::HardCutsOnly, CutKind::Silence) => 0,
            _ => overlap.min(cut),
        };
        pending_cut = kind;
        pending_pause = pause;
    }

    chunks.push(ChunkSpec {
        start_sample: cursor.saturating_sub(pending_overlap),
        end_sample: samples_len,
        overlap_prefix_samples: pending_overlap,
        cut_before: pending_cut,
        pause_samples: pending_pause,
    });
    chunks
}

/// A cut the silence search found: where, and how long the silent run it
/// sits in the middle of is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SilenceCut {
    pub cut: usize,
    pub run_samples: usize,
}

/// Find the best cut point inside `samples[lo..hi]`: the middle of the
/// longest run of silent 20 ms frames, provided the run is at least
/// [`MIN_SILENCE_RUN_MS`]. Returns `None` when the window holds no usable
/// silence (continuous speech).
pub fn find_silence_cut(
    samples: &[f32],
    lo: usize,
    hi: usize,
    sample_rate: u32,
) -> Option<SilenceCut> {
    let rate = sample_rate as usize;
    let frame = rate * FRAME_MS / 1000;
    if frame == 0 || hi <= lo + frame {
        return None;
    }
    let min_run_frames = MIN_SILENCE_RUN_MS / FRAME_MS;

    let mut best: Option<(usize, usize)> = None; // (run_len, run_start_frame)
    let mut run_start: Option<usize> = None;
    let n_frames = (hi - lo) / frame;

    for f in 0..=n_frames {
        let silent = if f < n_frames {
            let s = lo + f * frame;
            let e = (s + frame).min(hi);
            rms(&samples[s..e]) < SILENCE_RMS
        } else {
            false // virtual loud frame flushes a trailing run
        };
        match (silent, run_start) {
            (true, None) => run_start = Some(f),
            (false, Some(start)) => {
                let len = f - start;
                if len >= min_run_frames && best.map(|(l, _)| len > l).unwrap_or(true) {
                    best = Some((len, start));
                }
                run_start = None;
            }
            _ => {}
        }
    }

    best.map(|(len, start)| SilenceCut {
        cut: lo + (start + len / 2) * frame,
        run_samples: len * frame,
    })
}

fn rms(samples: &[f32]) -> f32 {
    if samples.is_empty() {
        return 0.0;
    }
    (samples.iter().map(|s| s * s).sum::<f32>() / samples.len() as f32).sqrt()
}

/// Convenience wrapper: plan chunks straight from a sample buffer, with the
/// overlap after hard cuts only (the whole-file contract).
pub fn plan_chunks_for_samples(
    samples: &[f32],
    sample_rate: u32,
    target_secs: u64,
    search_secs: u64,
    overlap_secs: f64,
) -> Vec<ChunkSpec> {
    plan_chunks_for_samples_with(
        samples,
        sample_rate,
        target_secs,
        search_secs,
        overlap_secs,
        OverlapPolicy::HardCutsOnly,
    )
}

/// [`plan_chunks_for_samples`] with an explicit overlap policy.
pub fn plan_chunks_for_samples_with(
    samples: &[f32],
    sample_rate: u32,
    target_secs: u64,
    search_secs: u64,
    overlap_secs: f64,
    policy: OverlapPolicy,
) -> Vec<ChunkSpec> {
    plan_chunks(
        samples.len(),
        |lo, hi| find_silence_cut(samples, lo, hi, sample_rate),
        sample_rate,
        target_secs,
        search_secs,
        overlap_secs,
        policy,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const RATE: u32 = 16_000;

    fn speech(secs: f64) -> Vec<f32> {
        (0..(secs * RATE as f64) as usize)
            .map(|i| ((i as f32) * 0.3).sin() * 0.2)
            .collect()
    }

    fn silence(secs: f64) -> Vec<f32> {
        vec![0.0; (secs * RATE as f64) as usize]
    }

    #[test]
    fn short_file_stays_whole() {
        let chunks = plan_chunks_for_samples(&speech(100.0), RATE, 300, 15, 2.0);
        assert_eq!(chunks.len(), 1);
        assert_eq!(chunks[0].start_sample, 0);
        assert_eq!(chunks[0].overlap_prefix_samples, 0);
        assert_eq!(chunks[0].cut_before, CutKind::Start);
    }

    #[test]
    fn cut_lands_in_silence_near_target() {
        // 700 s of speech with one 1 s silence at 290 s: the 300 s boundary
        // must snap into that silence instead of cutting speech at 300 s.
        let mut audio = speech(290.0);
        audio.extend(silence(1.0));
        audio.extend(speech(409.0));
        let chunks = plan_chunks_for_samples(&audio, RATE, 300, 15, 2.0);
        assert!(chunks.len() >= 2);
        let cut = chunks[0].end_sample;
        let cut_secs = cut as f64 / RATE as f64;
        assert!(
            (290.0..291.0).contains(&cut_secs),
            "cut at {cut_secs}s, expected inside the 290s silence"
        );
        assert_eq!(chunks[1].cut_before, CutKind::Silence);
        assert_eq!(chunks[1].overlap_prefix_samples, 0, "hard cuts only");
        assert_eq!(chunks[1].start_sample, cut);

        // Under EveryCut the next chunk re-hears two seconds before the
        // pause too, so a decoder can tell a breath from a full stop.
        let chunks =
            plan_chunks_for_samples_with(&audio, RATE, 300, 15, 2.0, OverlapPolicy::EveryCut);
        assert_eq!(chunks[1].cut_before, CutKind::Silence);
        assert_eq!(chunks[1].overlap_prefix_samples, 2 * RATE as usize);
        assert_eq!(chunks[1].start_sample, cut - 2 * RATE as usize);
    }

    #[test]
    fn continuous_speech_falls_back_to_overlap() {
        // 700 s of uninterrupted speech: no silence anywhere → hard cut at
        // 300 s with a 2 s overlap prefix on the next chunk.
        let audio = speech(700.0);
        let chunks = plan_chunks_for_samples(&audio, RATE, 300, 15, 2.0);
        assert!(chunks.len() >= 2);
        assert_eq!(chunks[0].end_sample, 300 * RATE as usize);
        assert_eq!(chunks[1].cut_before, CutKind::Hard);
        let overlap = chunks[1].overlap_prefix_samples;
        assert_eq!(overlap, 2 * RATE as usize);
        assert_eq!(
            chunks[1].start_sample,
            chunks[0].end_sample - overlap,
            "next chunk must start one overlap before the hard cut"
        );
    }

    #[test]
    fn chunks_cover_every_sample() {
        let mut audio = speech(310.0);
        audio.extend(silence(0.5));
        audio.extend(speech(400.0));
        let chunks = plan_chunks_for_samples(&audio, RATE, 300, 15, 2.0);
        assert_eq!(chunks[0].start_sample, 0);
        assert_eq!(chunks.last().unwrap().end_sample, audio.len());
        for w in chunks.windows(2) {
            let effective_next_start = w[1].start_sample + w[1].overlap_prefix_samples;
            assert_eq!(
                w[0].end_sample, effective_next_start,
                "no gap between consecutive chunks"
            );
        }
    }

    #[test]
    fn find_silence_cut_rejects_short_pauses() {
        // 100 ms of silence is a breath articulation, not a boundary.
        let mut audio = speech(10.0);
        audio.extend(silence(0.1));
        audio.extend(speech(10.0));
        let cut = find_silence_cut(&audio, 0, audio.len(), RATE);
        assert!(cut.is_none(), "100ms pause must not become a cut point");
    }
}
