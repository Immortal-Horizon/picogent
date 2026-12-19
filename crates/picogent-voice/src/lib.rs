//! State machine shared by Picogent's lightweight dictation and full voice modes.

use picogent_audio::AudioBuffer;
use picogent_stt::SpeechRecognizer;
use picogent_tts::SpeechSynthesizer;

/// Voice interaction enabled for the current UI session.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum VoiceMode {
    /// No audio capture or speech playback.
    #[default]
    Off,
    /// Push-to-talk transcription inserts text into the normal composer.
    Dictation,
    /// Push-to-talk or hands-free conversation with spoken assistant replies.
    Full,
}

impl VoiceMode {
    #[must_use]
    pub const fn enabled(self) -> bool {
        !matches!(self, Self::Off)
    }

    #[must_use]
    pub const fn speaks_replies(self) -> bool {
        matches!(self, Self::Full)
    }
}

/// The voice status shown continuously in the TUI.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum VoicePhase {
    #[default]
    Idle,
    Listening,
    Transcribing,
    Thinking,
    Speaking,
    Error(String),
}

/// Activation style used while full voice mode is active.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ActivationMode {
    #[default]
    PushToTalk,
    HandsFree,
}

/// Whether an assistant turn should use speech-natural response guidance.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ResponseStyle {
    #[default]
    Text,
    Spoken,
}

impl ResponseStyle {
    #[must_use]
    pub const fn system_instruction(self) -> Option<&'static str> {
        match self {
            Self::Text => None,
            Self::Spoken => Some(
                "The user is interacting by voice. Respond in natural spoken language: use clear, concise sentences, avoid markdown tables and decorative formatting, and say code or paths in a way that is understandable when read aloud. Keep all reasoning, safety checks, and tool-use standards unchanged.",
            ),
        }
    }
}

/// State held by the active TUI voice controller.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct VoiceState {
    pub mode: VoiceMode,
    pub activation: ActivationMode,
    pub phase: VoicePhase,
}

/// The speech engines selected by the embedding application.
pub struct VoiceBackends {
    pub recognizer: Option<Box<dyn SpeechRecognizer>>,
    pub synthesizer: Option<Box<dyn SpeechSynthesizer>>,
    pub vad: Option<Box<dyn picogent_vad::VoiceActivityDetector>>,
}

impl VoiceBackends {
    pub fn new(recognizer: impl SpeechRecognizer + 'static) -> Self {
        Self { recognizer: Some(Box::new(recognizer)), synthesizer: None, vad: None }
    }

    #[must_use]
    pub fn empty() -> Self {
        Self { recognizer: None, synthesizer: None, vad: None }
    }

    #[must_use]
    pub fn with_synthesizer(mut self, synthesizer: impl SpeechSynthesizer + 'static) -> Self {
        self.synthesizer = Some(Box::new(synthesizer));
        self
    }

    #[must_use]
    pub fn with_vad(mut self, vad: impl picogent_vad::VoiceActivityDetector + 'static) -> Self {
        self.vad = Some(Box::new(vad));
        self
    }

    #[must_use]
    pub fn can_speak(&self) -> bool {
        self.synthesizer.is_some()
    }

    #[must_use]
    pub fn can_transcribe(&self) -> bool {
        self.recognizer.is_some()
    }

    #[must_use]
    pub fn can_detect_speech(&self) -> bool {
        self.vad.is_some()
    }

    pub fn transcribe(
        &mut self,
        audio: &AudioBuffer,
    ) -> Result<picogent_stt::Transcript, picogent_stt::SttError> {
        self.recognizer
            .as_mut()
            .ok_or_else(|| picogent_stt::SttError("local STT backend is not configured".into()))?
            .transcribe(audio)
    }

    pub fn synthesize(
        &mut self,
        text: &str,
    ) -> Result<Option<AudioBuffer>, picogent_tts::TtsError> {
        self.synthesizer.as_mut().map(|backend| backend.synthesize(text)).transpose()
    }
}

impl VoiceState {
    pub fn set_mode(&mut self, mode: VoiceMode) {
        self.mode = mode;
        self.phase = VoicePhase::Idle;
        if mode != VoiceMode::Full {
            self.activation = ActivationMode::PushToTalk;
        }
    }

    #[must_use]
    pub const fn response_style(&self) -> ResponseStyle {
        if self.mode.speaks_replies() { ResponseStyle::Spoken } else { ResponseStyle::Text }
    }

    #[must_use]
    pub fn status_text(&self) -> Option<String> {
        let mode = match self.mode {
            VoiceMode::Off => return None,
            VoiceMode::Dictation => "dictation",
            VoiceMode::Full => "voice",
        };
        let phase = match &self.phase {
            VoicePhase::Idle if self.activation == ActivationMode::PushToTalk => "Ctrl+G to talk",
            VoicePhase::Idle => "waiting for speech",
            VoicePhase::Listening => "listening",
            VoicePhase::Transcribing => "transcribing",
            VoicePhase::Thinking => "thinking",
            VoicePhase::Speaking => "speaking · Ctrl+G to interrupt",
            VoicePhase::Error(error) => return Some(format!("{mode} unavailable · {error}")),
        };
        Some(format!("{mode} · {phase}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lightweight_dictation_does_not_change_response_style() {
        let mut state = VoiceState::default();
        state.set_mode(VoiceMode::Dictation);
        assert_eq!(state.response_style(), ResponseStyle::Text);
        assert_eq!(state.status_text().as_deref(), Some("dictation · Ctrl+G to talk"));
    }

    #[test]
    fn full_voice_uses_spoken_style_and_reports_activity() {
        let mut state = VoiceState::default();
        state.set_mode(VoiceMode::Full);
        assert_eq!(state.response_style(), ResponseStyle::Spoken);
        state.phase = VoicePhase::Listening;
        assert_eq!(state.status_text().as_deref(), Some("voice · listening"));
    }

    #[test]
    fn hands_free_activation_remains_explicit_and_visible() {
        let mut state = VoiceState::default();
        state.set_mode(VoiceMode::Full);
        state.activation = ActivationMode::HandsFree;
        state.phase = VoicePhase::Listening;
        assert_eq!(state.response_style(), ResponseStyle::Spoken);
        assert_eq!(state.status_text().as_deref(), Some("voice · listening"));
    }

    #[test]
    fn voice_backends_can_run_tts_without_an_stt_backend() {
        struct StubSynthesizer;

        impl picogent_tts::SpeechSynthesizer for StubSynthesizer {
            fn synthesize(&mut self, _text: &str) -> Result<AudioBuffer, picogent_tts::TtsError> {
                Err(picogent_tts::TtsError("test synthesizer".into()))
            }
        }

        let mut backends = VoiceBackends::empty().with_synthesizer(StubSynthesizer);
        let audio = AudioBuffer::new(16_000, vec![0.0]).unwrap();

        assert!(backends.can_speak());
        assert!(!backends.can_transcribe());
        assert_eq!(
            backends.transcribe(&audio).unwrap_err().to_string(),
            "local STT backend is not configured"
        );
    }

    #[test]
    fn leaving_full_mode_resets_hands_free_activation() {
        let mut state = VoiceState {
            mode: VoiceMode::Full,
            activation: ActivationMode::HandsFree,
            ..Default::default()
        };
        state.set_mode(VoiceMode::Off);
        assert_eq!(state.activation, ActivationMode::PushToTalk);
        assert_eq!(state.status_text(), None);
    }
}
