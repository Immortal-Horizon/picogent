//! Picogent's terminal frontend, implemented as a daemon IPC client.

pub use picogent_client::{
    checkpoints, coding_plan, config_model, daemon, paths, prompt_layers, security_policy,
    settings, theme,
};

pub mod runtime {
    pub use picogent_client::runtime::UiRuntime;
}

pub mod tui;

/// Loads configured local voice backends and runs bounded, hardware-free smoke
/// checks. Audio devices are intentionally not touched here; this is suitable
/// for `picogent voice status --verify` and CI diagnostics.
#[cfg(feature = "voice-sherpa")]
pub fn verify_voice_models(voice: &serde_json::Value) -> serde_json::Value {
    use picogent_audio::AudioBuffer;
    use picogent_stt::SpeechRecognizer;
    use picogent_tts::SpeechSynthesizer;
    use picogent_vad::VoiceActivityDetector;
    use std::sync::Arc;

    let silence = AudioBuffer::new(16_000, Arc::<[f32]>::from(vec![0.0; 16_000]))
        .expect("verification audio has a valid fixed sample rate");
    let mut report = serde_json::Map::new();

    let stt = voice.get("stt");
    report.insert(
        "stt".into(),
        match (
            stt.and_then(|value| value.get("encoder")).and_then(serde_json::Value::as_str),
            stt.and_then(|value| value.get("decoder")).and_then(serde_json::Value::as_str),
            stt.and_then(|value| value.get("tokens")).and_then(serde_json::Value::as_str),
        ) {
            (Some(encoder), Some(decoder), Some(tokens)) => {
                let language = stt
                    .and_then(|value| value.get("language"))
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("en");
                match picogent_stt_sherpa::WhisperModelFiles::new(encoder, decoder, tokens, language)
                    .and_then(|files| picogent_stt_sherpa::SherpaWhisperRecognizer::new(&files))
                {
                    Ok(mut recognizer) => match recognizer.transcribe(&silence) {
                        Ok(transcript) => serde_json::json!({
                            "status": "passed",
                            "loaded": true,
                            "smoke": "transcribe_silence",
                            "text": transcript.text,
                        }),
                        Err(error) => serde_json::json!({
                            "status": "loaded_but_smoke_failed",
                            "loaded": true,
                            "smoke": "transcribe_silence",
                            "error": error.to_string(),
                        }),
                    },
                    Err(error) => serde_json::json!({ "status": "load_failed", "loaded": false, "error": error.to_string() }),
                }
            }
            _ => serde_json::json!({ "status": "not_configured", "loaded": false }),
        },
    );

    let tts = voice.get("tts");
    report.insert(
        "tts".into(),
        match (
            tts.and_then(|value| value.get("model")).and_then(serde_json::Value::as_str),
            tts.and_then(|value| value.get("tokens")).and_then(serde_json::Value::as_str),
        ) {
            (Some(model), Some(tokens)) => {
                let files = picogent_tts_sherpa::VitsVoiceFiles::new(
                    model,
                    tokens,
                    tts.and_then(|value| value.get("lexicon"))
                        .and_then(serde_json::Value::as_str)
                        .map(std::path::PathBuf::from),
                )
                .and_then(|files| {
                    let files = match tts
                        .and_then(|value| value.get("dict_dir"))
                        .and_then(serde_json::Value::as_str)
                    {
                        Some(path) => files.with_dict_dir(path)?,
                        None => files,
                    };
                    files.with_speaker_id(
                        tts.and_then(|value| value.get("speaker_id"))
                            .and_then(serde_json::Value::as_i64)
                            .unwrap_or(0) as i32,
                    )
                })
                .and_then(|files| picogent_tts_sherpa::SherpaVitsSynthesizer::new(&files));
                match files {
                    Ok(mut synthesizer) => match synthesizer.synthesize("Picogent voice verification") {
                        Ok(audio) => serde_json::json!({
                            "status": "passed",
                            "loaded": true,
                            "smoke": "synthesize_short_text",
                            "sample_rate": audio.sample_rate(),
                            "duration_seconds": audio.duration_seconds(),
                        }),
                        Err(error) => serde_json::json!({
                            "status": "loaded_but_smoke_failed",
                            "loaded": true,
                            "smoke": "synthesize_short_text",
                            "error": error.to_string(),
                        }),
                    },
                    Err(error) => serde_json::json!({ "status": "load_failed", "loaded": false, "error": error.to_string() }),
                }
            }
            _ => serde_json::json!({ "status": "not_configured", "loaded": false }),
        },
    );

    let vad = voice.get("vad");
    report.insert(
        "vad".into(),
        match vad
            .and_then(|value| value.get("model"))
            .and_then(serde_json::Value::as_str)
        {
            Some(model) => match picogent_vad_sherpa::SileroVadFiles::new(model)
                .and_then(|files| picogent_vad_sherpa::SherpaSileroVad::new(&files))
            {
                Ok(mut detector) => match detector.accept(&silence) {
                    Ok(result) => serde_json::json!({
                        "status": "passed",
                        "loaded": true,
                        "smoke": "accept_silence",
                        "speech_active": result.speech_active,
                    }),
                    Err(error) => serde_json::json!({
                        "status": "loaded_but_smoke_failed",
                        "loaded": true,
                        "smoke": "accept_silence",
                        "error": error.to_string(),
                    }),
                },
                Err(error) => serde_json::json!({ "status": "load_failed", "loaded": false, "error": error.to_string() }),
            },
            None => serde_json::json!({ "status": "not_configured", "loaded": false }),
        },
    );
    serde_json::Value::Object(report)
}

#[cfg(not(feature = "voice-sherpa"))]
pub fn verify_voice_models(_voice: &serde_json::Value) -> serde_json::Value {
    serde_json::json!({
        "status": "backend_unavailable",
        "error": "rebuild Picogent with --features voice-sherpa to load local models"
    })
}
