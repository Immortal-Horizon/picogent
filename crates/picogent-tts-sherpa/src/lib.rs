//! Local speech synthesis backed by Sherpa-ONNX.

#[cfg(feature = "sherpa")]
use picogent_audio::AudioBuffer;
#[cfg(feature = "sherpa")]
use picogent_tts::{SpeechSynthesizer, TtsError};
#[cfg(feature = "sherpa")]
use sherpa_onnx::{GenerationConfig, OfflineTts, OfflineTtsConfig, OfflineTtsVitsModelConfig};
#[cfg(feature = "sherpa")]
use std::path::{Path, PathBuf};

/// Files for a VITS-family Sherpa-ONNX voice.
#[cfg(feature = "sherpa")]
#[derive(Clone, Debug)]
pub struct VitsVoiceFiles {
    pub model: PathBuf,
    pub tokens: PathBuf,
    pub lexicon: Option<PathBuf>,
    pub dict_dir: Option<PathBuf>,
    pub speaker_id: i32,
}

#[cfg(feature = "sherpa")]
impl VitsVoiceFiles {
    pub fn new(
        model: impl Into<PathBuf>,
        tokens: impl Into<PathBuf>,
        lexicon: Option<PathBuf>,
    ) -> Result<Self, TtsError> {
        let files = Self {
            model: model.into(),
            tokens: tokens.into(),
            lexicon,
            dict_dir: None,
            speaker_id: 0,
        };
        for path in [&files.model, &files.tokens] {
            if !Path::new(path).is_file() {
                return Err(TtsError(format!("speech voice file is missing: {}", path.display())));
            }
        }
        if files.lexicon.as_ref().is_some_and(|path| !path.is_file()) {
            return Err(TtsError("configured speech lexicon file is missing".into()));
        }
        Ok(files)
    }

    pub fn with_dict_dir(mut self, path: impl Into<PathBuf>) -> Result<Self, TtsError> {
        let path = path.into();
        if !path.is_dir() {
            return Err(TtsError(format!(
                "speech dictionary directory is missing: {}",
                path.display()
            )));
        }
        self.dict_dir = Some(path);
        Ok(self)
    }

    pub fn with_speaker_id(mut self, speaker_id: i32) -> Result<Self, TtsError> {
        if speaker_id < 0 {
            return Err(TtsError("speech voice speaker ID cannot be negative".into()));
        }
        self.speaker_id = speaker_id;
        Ok(self)
    }
}

/// Offline VITS speech synthesizer. It never sends response text over a network.
#[cfg(feature = "sherpa")]
pub struct SherpaVitsSynthesizer {
    tts: OfflineTts,
    speaker_id: i32,
}

#[cfg(feature = "sherpa")]
impl SherpaVitsSynthesizer {
    pub fn new(files: &VitsVoiceFiles) -> Result<Self, TtsError> {
        let mut config = OfflineTtsConfig::default();
        config.model.vits = OfflineTtsVitsModelConfig {
            model: Some(files.model.to_string_lossy().into_owned()),
            tokens: Some(files.tokens.to_string_lossy().into_owned()),
            lexicon: files.lexicon.as_ref().map(|path| path.to_string_lossy().into_owned()),
            dict_dir: files.dict_dir.as_ref().map(|path| path.to_string_lossy().into_owned()),
            ..Default::default()
        };
        config.model.num_threads = 2;
        let tts = OfflineTts::create(&config)
            .ok_or_else(|| TtsError("Sherpa-ONNX could not load the speech voice".into()))?;
        Ok(Self { tts, speaker_id: files.speaker_id })
    }
}

#[cfg(feature = "sherpa")]
impl SpeechSynthesizer for SherpaVitsSynthesizer {
    fn synthesize(&mut self, text: &str) -> Result<AudioBuffer, TtsError> {
        let text = text.trim();
        if text.is_empty() {
            return Err(TtsError("cannot synthesize empty text".into()));
        }
        let generated = self
            .tts
            .generate_with_config::<fn(&[f32], f32) -> bool>(
                text,
                &GenerationConfig { sid: self.speaker_id, ..Default::default() },
                None,
            )
            .ok_or_else(|| TtsError("Sherpa-ONNX returned no speech audio".into()))?;
        let sample_rate = u32::try_from(generated.sample_rate())
            .map_err(|_| TtsError("Sherpa-ONNX returned an invalid sample rate".into()))?;
        let samples =
            generated.samples().iter().map(|sample| sample.clamp(-1.0, 1.0)).collect::<Vec<_>>();
        AudioBuffer::new(sample_rate, samples).map_err(|error| TtsError(error.to_string()))
    }
}
