//! Shared audio data types for capture, speech recognition, and playback.

use std::fmt;
use std::sync::Arc;

mod device;

pub use device::{
    AudioCapture, AudioDeviceProbe, AudioDeviceStatus, AudioPlayback, probe_default_devices,
};

/// Audio samples normalized to mono, 32-bit floating point values in `[-1, 1]`.
#[derive(Clone, Debug, PartialEq)]
pub struct AudioBuffer {
    sample_rate: u32,
    samples: Arc<[f32]>,
}

impl AudioBuffer {
    /// Creates a buffer after validating its sample rate and samples.
    ///
    /// # Errors
    ///
    /// Returns an error for unsupported sample rates or non-finite/out-of-range samples.
    pub fn new(sample_rate: u32, samples: impl Into<Arc<[f32]>>) -> Result<Self, AudioError> {
        if !(8_000..=192_000).contains(&sample_rate) {
            return Err(AudioError::InvalidSampleRate(sample_rate));
        }
        let samples = samples.into();
        if samples.iter().any(|sample| !sample.is_finite() || !(-1.0..=1.0).contains(sample)) {
            return Err(AudioError::InvalidSample);
        }
        Ok(Self { sample_rate, samples })
    }

    #[must_use]
    pub const fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    #[must_use]
    pub fn samples(&self) -> &[f32] {
        &self.samples
    }

    #[must_use]
    pub fn shared_samples(&self) -> Arc<[f32]> {
        Arc::clone(&self.samples)
    }

    #[must_use]
    pub fn duration_seconds(&self) -> f64 {
        self.samples.len() as f64 / f64::from(self.sample_rate)
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.samples.is_empty()
    }

    /// Resamples this mono buffer with linear interpolation.
    ///
    /// # Errors
    ///
    /// Returns an error if the requested sample rate is outside the supported range.
    pub fn resample_to(&self, sample_rate: u32) -> Result<Self, AudioError> {
        if !(8_000..=192_000).contains(&sample_rate) {
            return Err(AudioError::InvalidSampleRate(sample_rate));
        }
        if sample_rate == self.sample_rate || self.samples.is_empty() {
            return Self::new(sample_rate, Arc::clone(&self.samples));
        }

        let target_len =
            self.samples.len() as u128 * u128::from(sample_rate) / u128::from(self.sample_rate);
        if target_len > usize::MAX as u128 {
            return Err(AudioError::BufferTooLarge);
        }
        let target_len = target_len as usize;
        let mut samples = Vec::with_capacity(target_len);
        for target_index in 0..target_len {
            let source_position =
                target_index as f64 * f64::from(self.sample_rate) / f64::from(sample_rate);
            let left = (source_position.floor() as usize).min(self.samples.len() - 1);
            let right = (left + 1).min(self.samples.len() - 1);
            let fraction = (source_position - left as f64) as f32;
            samples.push(self.samples[left] * (1.0 - fraction) + self.samples[right] * fraction);
        }
        Self::new(sample_rate, Arc::<[f32]>::from(samples))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AudioError {
    InvalidSampleRate(u32),
    InvalidSample,
    BufferTooLarge,
    DeviceUnavailable,
    UnsupportedSampleFormat(String),
    InvalidChannelCount,
    CaptureOverflowed,
    StreamFailed,
    RecordingTooLong,
    EmptyRecording,
    Stream(String),
}

impl fmt::Display for AudioError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidSampleRate(rate) => {
                write!(formatter, "unsupported audio sample rate: {rate}")
            }
            Self::InvalidSample => {
                formatter.write_str("audio samples must be finite values in [-1, 1]")
            }
            Self::BufferTooLarge => formatter.write_str("resampled audio buffer is too large"),
            Self::DeviceUnavailable => formatter.write_str("no default audio device is available"),
            Self::UnsupportedSampleFormat(format) => {
                write!(formatter, "unsupported audio sample format: {format}")
            }
            Self::InvalidChannelCount => formatter.write_str("audio device reported no channels"),
            Self::CaptureOverflowed => {
                formatter.write_str("microphone capture overflowed; retry recording")
            }
            Self::StreamFailed => formatter.write_str("audio device stream failed"),
            Self::RecordingTooLong => formatter.write_str("recording exceeded the 60-second limit"),
            Self::EmptyRecording => formatter.write_str("recording contains no audio samples"),
            Self::Stream(error) => write!(formatter, "audio device error: {error}"),
        }
    }
}

impl std::error::Error for AudioError {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn buffer_checks_rate_and_sample_bounds() {
        assert!(AudioBuffer::new(16_000, Arc::<[f32]>::from([0.0, -1.0, 1.0])).is_ok());
        assert_eq!(
            AudioBuffer::new(7_999, Arc::<[f32]>::from([])).unwrap_err(),
            AudioError::InvalidSampleRate(7_999)
        );
        assert_eq!(
            AudioBuffer::new(16_000, Arc::<[f32]>::from([f32::NAN])).unwrap_err(),
            AudioError::InvalidSample
        );
    }

    #[test]
    fn resampling_preserves_duration_and_endpoints() {
        let input = AudioBuffer::new(8_000, Arc::<[f32]>::from([0.0, 1.0, 0.0, -1.0])).unwrap();
        let output = input.resample_to(16_000).unwrap();
        assert_eq!(output.samples().len(), 8);
        assert_eq!(output.samples()[0], 0.0);
        assert_eq!(*output.samples().last().unwrap(), -1.0);
        assert!((input.duration_seconds() - output.duration_seconds()).abs() < 0.000_001);
    }
}
