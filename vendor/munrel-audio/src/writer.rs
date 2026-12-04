// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
use crate::error::AudioError;
use hound::{SampleFormat, WavSpec, WavWriter};
use std::fs::File;
use std::io::BufWriter;
use std::path::PathBuf;

/// Streaming audio writer that writes directly to a temporary WAV file.
///
/// This eliminates memory constraints - only a small file I/O buffer is kept in RAM.
/// Audio is written incrementally, allowing unlimited recording duration.
pub struct StreamingAudioWriter {
    writer: WavWriter<BufWriter<File>>,
    temp_path: PathBuf,
    sample_count: usize,
    sample_rate: u32,
    segment_paths: Vec<PathBuf>,
    current_segment: usize,
    segment_sample_limit: usize,
}

/// 10 minutes per segment at given sample rate
const SEGMENT_DURATION_SECS: u64 = 600;

impl StreamingAudioWriter {
    /// Create a new writer that streams to a temp WAV file.
    ///
    /// # Arguments
    /// * `sample_rate` - Sample rate for the WAV file (typically 16000 for Whisper)
    pub fn new(sample_rate: u32) -> Result<Self, AudioError> {
        let temp_dir = std::env::temp_dir();
        let timestamp = chrono::Utc::now().format("%Y%m%d_%H%M%S_%3f");
        let unique = uuid::Uuid::new_v4().simple();
        let filename = format!("munrel_recording_{}_{}_part0.wav", timestamp, unique);
        let temp_path = temp_dir.join(&filename);

        let spec = WavSpec {
            channels: 1,
            sample_rate,
            bits_per_sample: 32,
            sample_format: SampleFormat::Float,
        };

        let file = File::create(&temp_path)
            .map_err(|e| AudioError::new(format!("Failed to create temp WAV file: {}", e)))?;
        let buf_writer = BufWriter::with_capacity(8192, file);
        let writer = WavWriter::new(buf_writer, spec)
            .map_err(|e| AudioError::new(format!("Failed to create WAV writer: {}", e)))?;

        let segment_sample_limit = sample_rate as usize * SEGMENT_DURATION_SECS as usize;

        tracing::info!(
            "StreamingAudioWriter created: path={:?}, rate={}, segment_limit={} samples ({}s)",
            temp_path,
            sample_rate,
            segment_sample_limit,
            SEGMENT_DURATION_SECS
        );

        Ok(Self {
            writer,
            temp_path: temp_path.clone(),
            sample_count: 0,
            sample_rate,
            segment_paths: vec![temp_path],
            current_segment: 0,
            segment_sample_limit,
        })
    }

    /// Write audio samples to file.
    /// Called from writer thread with batched samples.
    pub fn write_samples(&mut self, samples: &[f32]) -> Result<(), AudioError> {
        for &sample in samples {
            self.writer
                .write_sample(sample)
                .map_err(|e| AudioError::new(format!("Failed to write sample: {}", e)))?;
            self.sample_count += 1;
        }

        // Check if we need to rotate to a new segment
        self.maybe_rotate_segment()?;

        Ok(())
    }

    /// Check if segment limit reached and rotate to new file if needed.
    fn maybe_rotate_segment(&mut self) -> Result<(), AudioError> {
        // Check if we've exceeded the segment limit
        let samples_in_current_segment =
            self.sample_count - (self.current_segment * self.segment_sample_limit);

        if samples_in_current_segment >= self.segment_sample_limit {
            // Finalize current writer by replacing with a placeholder, then dropping
            let spec = WavSpec {
                channels: 1,
                sample_rate: self.sample_rate,
                bits_per_sample: 32,
                sample_format: SampleFormat::Float,
            };

            // Create a temporary dummy file for the swap
            let dummy_path = std::env::temp_dir().join("munrel_dummy.wav");
            let dummy_file = File::create(&dummy_path)
                .map_err(|e| AudioError::new(format!("Failed to create dummy file: {}", e)))?;
            let dummy_writer = WavWriter::new(BufWriter::new(dummy_file), spec)
                .map_err(|e| AudioError::new(format!("Failed to create dummy writer: {}", e)))?;

            // Swap and finalize the old writer
            let old_writer = std::mem::replace(&mut self.writer, dummy_writer);
            old_writer
                .finalize()
                .map_err(|e| AudioError::new(format!("Failed to finalize segment: {}", e)))?;

            // Clean up dummy file
            let _ = std::fs::remove_file(&dummy_path);

            // Create new segment
            self.current_segment += 1;
            let temp_dir = std::env::temp_dir();
            let timestamp = chrono::Utc::now().format("%Y%m%d_%H%M%S_%3f");
            let filename = format!(
                "munrel_recording_{}_part{}.wav",
                timestamp, self.current_segment
            );
            let new_path = temp_dir.join(&filename);

            let spec = WavSpec {
                channels: 1,
                sample_rate: self.sample_rate,
                bits_per_sample: 32,
                sample_format: SampleFormat::Float,
            };

            let file = File::create(&new_path)
                .map_err(|e| AudioError::new(format!("Failed to create segment file: {}", e)))?;
            let buf_writer = BufWriter::with_capacity(8192, file);
            self.writer = WavWriter::new(buf_writer, spec)
                .map_err(|e| AudioError::new(format!("Failed to create segment writer: {}", e)))?;

            self.segment_paths.push(new_path.clone());
            self.temp_path = new_path;

            tracing::info!(
                "Rotated to segment {}: {:?}",
                self.current_segment,
                self.temp_path
            );
        }

        Ok(())
    }

    /// Finalize WAV file(s) and return all samples for transcription.
    ///
    /// This reads back all written samples from disk.
    /// For multi-segment recordings, concatenates all segments.
    pub fn finalize(self) -> Result<(Vec<PathBuf>, Vec<f32>), AudioError> {
        // Calculate duration before consuming self.writer
        let duration = self.sample_count as f64 / self.sample_rate as f64;
        let segment_count = self.segment_paths.len();
        let sample_count = self.sample_count;

        // Finalize the current writer
        self.writer
            .finalize()
            .map_err(|e| AudioError::new(format!("Failed to finalize WAV: {}", e)))?;

        tracing::info!(
            "Finalizing {} segment(s), total {} samples ({:.2}s)",
            segment_count,
            sample_count,
            duration
        );

        // Read back all samples from all segments
        let mut all_samples = Vec::with_capacity(self.sample_count);

        for path in &self.segment_paths {
            let reader = hound::WavReader::open(path)
                .map_err(|e| AudioError::new(format!("Failed to read back WAV: {}", e)))?;

            let samples: Vec<f32> = reader
                .into_samples::<f32>()
                .filter_map(|s| s.ok())
                .collect();

            all_samples.extend(samples);
        }

        tracing::info!("Read back {} samples from disk", all_samples.len());

        Ok((self.segment_paths, all_samples))
    }

    /// Close the recovery WAV segments without reading their PCM back.
    ///
    /// The live capture already has the same post-resampler samples in its
    /// session buffer. This is the archival half of stop and can be moved to
    /// a worker after the capture has drained.
    pub fn finalize_paths(self) -> Result<Vec<PathBuf>, AudioError> {
        let segment_count = self.segment_paths.len();
        let sample_count = self.sample_count;
        let duration = self.duration_seconds();
        self.writer
            .finalize()
            .map_err(|e| AudioError::new(format!("Failed to finalize WAV: {}", e)))?;
        tracing::info!(
            "Finalized {} recovery segment(s), {} samples ({:.2}s)",
            segment_count,
            sample_count,
            duration
        );
        Ok(self.segment_paths)
    }

    /// Get current sample count.
    pub fn sample_count(&self) -> usize {
        self.sample_count
    }

    /// Get recording duration in seconds.
    pub fn duration_seconds(&self) -> f64 {
        self.sample_count as f64 / self.sample_rate as f64
    }

    /// Get temp file path(s).
    pub fn paths(&self) -> &[PathBuf] {
        &self.segment_paths
    }

    /// Peek at current audio samples without finalizing the recording.
    ///
    /// This performs a non-destructive read of all samples written so far,
    /// including samples from all segments if the recording has been rotated.
    /// The recording continues normally after this call.
    ///
    /// # Returns
    ///
    /// - `Ok(Vec<f32>)`: All audio samples written so far
    /// - `Err(AudioError)`: If unable to read from WAV file(s)
    ///
    /// # Note
    ///
    /// This method calls `WavWriter::flush()` which updates the WAV header
    /// with correct data sizes and flushes the BufWriter to disk, then restores
    /// the write position. The recording continues after this call.
    pub fn peek_samples(&mut self) -> Result<Vec<f32>, AudioError> {
        // Flush the writer: updates WAV header with correct data_size, flushes
        // the BufWriter to disk, then restores the write position so recording
        // can continue. Without this, BufWriter holds samples in its 8KB memory
        // buffer and the WAV header on disk says data_size=0.
        self.writer
            .flush()
            .map_err(|e| AudioError::new(format!("Failed to flush writer for peek: {}", e)))?;

        // Diagnostic: log file size vs expected to detect corrupt/truncated WAV
        if let Ok(meta) = std::fs::metadata(&self.temp_path) {
            let expected_bytes = self.sample_count * 4 + 44; // 4 bytes per f32 + WAV header
            tracing::debug!(
                "Peek: file={}B, expected~{}B, delta={}B",
                meta.len(),
                expected_bytes,
                meta.len() as i64 - expected_bytes as i64
            );
        }

        tracing::debug!(
            "Peeking {} samples from {} segment(s)",
            self.sample_count,
            self.segment_paths.len()
        );

        // Read samples from all segments
        let mut all_samples = Vec::with_capacity(self.sample_count);

        for (idx, path) in self.segment_paths.iter().enumerate() {
            match hound::WavReader::open(path) {
                Ok(reader) => {
                    let samples: Vec<f32> = reader
                        .into_samples::<f32>()
                        .filter_map(|s| s.ok())
                        .collect();

                    tracing::debug!(
                        "Read {} samples from segment {} ({:?})",
                        samples.len(),
                        idx,
                        path
                    );

                    all_samples.extend(samples);
                }
                Err(e) => {
                    tracing::warn!("Could not read segment {} ({:?}): {}", idx, path, e);
                }
            }
        }

        tracing::debug!("Peeked total {} samples from disk", all_samples.len());

        Ok(all_samples)
    }

    /// Peek only NEW audio samples written since the given offset.
    ///
    /// Unlike `peek_samples()` which re-reads all samples from disk (O(n) growing),
    /// this method skips already-seen samples, making it O(delta) per call.
    /// Use this for periodic snapshots taken while recording.
    ///
    /// # Arguments
    /// * `sample_offset` - Number of samples already seen (skip these)
    ///
    /// # Returns
    /// * `Ok((new_samples, new_total))` - New samples and the updated total sample count
    pub fn peek_samples_since(
        &mut self,
        sample_offset: usize,
    ) -> Result<(Vec<f32>, usize), AudioError> {
        self.writer.flush().map_err(|e| {
            AudioError::new(format!(
                "Failed to flush writer for incremental peek: {}",
                e
            ))
        })?;

        let total = self.sample_count;
        if sample_offset >= total {
            return Ok((vec![], total));
        }

        // Determine which segment(s) contain the new samples
        // For single-segment recordings (the common case), just skip in the current file
        let mut remaining_offset = sample_offset;
        let mut new_samples = Vec::with_capacity(total - sample_offset);

        for (idx, path) in self.segment_paths.iter().enumerate() {
            match hound::WavReader::open(path) {
                Ok(reader) => {
                    let segment_samples: usize = reader.len() as usize;

                    if remaining_offset >= segment_samples {
                        // This entire segment was already seen
                        remaining_offset -= segment_samples;
                        continue;
                    }

                    // Read only unseen samples from this segment
                    let samples: Vec<f32> = reader
                        .into_samples::<f32>()
                        .skip(remaining_offset)
                        .filter_map(|s| s.ok())
                        .collect();

                    remaining_offset = 0;
                    new_samples.extend(samples);
                }
                Err(e) => {
                    tracing::warn!("Could not read segment {} ({:?}): {}", idx, path, e);
                }
            }
        }

        // TRACE, not DEBUG: fires every ~200 ms during recording and drowns
        // out every other log at the DEBUG level. Enable with RUST_LOG=trace
        // only when specifically debugging the incremental-peek path.
        tracing::trace!(
            "Incremental peek: offset={}, new={}, total={}",
            sample_offset,
            new_samples.len(),
            total
        );

        Ok((new_samples, total))
    }

    /// Discard recording and clean up temp files.
    pub fn discard(self) -> Result<(), AudioError> {
        // Drop writer first to release file handle
        drop(self.writer);

        // Clean up all segment files
        for path in &self.segment_paths {
            if path.exists() {
                if let Err(e) = std::fs::remove_file(path) {
                    tracing::warn!("Failed to remove temp file {:?}: {}", path, e);
                }
            }
        }

        tracing::info!(
            "Discarded recording, cleaned up {} files",
            self.segment_paths.len()
        );
        Ok(())
    }
}

/// Clean up temp files after transcription is complete.
pub fn cleanup_temp_files(paths: &[PathBuf]) {
    for path in paths {
        if path.exists() {
            if let Err(e) = std::fs::remove_file(path) {
                tracing::warn!("Failed to cleanup temp file {:?}: {}", path, e);
            } else {
                tracing::debug!("Cleaned up temp file: {:?}", path);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_writer_creation() {
        let writer = StreamingAudioWriter::new(16000);
        assert!(writer.is_ok());
        let writer = writer.unwrap();
        assert_eq!(writer.sample_count(), 0);
        assert_eq!(writer.duration_seconds(), 0.0);
        // Cleanup
        let _ = writer.discard();
    }

    #[test]
    fn test_write_and_finalize() {
        let mut writer = StreamingAudioWriter::new(16000).unwrap();

        // Write some samples
        let samples: Vec<f32> = (0..1600).map(|i| (i as f32 / 100.0).sin() * 0.5).collect();
        writer.write_samples(&samples).unwrap();

        assert_eq!(writer.sample_count(), 1600);
        assert!((writer.duration_seconds() - 0.1).abs() < 0.001);

        // Finalize and read back
        let (paths, read_samples) = writer.finalize().unwrap();
        assert_eq!(read_samples.len(), 1600);

        // Verify samples match (within floating point tolerance)
        for (orig, read) in samples.iter().zip(read_samples.iter()) {
            assert!((orig - read).abs() < 0.0001);
        }

        // Cleanup
        cleanup_temp_files(&paths);
    }

    #[test]
    fn finalize_paths_closes_wav_without_readback() {
        let mut writer = StreamingAudioWriter::new(16000).unwrap();
        let samples = [0.0, 0.25, -0.5, 0.75];
        writer.write_samples(&samples).unwrap();
        let paths = writer.finalize_paths().unwrap();
        let reader = hound::WavReader::open(&paths[0]).unwrap();
        let recorded: Vec<f32> = reader.into_samples::<f32>().map(Result::unwrap).collect();
        assert_eq!(recorded, samples);
        cleanup_temp_files(&paths);
    }

    #[test]
    fn test_discard() {
        let mut writer = StreamingAudioWriter::new(16000).unwrap();
        let samples: Vec<f32> = (0..100).map(|i| i as f32 / 100.0).collect();
        writer.write_samples(&samples).unwrap();

        let paths = writer.paths().to_vec();
        assert!(paths[0].exists());

        writer.discard().unwrap();
        assert!(!paths[0].exists());
    }
}
