// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! Audio-file import: decode → silence-aware chunk plan → per-chunk
//! transcription → overlap dedup → diarization → absolute offsets → join →
//! coverage / repetition checks.
//!
//! This pipeline is synchronous: run it on a worker thread.
//! [`crate::transcribe_file`] wraps it with an engine, Scribe, history and
//! delivery.
//!
//! Everything a host adds around it (storage folders, its own events,
//! post-processing) stays in the host. Progress goes through an
//! [`ImportEvent`] callback so the host can translate it into its own events.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use crate::speakers::ChunkDiarizer;
use crate::types::TranscriptionSegment;

/// Durée cible d'un chunk d'import en secondes (fichiers > 6 minutes).
pub const IMPORT_CHUNK_SECS: u64 = 300;
/// Fenêtre de recherche de silence autour de chaque frontière cible (±s).
pub const IMPORT_CHUNK_SEARCH_SECS: u64 = 15;
/// Overlap appliqué quand aucune frontière de silence n'existe (parole
/// continue) : la coupe est dure mais le chunk suivant redémarre 2 s avant.
pub const IMPORT_CHUNK_OVERLAP_SECS: f64 = 2.0;
/// Au-delà de cette durée le fichier est découpé ; en dessous il est
/// transcrit d'une pièce.
pub const IMPORT_CHUNKING_THRESHOLD_SECS: f64 = 360.0;
/// Trou audio sans aucun segment au-delà duquel on signale un défaut de couverture.
pub const COVERAGE_GAP_MIN_SECS: f64 = 10.0;
/// Nombre de répétitions consécutives d'une phrase à partir duquel on suspecte une boucle.
pub const REPETITION_MIN_REPEATS: usize = 5;

/// What one chunk came back as. Cloud transcribers leave `segments` empty.
#[derive(Debug, Clone, Default)]
pub struct ChunkTranscript {
    pub text: String,
    pub segments: Vec<TranscriptionSegment>,
    pub detected_language: Option<String>,
}

/// Transcribes one chunk of 16 kHz mono samples. A host implements it over
/// its shared engine (locked per chunk, so dictation interleaves) or a cloud
/// service; the CLI over an engine it owns.
pub trait ChunkTranscriber {
    fn transcribe_chunk(
        &mut self,
        samples: &[f32],
        sample_rate: u32,
    ) -> Result<ChunkTranscript, String>;
}

/// Progress of one import, in pipeline vocabulary. A host maps these onto its
/// own progress events.
#[derive(Debug, Clone)]
pub enum ImportEvent {
    /// Emitted once, before decoding, from the duration estimate.
    SegmentationPlanned { estimated_segments: usize },
    /// Decoding / chunk extraction progress.
    Decoding {
        current_segment: usize,
        total_segments: usize,
        percent: f32,
        status: String,
    },
    /// One chunk transcribed (`current_segment` counts finished chunks,
    /// `segment_index` is the chunk's position in the file).
    ChunkTranscribed {
        segment_index: usize,
        current_segment: usize,
        total_segments: usize,
        percent: f32,
        text: String,
    },
    /// Text accumulated so far, in file order.
    Text { accumulated: String },
    /// Intervals (start_secs, end_secs) longer than [`COVERAGE_GAP_MIN_SECS`] without any segment.
    CoverageGaps(Vec<(f64, f64)>),
    /// A phrase repeated `count` times consecutively in the final text.
    RepetitionSuspect { count: usize, phrase: String },
    /// The cancel flag was raised; the import stops right after.
    Canceled,
}

/// One import to run.
pub struct ImportRequest<'a> {
    /// Audio file, any Symphonia-decodable container.
    pub path: &'a Path,
    /// Total duration as measured by the caller (drives the chunk plan and
    /// the coverage check).
    pub total_duration_secs: f64,
    /// Sample rate every transcriber consumes (16 kHz).
    pub sample_rate: u32,
    /// `Some(diarizer)` attributes speakers per chunk and renders the text
    /// as diarized blocks.
    pub diarizer: Option<&'a mut (dyn ChunkDiarizer + 'static)>,
    /// Raised by the caller to stop between chunks.
    pub cancel: Option<Arc<AtomicBool>>,
    /// Already decoded 16 kHz mono audio (a multi-file import's mix): used
    /// instead of decoding `path`, which then only names the import.
    pub samples: Option<Vec<f32>>,
}

/// The raw result of an import, before any cleanup.
#[derive(Debug, Clone, Default)]
pub struct ImportOutcome {
    /// Combined text in file order (diarized rendering when a diarizer ran).
    pub text: String,
    /// Timestamped segments, absolute in the file. Empty for cloud transcribers.
    pub segments: Vec<TranscriptionSegment>,
    /// Last language the transcriber reported.
    pub detected_language: Option<String>,
    /// Number of chunks actually transcribed.
    pub chunks_transcribed: usize,
    /// Whether at least one chunk was diarized.
    pub diarized: bool,
    /// The decoded file, 16 kHz mono — what the history stores.
    pub audio: Vec<f32>,
}

#[derive(Debug, thiserror::Error)]
pub enum ImportError {
    #[error("Canceled by user")]
    Canceled,
    #[error("Failed to decode audio file: {0}")]
    Decode(String),
}

/// Plans the chunks of a decoded file: one chunk under the threshold,
/// silence-aware 300 s chunks (±15 s search, 2 s overlap fallback) above.
pub fn plan_import_chunks(
    samples: &[f32],
    sample_rate: u32,
    total_duration_secs: f64,
) -> Vec<munrel_stt_v2::ChunkSpec> {
    if total_duration_secs > IMPORT_CHUNKING_THRESHOLD_SECS {
        munrel_stt_v2::plan_chunks_for_samples(
            samples,
            sample_rate,
            IMPORT_CHUNK_SECS,
            IMPORT_CHUNK_SEARCH_SECS,
            IMPORT_CHUNK_OVERLAP_SECS,
        )
    } else {
        vec![munrel_stt_v2::ChunkSpec {
            start_sample: 0,
            end_sample: samples.len(),
            overlap_prefix_samples: 0,
            cut_before: munrel_stt_v2::CutKind::Start,
            pause_samples: 0,
        }]
    }
}

/// Estimated chunk count from the duration alone, before decoding.
pub fn estimate_segments(total_duration_secs: f64) -> usize {
    if total_duration_secs > IMPORT_CHUNKING_THRESHOLD_SECS {
        ((total_duration_secs / IMPORT_CHUNK_SECS as f64).ceil() as usize).max(2)
    } else {
        1
    }
}

fn is_canceled(cancel: &Option<Arc<AtomicBool>>) -> bool {
    cancel
        .as_ref()
        .map(|c| c.load(Ordering::Relaxed))
        .unwrap_or(false)
}

/// Runs the import pipeline end to end.
pub fn run_import(
    mut req: ImportRequest<'_>,
    transcriber: &mut dyn ChunkTranscriber,
    progress: &(dyn Fn(ImportEvent) + Send + Sync),
) -> Result<ImportOutcome, ImportError> {
    let estimated = estimate_segments(req.total_duration_secs);
    tracing::info!(
        "⏱️  File duration: {:.1}s -> ~{} segments (silence-aware split around {}s)",
        req.total_duration_secs,
        estimated,
        IMPORT_CHUNK_SECS
    );
    progress(ImportEvent::SegmentationPlanned {
        estimated_segments: estimated,
    });
    progress(ImportEvent::Decoding {
        current_segment: 0,
        total_segments: estimated,
        percent: 0.0,
        status: "Decoding audio file...".to_string(),
    });

    // Decode the entire file once in memory (pure native Symphonia), off the
    // async runtime: a long file takes seconds to decode.
    let sample_rate = req.sample_rate;
    let full = match req.samples.take() {
        Some(samples) => crate::decode::AudioSamples {
            duration_secs: samples.len() as f64 / sample_rate.max(1) as f64,
            samples,
            sample_rate,
            channels: 1,
        },
        None => crate::decode::decode_audio_file_at_rate(req.path, sample_rate)
            .map_err(ImportError::Decode)?,
    };
    // The caller's figure is an estimate (container metadata); the decoded
    // length is the truth, and the chunk plan and coverage check use it.
    let decoded_secs = full.samples.len() as f64 / sample_rate.max(1) as f64;
    if decoded_secs > 0.0 {
        req.total_duration_secs = decoded_secs;
    }

    if is_canceled(&req.cancel) {
        progress(ImportEvent::Canceled);
        return Err(ImportError::Canceled);
    }

    // Frontières posées sur les silences (RMS) autour de chaque cible de
    // 300 s : plus jamais de coupe en plein mot. Parole continue sans aucun
    // silence dans la fenêtre ±15 s → coupe dure + 2 s d'overlap, dédupliqué
    // par timestamps côté transcription.
    let chunk_specs = plan_import_chunks(&full.samples, sample_rate, req.total_duration_secs);
    let total = chunk_specs.len();
    let rate = sample_rate as f64;

    let mut results: Vec<(usize, String)> = Vec::with_capacity(total);
    let mut collected_segments: Vec<(usize, Vec<TranscriptionSegment>)> = Vec::new();
    let mut detected_language = None;
    let mut diarized_any = false;
    let diarize = req.diarizer.is_some();
    // Les blocs diarisés sont multi-lignes : on les sépare par des sauts de
    // ligne plutôt que d'aplatir le tout avec des espaces.
    let chunk_separator = if diarize { "\n" } else { " " };

    for (index, spec) in chunk_specs.iter().enumerate() {
        if is_canceled(&req.cancel) {
            tracing::info!("🚫 Audio import canceled before chunk {}", index);
            progress(ImportEvent::Canceled);
            return Err(ImportError::Canceled);
        }

        let samples: Vec<f32> = full.samples[spec.start_sample..spec.end_sample].to_vec();
        let chunk_offset_ms = (spec.start_sample as f64 / rate * 1000.0) as i64;
        let overlap_prefix_ms = (spec.overlap_prefix_samples as f64 / rate * 1000.0) as i64;

        progress(ImportEvent::Decoding {
            current_segment: index + 1,
            total_segments: total,
            percent: ((index + 1) as f32 / total as f32 * 100.0).min(100.0),
            status: format!("Extracted: {} of {} segments", index + 1, total),
        });

        let chunk = match transcriber.transcribe_chunk(&samples, sample_rate) {
            Ok(c) => c,
            Err(e) => {
                tracing::warn!("Transcription failed for segment {}: {}", index, e);
                continue;
            }
        };
        if chunk.detected_language.is_some() {
            detected_language = chunk.detected_language.clone();
        }

        let mut segs = chunk.segments;
        // Dédup d'overlap : les segments qui se terminent dans le préfixe
        // répété appartiennent au chunk précédent, qui les a déjà transcrits.
        let had_overlap_dedup = overlap_prefix_ms > 0 && !segs.is_empty();
        if had_overlap_dedup {
            let before = segs.len();
            segs.retain(|s| s.end_ms > overlap_prefix_ms);
            tracing::debug!(
                "Chunk {}: dropped {} duplicate segments from {}ms overlap prefix",
                index,
                before - segs.len(),
                overlap_prefix_ms
            );
        }

        let mut chunk_diarized = false;
        if let Some(diar) = req.diarizer.as_deref_mut() {
            if !segs.is_empty() {
                // The attributor is a stateful streaming model: overlap audio
                // already seen must NOT be fed to it again (it would count
                // those seconds twice). It is fed from the end of the prefix,
                // so its timeline starts at overlap_prefix_ms within the
                // chunk, hence the negative offset for attribution.
                let skip = ((overlap_prefix_ms as usize) * (sample_rate as usize / 1000))
                    .min(samples.len());
                match diar.attribute(&samples[skip..], &segs, -overlap_prefix_ms) {
                    // Word-level attribution: segments are re-cut at speaker
                    // changes; segments without word timings keep the
                    // per-segment overlap vote.
                    Ok(attributed) => {
                        segs = attributed;
                        chunk_diarized = true;
                        diarized_any = true;
                    }
                    Err(e) => tracing::warn!("Diarization failed for segment {}: {}", index, e),
                }
            }
        }

        // Timestamps chunk-relatifs → absolus dans le fichier.
        crate::types::offset_segments(&mut segs, chunk_offset_ms);
        let text = if chunk_diarized {
            let formatted = crate::types::format_diarized(&segs);
            if formatted.is_empty() {
                chunk.text
            } else {
                formatted
            }
        } else if had_overlap_dedup {
            // chunk.text contient encore le texte du préfixe dédupliqué —
            // reconstruire depuis les segments conservés.
            segs.iter()
                .map(|s| s.text.trim())
                .filter(|t| !t.is_empty())
                .collect::<Vec<_>>()
                .join(" ")
        } else {
            chunk.text
        };

        results.push((index, text.clone()));
        if !segs.is_empty() {
            collected_segments.push((index, segs));
        }
        let done = results.len();
        progress(ImportEvent::ChunkTranscribed {
            segment_index: index,
            current_segment: done,
            total_segments: total,
            percent: (done as f32 / total as f32) * 100.0,
            text,
        });
        progress(ImportEvent::Text {
            accumulated: results
                .iter()
                .map(|(_, t)| t.as_str())
                .collect::<Vec<_>>()
                .join(chunk_separator),
        });
    }

    let chunks_transcribed = results.len();
    let all_segments: Vec<TranscriptionSegment> = collected_segments
        .into_iter()
        .flat_map(|(_, segs)| segs)
        .collect();

    // En diarisation, reformater depuis les segments globaux : un locuteur
    // qui parle à cheval sur deux chunks reste un seul bloc, et les timecodes
    // sont absolus dans le fichier.
    let text = if diarized_any && !all_segments.is_empty() {
        crate::types::format_diarized(&all_segments)
    } else {
        results
            .into_iter()
            .map(|(_, t)| t)
            .collect::<Vec<_>>()
            .join(chunk_separator)
    };

    // Coverage check: any audio interval longer than 10 s with no transcribed
    // segment is reported. This is the failure a naive chunk split produces
    // silently (10-60 s holes at chunk boundaries).
    let gaps = find_coverage_gaps(
        &all_segments,
        req.total_duration_secs,
        COVERAGE_GAP_MIN_SECS,
    );
    if !gaps.is_empty() {
        tracing::warn!(
            "⚠️ Import coverage: {} gap(s) > {}s without any transcription: {:?}",
            gaps.len(),
            COVERAGE_GAP_MIN_SECS,
            gaps
        );
        progress(ImportEvent::CoverageGaps(gaps));
    }

    // Détecteur de boucles résiduelles : une phrase répétée ≥ 5 fois
    // consécutives dans le texte final est presque toujours un artefact de
    // décodage qui a survécu au filet compression_ratio du moteur.
    if let Some((count, phrase)) = find_repetition_loop(&text, REPETITION_MIN_REPEATS) {
        tracing::warn!(
            "⚠️ Import repetition: phrase repeated {}x in final text: \"{}\"",
            count,
            phrase
        );
        progress(ImportEvent::RepetitionSuspect { count, phrase });
    }

    Ok(ImportOutcome {
        text,
        segments: all_segments,
        detected_language,
        chunks_transcribed,
        diarized: diarized_any,
        audio: full.samples,
    })
}

/// Intervals (start_secs, end_secs) longer than `min_gap_secs` with no segment.
pub fn find_coverage_gaps(
    segments: &[TranscriptionSegment],
    total_duration_secs: f64,
    min_gap_secs: f64,
) -> Vec<(f64, f64)> {
    if segments.is_empty() {
        return (total_duration_secs > min_gap_secs)
            .then_some((0.0, total_duration_secs))
            .into_iter()
            .collect();
    }
    let mut spans = segments
        .iter()
        .map(|segment| {
            (
                segment.start_ms as f64 / 1_000.0,
                segment.end_ms as f64 / 1_000.0,
            )
        })
        .collect::<Vec<_>>();
    spans.sort_by(|left, right| {
        left.0
            .partial_cmp(&right.0)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    let mut gaps = Vec::new();
    if spans[0].0 > min_gap_secs {
        gaps.push((0.0, spans[0].0));
    }
    let mut cursor = spans[0].1;
    for (start, end) in spans.into_iter().skip(1) {
        if start - cursor > min_gap_secs {
            gaps.push((cursor, start));
        }
        cursor = cursor.max(end);
    }
    if total_duration_secs - cursor > min_gap_secs {
        gaps.push((cursor, total_duration_secs));
    }
    gaps
}

/// A phrase repeated at least `min_repeats` times in a row: `(count, phrase)`.
pub fn find_repetition_loop(text: &str, min_repeats: usize) -> Option<(usize, String)> {
    let words = text.split_whitespace().collect::<Vec<_>>();
    let mut best = None;
    for width in 1..=8_usize {
        let mut start = 0;
        while start + width <= words.len() {
            let phrase = &words[start..start + width];
            let mut count = 1;
            let mut next = start + width;
            while next + width <= words.len() && &words[next..next + width] == phrase {
                count += 1;
                next += width;
            }
            if count >= min_repeats
                && best
                    .as_ref()
                    .map(|(previous, _)| count > *previous)
                    .unwrap_or(true)
            {
                best = Some((count, phrase.join(" ")));
            }
            start = if count > 1 { next } else { start + 1 };
        }
    }
    best
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::Mutex;

    /// Fake transcriber: one segment per chunk spanning the chunk, text =
    /// chunk length in seconds, so the test can check offsets and joins.
    struct EchoTranscriber {
        calls: Arc<Mutex<Vec<usize>>>,
    }

    impl ChunkTranscriber for EchoTranscriber {
        fn transcribe_chunk(
            &mut self,
            samples: &[f32],
            sample_rate: u32,
        ) -> Result<ChunkTranscript, String> {
            self.calls.lock().unwrap().push(samples.len());
            let end_ms = (samples.len() as i64 * 1000) / sample_rate as i64;
            Ok(ChunkTranscript {
                text: format!("chunk of {}ms", end_ms),
                segments: vec![TranscriptionSegment {
                    text: format!("chunk of {}ms", end_ms),
                    start_ms: 0,
                    end_ms,
                    speaker_id: 0,
                    words: None,
                }],
                detected_language: Some("fr".to_string()),
            })
        }
    }

    fn write_wav(dir: &Path, secs: f32) -> PathBuf {
        let rate = 16_000u32;
        let path = dir.join("tone.wav");
        let spec = hound::WavSpec {
            channels: 1,
            sample_rate: rate,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        };
        let mut w = hound::WavWriter::create(&path, spec).unwrap();
        let n = (secs * rate as f32) as usize;
        for i in 0..n {
            let t = i as f32 / rate as f32;
            let v = (t * 440.0 * std::f32::consts::TAU).sin() * 0.3;
            w.write_sample((v * i16::MAX as f32) as i16).unwrap();
        }
        w.finalize().unwrap();
        path
    }

    #[test]
    fn short_file_is_one_chunk_with_absolute_segments_and_language() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_wav(dir.path(), 3.0);
        let calls = Arc::new(Mutex::new(Vec::new()));
        let mut transcriber = EchoTranscriber {
            calls: calls.clone(),
        };
        let events = Arc::new(Mutex::new(Vec::new()));
        let sink = {
            let events = events.clone();
            move |e: ImportEvent| events.lock().unwrap().push(e)
        };

        let outcome = run_import(
            ImportRequest {
                path: &path,
                total_duration_secs: 3.0,
                sample_rate: 16_000,
                diarizer: None,
                cancel: None,
                samples: None,
            },
            &mut transcriber,
            &sink,
        )
        .unwrap();

        assert_eq!(calls.lock().unwrap().len(), 1, "3 s file = one chunk");
        assert_eq!(outcome.chunks_transcribed, 1);
        assert_eq!(outcome.text, "chunk of 3000ms");
        assert_eq!(outcome.segments.len(), 1);
        assert_eq!(outcome.segments[0].end_ms, 3000);
        assert_eq!(outcome.detected_language.as_deref(), Some("fr"));
        assert!(!outcome.diarized);
        // Nothing is written next to the file: no chunk WAV, no JSON.
        assert!(!dir.path().join("segment_000.wav").exists());

        let events = events.lock().unwrap();
        assert!(matches!(
            events[0],
            ImportEvent::SegmentationPlanned {
                estimated_segments: 1
            }
        ));
        assert!(events.iter().any(|e| matches!(
            e,
            ImportEvent::ChunkTranscribed {
                segment_index: 0,
                ..
            }
        )));
        assert!(events.iter().any(
            |e| matches!(e, ImportEvent::Text { accumulated } if accumulated == "chunk of 3000ms")
        ));
        assert!(!events
            .iter()
            .any(|e| matches!(e, ImportEvent::CoverageGaps(_))));
    }

    #[test]
    fn cancel_flag_stops_before_transcribing() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_wav(dir.path(), 1.0);
        let calls = Arc::new(Mutex::new(Vec::new()));
        let mut transcriber = EchoTranscriber {
            calls: calls.clone(),
        };
        let cancel = Arc::new(AtomicBool::new(true));
        let err = run_import(
            ImportRequest {
                path: &path,
                total_duration_secs: 1.0,
                sample_rate: 16_000,
                diarizer: None,
                cancel: Some(cancel),
                samples: None,
            },
            &mut transcriber,
            &|_| {},
        )
        .unwrap_err();
        assert!(matches!(err, ImportError::Canceled));
        assert!(calls.lock().unwrap().is_empty());
    }

    #[test]
    fn chunk_plan_is_whole_file_under_threshold_and_split_above() {
        let rate = 16_000;
        let short = vec![0.0f32; rate * 10];
        assert_eq!(plan_import_chunks(&short, rate as u32, 10.0).len(), 1);
        assert_eq!(estimate_segments(10.0), 1);
        assert_eq!(estimate_segments(900.0), 3);
        // 700 s of silence: planner may merge or split on silence, but must
        // cover every sample.
        let long = vec![0.0f32; rate * 700];
        let specs = plan_import_chunks(&long, rate as u32, 700.0);
        assert!(specs.len() >= 2);
        assert_eq!(specs.first().unwrap().start_sample, 0);
        assert_eq!(specs.last().unwrap().end_sample, long.len());
    }

    #[test]
    fn coverage_gaps_and_repetition_loops_are_found() {
        let seg = |start_ms, end_ms| TranscriptionSegment {
            text: "x".into(),
            start_ms,
            end_ms,
            speaker_id: 0,
            words: None,
        };
        let gaps = find_coverage_gaps(&[seg(0, 5_000), seg(30_000, 40_000)], 60.0, 10.0);
        assert_eq!(gaps, vec![(5.0, 30.0), (40.0, 60.0)]);
        assert_eq!(find_coverage_gaps(&[], 5.0, 10.0), vec![]);
        let looped = find_repetition_loop("je pense je pense je pense je pense je pense donc", 5);
        assert_eq!(looped, Some((5, "je pense".to_owned())));
        assert_eq!(find_repetition_loop("une phrase normale", 5), None);
    }
}
