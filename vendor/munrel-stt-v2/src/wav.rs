// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
use std::{error::Error, fmt, path::Path};

use crate::SAMPLE_RATE_HZ;

#[derive(Debug)]
pub enum WavError {
    Decode(hound::Error),
    Empty,
    InvalidChannelCount(u16),
}

impl fmt::Display for WavError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Decode(error) => write!(formatter, "WAV decode failed: {error}"),
            Self::Empty => formatter.write_str("WAV contains no samples"),
            Self::InvalidChannelCount(channels) => {
                write!(formatter, "WAV has invalid channel count {channels}")
            }
        }
    }
}

impl Error for WavError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Decode(error) => Some(error),
            Self::Empty | Self::InvalidChannelCount(_) => None,
        }
    }
}

impl From<hound::Error> for WavError {
    fn from(value: hound::Error) -> Self {
        Self::Decode(value)
    }
}

/// Decode any PCM/float WAV, downmix it to mono, and resample it to the model rate.
pub fn read_wav_mono_16khz(path: impl AsRef<Path>) -> Result<Vec<f32>, WavError> {
    let mut reader = hound::WavReader::open(path)?;
    let spec = reader.spec();
    if spec.channels == 0 {
        return Err(WavError::InvalidChannelCount(spec.channels));
    }

    let interleaved = match spec.sample_format {
        hound::SampleFormat::Float => reader.samples::<f32>().collect::<Result<Vec<_>, _>>()?,
        hound::SampleFormat::Int if spec.bits_per_sample <= 16 => {
            let scale = (1_u32 << spec.bits_per_sample.saturating_sub(1)) as f32;
            reader
                .samples::<i16>()
                .map(|sample| sample.map(|value| value as f32 / scale))
                .collect::<Result<Vec<_>, _>>()?
        }
        hound::SampleFormat::Int => {
            let scale = (1_u64 << spec.bits_per_sample.saturating_sub(1)) as f32;
            reader
                .samples::<i32>()
                .map(|sample| sample.map(|value| value as f32 / scale))
                .collect::<Result<Vec<_>, _>>()?
        }
    };

    let mono = downmix_interleaved(&interleaved, spec.channels as usize);
    if mono.is_empty() {
        return Err(WavError::Empty);
    }
    Ok(resample_linear(&mono, spec.sample_rate, SAMPLE_RATE_HZ))
}

fn downmix_interleaved(input: &[f32], channels: usize) -> Vec<f32> {
    input
        .chunks_exact(channels)
        .map(|frame| frame.iter().copied().sum::<f32>() / channels as f32)
        .collect()
}

/// Deterministic linear resampler used only at the CLI/runtime boundary.
pub fn resample_linear(input: &[f32], source_rate: u32, target_rate: u32) -> Vec<f32> {
    if input.is_empty() || source_rate == 0 || target_rate == 0 {
        return Vec::new();
    }
    if source_rate == target_rate {
        return input.to_vec();
    }

    let output_len = ((input.len() as u64 * target_rate as u64) / source_rate as u64) as usize;
    let mut output = Vec::with_capacity(output_len);
    let step = source_rate as f64 / target_rate as f64;
    for index in 0..output_len {
        let position = index as f64 * step;
        let left = position.floor() as usize;
        let right = (left + 1).min(input.len() - 1);
        let fraction = (position - left as f64) as f32;
        output.push(input[left] + (input[right] - input[left]) * fraction);
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resamples_8khz_to_16khz_without_losing_endpoints() {
        let output = resample_linear(&[0.0, 1.0, 0.0, -1.0], 8_000, 16_000);
        assert_eq!(output.len(), 8);
        assert_eq!(&output[..4], &[0.0, 0.5, 1.0, 0.5]);
        assert_eq!(output[7], -1.0);
    }

    #[test]
    fn preserves_16khz_samples_exactly() {
        let input = [0.25, -0.5, 0.75];
        assert_eq!(resample_linear(&input, 16_000, 16_000), input);
    }

    #[test]
    fn downmixes_stereo_frames() {
        assert_eq!(
            downmix_interleaved(&[1.0, -1.0, 0.5, 0.25], 2),
            vec![0.0, 0.375]
        );
    }
}
