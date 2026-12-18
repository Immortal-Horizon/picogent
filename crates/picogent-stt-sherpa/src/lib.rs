//! Local speech recognition backed by Sherpa-ONNX.

#[cfg(feature = "sherpa")]
use picogent_audio::AudioBuffer;
#[cfg(feature = "sherpa")]
use picogent_stt::{SpeechRecognizer, SttError, Transcript};
#[cfg(feature = "sherpa")]
use sherpa_onnx::{OfflineRecognizer, OfflineRecognizerConfig, OfflineWhisperModelConfig};
#[cfg(feature = "sherpa")]
use std::path::{Path, PathBuf};

/// Paths for a Whisper-family Sherpa-ONNX model.
#[cfg(feature = "sherpa")]
#[derive(Clone, Debug)]
pub struct WhisperModelFiles {
    pub encoder: PathBuf,
    pub decoder: PathBuf,
    pub tokens: PathBuf,
    pub language: String,
}

#[cfg(feature = "sherpa")]
impl WhisperModelFiles {
    pub fn new(
        encoder: impl Into<PathBuf>,
        decoder: impl Into<PathBuf>,
        tokens: impl Into<PathBuf>,
        language: impl Into<String>,
    ) -> Result<Self, SttError> {
        let files = Self {
            encoder: encoder.into(),
            decoder: decoder.into(),
            tokens: tokens.into(),
            language: language.into(),
        };
        for path in [&files.encoder, &files.decoder, &files.tokens] {
            if !Path::new(path).is_file() {
                return Err(SttError(format!("speech model file is missing: {}", path.display())));
            }
        }
        if files.language.trim().is_empty() {
            return Err(SttError("speech model language must not be empty".into()));
        }
        Ok(files)
    }
}

/// Offline Whisper recognizer. It never sends recorded audio over a network.
#[cfg(feature = "sherpa")]
pub struct SherpaWhisperRecognizer {
    recognizer: OfflineRecognizer,
}

#[cfg(feature = "sherpa")]
impl SherpaWhisperRecognizer {
    pub fn new(files: &WhisperModelFiles) -> Result<Self, SttError> {
        let mut config = OfflineRecognizerConfig::default();
        config.model_config.whisper = OfflineWhisperModelConfig {
            encoder: Some(files.encoder.to_string_lossy().into_owned()),
            decoder: Some(files.decoder.to_string_lossy().into_owned()),
            language: Some(files.language.clone()),
            task: Some("transcribe".into()),
            ..Default::default()
        };
        config.model_config.tokens = Some(files.tokens.to_string_lossy().into_owned());
        config.model_config.num_threads = 2;
        let recognizer = OfflineRecognizer::create(&config)
            .ok_or_else(|| SttError("Sherpa-ONNX could not load the Whisper model".into()))?;
        Ok(Self { recognizer })
    }
}

#[cfg(feature = "sherpa")]
impl SpeechRecognizer for SherpaWhisperRecognizer {
    fn transcribe(&mut self, audio: &AudioBuffer) -> Result<Transcript, SttError> {
        if audio.is_empty() {
            return Err(SttError("cannot transcribe an empty recording".into()));
        }
        let audio = audio.resample_to(16_000).map_err(|error| SttError(error.to_string()))?;
        let stream = self.recognizer.create_stream();
        stream.accept_waveform(16_000, audio.samples());
        self.recognizer.decode(&stream);
        let result = stream
            .get_result()
            .ok_or_else(|| SttError("Sherpa-ONNX returned no transcription".into()))?;
        let language = (!result.lang.trim().is_empty()).then_some(result.lang);
        Ok(Transcript { text: result.text.trim().to_owned(), language })
    }
}
