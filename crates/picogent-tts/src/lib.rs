//! Host-neutral interfaces for text-to-speech engines.

use picogent_audio::AudioBuffer;
use std::fmt;

/// Text-to-speech backend.
pub trait SpeechSynthesizer: Send {
    /// Produces mono audio for a completed assistant response segment.
    fn synthesize(&mut self, text: &str) -> Result<AudioBuffer, TtsError>;
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TtsError(pub String);

impl fmt::Display for TtsError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for TtsError {}
