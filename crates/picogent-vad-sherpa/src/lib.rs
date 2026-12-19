//! Offline VAD backed by Sherpa-ONNX Silero models.

#[cfg(feature = "sherpa")]
use picogent_audio::AudioBuffer;
#[cfg(feature = "sherpa")]
use picogent_vad::{VadError, VadOutput, VoiceActivityDetector};
#[cfg(feature = "sherpa")]
use sherpa_onnx::{SileroVadModelConfig, VadModelConfig};
#[cfg(feature = "sherpa")]
use std::path::{Path, PathBuf};

/// User-provided local Silero VAD model file.
#[cfg(feature = "sherpa")]
#[derive(Clone, Debug)]
pub struct SileroVadFiles {
    pub model: PathBuf,
}

#[cfg(feature = "sherpa")]
impl SileroVadFiles {
    pub fn new(model: impl Into<PathBuf>) -> Result<Self, VadError> {
        let files = Self { model: model.into() };
        if !Path::new(&files.model).is_file() {
            return Err(VadError(format!("VAD model file is missing: {}", files.model.display())));
        }
        Ok(files)
    }
}

/// Streaming Silero VAD with 16 kHz internal audio and bounded utterance duration.
#[cfg(feature = "sherpa")]
pub struct SherpaSileroVad {
    detector: sherpa_onnx::VoiceActivityDetector,
}

#[cfg(feature = "sherpa")]
impl SherpaSileroVad {
    pub fn new(files: &SileroVadFiles) -> Result<Self, VadError> {
        let mut config = VadModelConfig::default();
        config.sample_rate = 16_000;
        config.num_threads = 1;
        config.silero_vad = SileroVadModelConfig {
            model: Some(files.model.to_string_lossy().into_owned()),
            threshold: 0.5,
            min_silence_duration: 0.45,
            min_speech_duration: 0.15,
            window_size: 512,
            max_speech_duration: 30.0,
        };
        let detector = sherpa_onnx::VoiceActivityDetector::create(&config, 30.0)
            .ok_or_else(|| VadError("Sherpa-ONNX could not load the Silero VAD model".into()))?;
        Ok(Self { detector })
    }

    fn take_completed(&self) -> Result<Vec<AudioBuffer>, VadError> {
        let mut segments = Vec::new();
        while let Some(segment) = self.detector.front() {
            let samples = segment.samples().to_vec();
            segments.push(
                AudioBuffer::new(16_000, samples).map_err(|error| VadError(error.to_string()))?,
            );
            self.detector.pop();
        }
        Ok(segments)
    }
}

#[cfg(feature = "sherpa")]
impl VoiceActivityDetector for SherpaSileroVad {
    fn accept(&mut self, audio: &AudioBuffer) -> Result<VadOutput, VadError> {
        if audio.is_empty() {
            return Ok(VadOutput {
                speech_active: self.detector.detected(),
                completed_segments: vec![],
            });
        }
        let audio = audio.resample_to(16_000).map_err(|error| VadError(error.to_string()))?;
        self.detector.accept_waveform(audio.samples());
        Ok(VadOutput {
            speech_active: self.detector.detected(),
            completed_segments: self.take_completed()?,
        })
    }

    fn flush(&mut self) -> Result<Vec<AudioBuffer>, VadError> {
        self.detector.flush();
        self.take_completed()
    }
}
