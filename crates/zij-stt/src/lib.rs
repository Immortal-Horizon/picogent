//! Host-neutral interfaces for speech-to-text engines.

use std::fmt;
use zij_audio::AudioBuffer;

/// A transcript returned by an STT backend.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Transcript {
    pub text: String,
    pub language: Option<String>,
}

/// Speech recognition backend.
pub trait SpeechRecognizer: Send {
    /// Converts one completed recording into text.
    fn transcribe(&mut self, audio: &AudioBuffer) -> Result<Transcript, SttError>;
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SttError(pub String);

impl fmt::Display for SttError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for SttError {}
