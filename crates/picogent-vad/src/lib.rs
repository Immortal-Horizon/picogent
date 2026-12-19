//! Host-neutral voice activity detection contracts.

use picogent_audio::AudioBuffer;
use std::fmt;

/// One result from feeding a short microphone buffer to a VAD backend.
#[derive(Clone, Debug, PartialEq)]
pub struct VadOutput {
    /// Whether the detector currently considers the microphone speech-active.
    pub speech_active: bool,
    /// Utterances whose trailing silence threshold has been reached.
    pub completed_segments: Vec<AudioBuffer>,
}

/// A local voice activity detector.
pub trait VoiceActivityDetector: Send {
    /// Feeds a short mono buffer and returns state transitions and completed utterances.
    fn accept(&mut self, audio: &AudioBuffer) -> Result<VadOutput, VadError>;

    /// Flushes a final utterance when capture ends.
    fn flush(&mut self) -> Result<Vec<AudioBuffer>, VadError>;
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VadError(pub String);

impl fmt::Display for VadError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for VadError {}
