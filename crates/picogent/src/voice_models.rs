use crate::cli::VoiceDownloadModelArg;
use sha2::{Digest, Sha256};
use std::io::Read;
use std::path::{Path, PathBuf};

#[derive(Clone, Copy)]
struct ModelFile {
    model: VoiceDownloadModelArg,
    name: &'static str,
    url: &'static str,
    bytes: u64,
    sha256: &'static str,
    config_key: &'static str,
}

const WHISPER_REVISION: &str = "d026532c022fa99fd789d6b32446a1df7b6bfc43";
const LJ_SPEECH_ARCHIVE_BYTES: u64 = 67_169_893;
const LJ_SPEECH_ARCHIVE_SHA256: &str =
    "3dfb4b759d8be032a4903a9538d128b0fda2a06ab1de6cbc2d93a97e2dd83dba";
const LJ_SPEECH_UNPACKED_BYTES: u64 = 81_529_587;
const LJ_SPEECH_ARCHIVE_URL: &str = "https://github.com/k2-fsa/sherpa-onnx/releases/download/tts-models/vits-piper-en_US-ljspeech-medium.tar.bz2";

const MODEL_FILES: &[ModelFile] = &[
    ModelFile {
        model: VoiceDownloadModelArg::WhisperTinyEn,
        name: "tiny.en-encoder.int8.onnx",
        url: "https://huggingface.co/csukuangfj/sherpa-onnx-whisper-tiny.en/resolve/d026532c022fa99fd789d6b32446a1df7b6bfc43/tiny.en-encoder.int8.onnx",
        bytes: 12_937_772,
        sha256: "0ce578b827c94a961aacb8fa14b02f096504b337e5c94be37c36238cbe3e8bc6",
        config_key: "extensions.picogent.voice.stt.encoder",
    },
    ModelFile {
        model: VoiceDownloadModelArg::WhisperTinyEn,
        name: "tiny.en-decoder.int8.onnx",
        url: "https://huggingface.co/csukuangfj/sherpa-onnx-whisper-tiny.en/resolve/d026532c022fa99fd789d6b32446a1df7b6bfc43/tiny.en-decoder.int8.onnx",
        bytes: 89_853_865,
        sha256: "06c0e6ff6348d427e51839219d1c886c18cfdf411e629e33f5e1679bff9c1527",
        config_key: "extensions.picogent.voice.stt.decoder",
    },
    ModelFile {
        model: VoiceDownloadModelArg::WhisperTinyEn,
        name: "tiny.en-tokens.txt",
        url: "https://huggingface.co/csukuangfj/sherpa-onnx-whisper-tiny.en/resolve/d026532c022fa99fd789d6b32446a1df7b6bfc43/tiny.en-tokens.txt",
        bytes: 835_554,
        sha256: "306cd27f03c1a714eca7108e03d66b7dc042abe8c258b44c199a7ed9838dd930",
        config_key: "extensions.picogent.voice.stt.tokens",
    },
    ModelFile {
        model: VoiceDownloadModelArg::SileroVad,
        name: "silero_vad.onnx",
        url: "https://github.com/k2-fsa/sherpa-onnx/releases/download/asr-models/silero_vad.onnx",
        bytes: 643_854,
        sha256: "9e2449e1087496d8d4caba907f23e0bd3f78d91fa552479bb9c23ac09cbb1fd6",
        config_key: "extensions.picogent.voice.vad.model",
    },
];

pub fn catalog_text() -> String {
    format!(
        "Curated local voice downloads (models are stored under the Picogent user data directory):\n\
         \n\
         whisper-tiny-en\n\
           English speech recognition · 103,627,191 bytes (98.8 MiB)\n\
           License: OpenAI Whisper upstream model is MIT. The Sherpa-ONNX conversion tooling is Apache-2.0; the pinned export repository does not declare separate license metadata.\n\
           Source revision: Hugging Face csukuangfj/sherpa-onnx-whisper-tiny.en @ {WHISPER_REVISION}\n\
         \n\
         silero-vad\n\
           Speech activity detection · 643,854 bytes (628.8 KiB)\n\
         License: Silero VAD upstream is MIT; the Sherpa-ONNX source is Apache-2.0. The release asset has no separate license file.\n\
           Source: k2-fsa/sherpa-onnx release asset silero_vad.onnx\n\
         \n\
         ljspeech-medium\n\
           English (US) speech synthesis · 67,169,893 download bytes; 81,529,587 bytes installed\n\
           License: the included model card identifies the LJSpeech dataset as Public Domain but does not state a separate weights license. The bundle also includes eSpeak NG data (GPL-3.0) and comes from Sherpa-ONNX (Apache-2.0).\n\
           Source: k2-fsa/sherpa-onnx VITS Piper LJSpeech medium release asset\n\
         \n\
         Use `picogent voice setup --download whisper-tiny-en`, `--download silero-vad`, or `--download ljspeech-medium`.\n\
         Manual TTS model, token, lexicon, dictionary-directory, and speaker-ID paths are also supported."
    )
}

pub fn status_report(voice: &serde_json::Value, backend_available: bool) -> serde_json::Value {
    let stt = model_group(
        voice,
        "stt",
        &["encoder", "decoder", "tokens"],
        &["encoder", "decoder", "tokens"],
        &[],
    );
    let tts = model_group(
        voice,
        "tts",
        &["model", "tokens"],
        &["model", "tokens"],
        &["lexicon", "dict_dir"],
    );
    let vad = model_group(voice, "vad", &["model"], &["model"], &[]);
    serde_json::json!({
        "backend": {
            "name": "Sherpa-ONNX",
            "available": backend_available,
            "build_hint": if backend_available { serde_json::Value::Null } else {
                serde_json::Value::String("rebuild Picogent with --features voice-sherpa".into())
            },
        },
        "stt": stt,
        "tts": tts,
        "vad": vad,
        "configuration": voice,
        "note": "File presence is checked; model compatibility, inference, microphone access, and speaker output are not tested by this command.",
    })
}

pub fn add_audio_device_probe(
    report: &mut serde_json::Value,
    probe: &picogent_audio::AudioDeviceProbe,
) {
    let to_json = |device: &picogent_audio::AudioDeviceStatus| {
        serde_json::json!({
            "available": device.available,
            "sample_rate": device.sample_rate,
            "channels": device.channels,
            "error": device.error,
        })
    };
    report["audio_devices"] = serde_json::json!({
        "input": to_json(&probe.input),
        "output": to_json(&probe.output),
        "probe_scope": "default device presence and format; no stream started",
    });
}

/// Explicitly opens the default microphone and speaker for a short bounded
/// diagnostic. This is separate from the read-only device probe and is only
/// called by `voice status --verify`.
pub fn verify_audio_devices() -> serde_json::Value {
    use std::sync::Arc;
    use std::time::Duration;

    let capture = match picogent_audio::AudioCapture::start_default() {
        Ok(capture) => {
            std::thread::sleep(Duration::from_millis(100));
            match capture.finish() {
                Ok(audio) => serde_json::json!({
                    "status": "passed",
                    "sample_rate": audio.sample_rate(),
                    "duration_seconds": audio.duration_seconds(),
                }),
                Err(error) => serde_json::json!({ "status": "failed", "error": error.to_string() }),
            }
        }
        Err(error) => serde_json::json!({ "status": "failed", "error": error.to_string() }),
    };

    let playback =
        match picogent_audio::AudioBuffer::new(16_000, Arc::<[f32]>::from(vec![0.0; 1_600]))
            .and_then(|audio| {
                picogent_audio::AudioPlayback::start_default(&audio)
                    .map(|playback| (audio, playback))
            }) {
            Ok((audio, mut playback)) => {
                std::thread::sleep(Duration::from_millis(150));
                let finished = playback.is_finished();
                playback.stop();
                serde_json::json!({
                    "status": "passed",
                    "sample_rate": audio.sample_rate(),
                    "duration_seconds": audio.duration_seconds(),
                    "completed": finished,
                })
            }
            Err(error) => serde_json::json!({ "status": "failed", "error": error.to_string() }),
        };
    serde_json::json!({ "microphone": capture, "speaker": playback })
}

fn model_group(
    voice: &serde_json::Value,
    group: &str,
    required: &[&str],
    files: &[&str],
    directories: &[&str],
) -> serde_json::Value {
    let mut assets = Vec::new();
    for name in files {
        assets.push(inspect_asset(voice, group, name, false));
    }
    for name in directories {
        assets.push(inspect_asset(voice, group, name, true));
    }

    let config = voice.get(group);
    let configured_required = required
        .iter()
        .filter(|name| {
            config.and_then(|value| value.get(**name)).and_then(|value| value.as_str()).is_some()
        })
        .count();
    let configured_any =
        assets.iter().any(|asset| asset.get("path").and_then(serde_json::Value::as_str).is_some());
    let missing_or_invalid = assets.iter().any(|asset| {
        matches!(
            asset.get("status").and_then(serde_json::Value::as_str),
            Some("missing" | "wrong_type")
        )
    });
    let state = if !configured_any {
        "not_configured"
    } else if configured_required != required.len() {
        "incomplete"
    } else if missing_or_invalid {
        "missing_files"
    } else {
        "files_present"
    };

    serde_json::json!({
        "status": state,
        "assets": assets,
    })
}

fn inspect_asset(
    voice: &serde_json::Value,
    group: &str,
    name: &str,
    directory: bool,
) -> serde_json::Value {
    let path =
        voice.get(group).and_then(|value| value.get(name)).and_then(serde_json::Value::as_str);
    let Some(path) = path else {
        return serde_json::json!({"name": name, "status": "not_configured"});
    };
    let path_buf = PathBuf::from(path);
    match std::fs::metadata(&path_buf) {
        Ok(metadata) if directory && metadata.is_dir() => {
            serde_json::json!({"name": name, "path": path, "status": "present"})
        }
        Ok(metadata) if !directory && metadata.is_file() => {
            serde_json::json!({"name": name, "path": path, "status": "present", "bytes": metadata.len()})
        }
        Ok(_) => serde_json::json!({"name": name, "path": path, "status": "wrong_type"}),
        Err(_) => serde_json::json!({"name": name, "path": path, "status": "missing"}),
    }
}

pub fn status_text(report: &serde_json::Value) -> String {
    let backend = report.get("backend").unwrap_or(&serde_json::Value::Null);
    let backend_name =
        backend.get("name").and_then(serde_json::Value::as_str).unwrap_or("voice backend");
    let available = backend.get("available").and_then(serde_json::Value::as_bool) == Some(true);
    let mut output = format!(
        "Voice local inference: {}\n",
        if available {
            format!("{backend_name} build enabled")
        } else {
            format!("{backend_name} backend not enabled")
        }
    );
    for (label, key) in [("STT", "stt"), ("TTS", "tts"), ("VAD", "vad")] {
        let group = report.get(key).unwrap_or(&serde_json::Value::Null);
        let state = group.get("status").and_then(serde_json::Value::as_str).unwrap_or("unknown");
        let detail = match key {
            "stt" => report
                .pointer("/configuration/stt/language")
                .and_then(serde_json::Value::as_str)
                .map(|language| format!(" ({language})"))
                .unwrap_or_default(),
            "tts" => report
                .pointer("/configuration/tts/speaker_id")
                .and_then(serde_json::Value::as_i64)
                .map(|speaker| format!(" (speaker {speaker})"))
                .unwrap_or_default(),
            _ => String::new(),
        };
        output.push_str(&format!("{label}{detail}: {}\n", state.replace('_', " ")));
        if let Some(assets) = group.get("assets").and_then(serde_json::Value::as_array) {
            for asset in assets {
                let name = asset.get("name").and_then(serde_json::Value::as_str).unwrap_or("asset");
                let status =
                    asset.get("status").and_then(serde_json::Value::as_str).unwrap_or("unknown");
                let path = asset.get("path").and_then(serde_json::Value::as_str);
                let detail = match (status, path) {
                    ("present", Some(path)) => asset
                        .get("bytes")
                        .and_then(serde_json::Value::as_u64)
                        .map_or_else(|| path.to_owned(), |bytes| format!("{path} ({bytes} bytes)")),
                    ("missing", Some(path)) => format!("missing: {path}"),
                    ("wrong_type", Some(path)) => format!("wrong file type: {path}"),
                    _ => status.replace('_', " "),
                };
                output.push_str(&format!("  {name}: {detail}\n"));
            }
        }
    }
    if let Some(devices) = report.get("audio_devices") {
        for (label, key) in [("Default microphone", "input"), ("Default speaker", "output")] {
            let device = devices.get(key).unwrap_or(&serde_json::Value::Null);
            let available =
                device.get("available").and_then(serde_json::Value::as_bool) == Some(true);
            let format = device
                .get("sample_rate")
                .and_then(serde_json::Value::as_u64)
                .zip(device.get("channels").and_then(serde_json::Value::as_u64))
                .map(|(rate, channels)| {
                    let label = if channels == 1 { "channel" } else { "channels" };
                    format!(" ({rate} Hz, {channels} {label})")
                })
                .unwrap_or_default();
            output.push_str(&format!(
                "{label}: {}{format}\n",
                if available { "available" } else { "unavailable" }
            ));
        }
        output.push_str(if report.get("verification").is_some() {
            "Audio probe does not start streams; model verification ran below.\n"
        } else {
            "Audio probe does not start streams; model inference is not tested.\n"
        });
    } else {
        output.push_str("No audio device probe was run; model inference is not tested.\n");
    }
    if !available {
        output.push_str("Rebuild with `--features voice-sherpa` to enable local inference.\n");
    }
    if ["stt", "tts", "vad"].iter().any(|key| {
        report.get(key).and_then(|group| group.get("status")).and_then(serde_json::Value::as_str)
            == Some("not_configured")
    }) {
        output.push_str("Use `picogent voice models` to review curated downloads, or `picogent voice setup` to register manual model paths.\n");
    }
    if let Some(verification) = report.get("verification") {
        output.push_str("Verification:\n");
        if let Some(status) = verification.get("status").and_then(serde_json::Value::as_str) {
            output.push_str(&format!("  overall: {}\n", status.replace('_', " ")));
        }
        for (label, key) in [("STT", "stt"), ("TTS", "tts"), ("VAD", "vad")] {
            let entry = verification.get(key).unwrap_or(&serde_json::Value::Null);
            let status = entry
                .get("status")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("unknown")
                .replace('_', " ");
            let detail = entry.get("error").and_then(serde_json::Value::as_str);
            output.push_str(&format!("  {label}: {status}"));
            if let Some(detail) = detail {
                output.push_str(&format!(" · {detail}"));
            }
            output.push('\n');
        }
    } else {
        output.push_str("Model files are not loaded by this check.\n");
    }
    if let Some(audio) = report.get("audio_verification") {
        output.push_str("Audio verification:\n");
        for (label, key) in [("microphone", "microphone"), ("speaker", "speaker")] {
            let entry = audio.get(key).unwrap_or(&serde_json::Value::Null);
            let status =
                entry.get("status").and_then(serde_json::Value::as_str).unwrap_or("unknown");
            let detail = entry.get("error").and_then(serde_json::Value::as_str);
            output.push_str(&format!("  {label}: {status}"));
            if let Some(detail) = detail {
                output.push_str(&format!(" · {detail}"));
            }
            output.push('\n');
        }
    }
    output
}

pub async fn install(
    requested: &[VoiceDownloadModelArg],
    accept_license: bool,
) -> Result<Vec<(String, serde_json::Value)>, String> {
    let mut selected = Vec::new();
    for model in requested {
        if !selected.contains(model) {
            selected.push(*model);
        }
    }
    if selected.is_empty() {
        return Ok(Vec::new());
    }

    print_selection(&selected);
    if !accept_license && !confirm_download()? {
        return Err("voice model download cancelled".into());
    }
    if accept_license {
        println!("--yes supplied; proceeding with the license notices shown above.");
    }

    let directory = picogent_config::paths::data_dir().join("models").join("voice");
    tokio::fs::create_dir_all(&directory)
        .await
        .map_err(|error| format!("cannot create {}: {error}", directory.display()))?;

    let mut updates = Vec::new();
    for model in selected {
        match model {
            VoiceDownloadModelArg::WhisperTinyEn | VoiceDownloadModelArg::SileroVad => {
                for file in MODEL_FILES.iter().filter(|file| file.model == model) {
                    let path = install_file(file, &directory).await?;
                    println!("verified {} ({} bytes)", path.display(), file.bytes);
                    updates.push((
                        file.config_key.to_string(),
                        serde_json::Value::String(path.display().to_string()),
                    ));
                }
                if model == VoiceDownloadModelArg::WhisperTinyEn {
                    updates.push((
                        "extensions.picogent.voice.stt.language".into(),
                        serde_json::Value::String("en".into()),
                    ));
                }
            }
            VoiceDownloadModelArg::LjspeechMedium => {
                let directory = install_ljspeech_bundle(&directory).await?;
                for (key, path) in [
                    (
                        "extensions.picogent.voice.tts.model",
                        directory.join("en_US-ljspeech-medium.onnx"),
                    ),
                    ("extensions.picogent.voice.tts.tokens", directory.join("tokens.txt")),
                    ("extensions.picogent.voice.tts.dict_dir", directory.join("espeak-ng-data")),
                ] {
                    updates
                        .push((key.into(), serde_json::Value::String(path.display().to_string())));
                }
                updates.push((
                    "extensions.picogent.voice.tts.speaker_id".into(),
                    serde_json::Value::Number(0.into()),
                ));
            }
        }
    }
    Ok(updates)
}

fn print_selection(selected: &[VoiceDownloadModelArg]) {
    println!("Selected local voice models:");
    for model in selected {
        match model {
            VoiceDownloadModelArg::WhisperTinyEn => println!(
                "  whisper-tiny-en · 103,627,191 bytes (98.8 MiB)\n  License: OpenAI Whisper upstream model is MIT; Sherpa-ONNX conversion tooling is Apache-2.0. The pinned export repository does not declare separate license metadata."
            ),
            VoiceDownloadModelArg::SileroVad => println!(
                "  silero-vad · 643,854 bytes (628.8 KiB)\n  License: Silero VAD upstream is MIT; the Sherpa-ONNX source is Apache-2.0. The release asset has no separate license file."
            ),
            VoiceDownloadModelArg::LjspeechMedium => println!(
                "  ljspeech-medium · 67,169,893 download bytes; 81,529,587 bytes installed\n  License: the included model card identifies the LJSpeech dataset as Public Domain but does not state a separate weights license. The bundle includes eSpeak NG data (GPL-3.0); Sherpa-ONNX source is Apache-2.0."
            ),
        }
    }
}

fn confirm_download() -> Result<bool, String> {
    use std::io::{IsTerminal, Write};

    if !std::io::stdin().is_terminal() {
        return Err("review the license notice in `picogent voice models`, then pass --yes to download in a non-interactive shell".into());
    }
    print!("Download the selected models and accept the license notices? [y/N] ");
    std::io::stdout()
        .flush()
        .map_err(|error| format!("cannot show confirmation prompt: {error}"))?;
    let mut answer = String::new();
    std::io::stdin()
        .read_line(&mut answer)
        .map_err(|error| format!("cannot read confirmation: {error}"))?;
    Ok(matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes"))
}

async fn install_file(file: &ModelFile, directory: &Path) -> Result<PathBuf, String> {
    let destination = directory.join(file.name);
    match std::fs::symlink_metadata(&destination) {
        Ok(_) => {
            verify_file(&destination, file)?;
            return Ok(destination);
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(format!("cannot inspect {}: {error}", destination.display()));
        }
    }

    let partial = directory.join(format!(".{}.part", file.name));
    let mut output = tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&partial)
        .await
        .map_err(|error| {
            format!(
                "cannot create temporary model file {}: {error}; remove a stale .part file and retry",
                partial.display()
            )
        })?;

    let result = async {
        let client = reqwest::Client::builder()
            .user_agent(concat!("Picogent/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|error| format!("cannot initialize model downloader: {error}"))?;
        let mut response = client
            .get(file.url)
            .send()
            .await
            .and_then(reqwest::Response::error_for_status)
            .map_err(|error| format!("cannot download {}: {error}", file.name))?;
        if response.content_length().is_some_and(|length| length != file.bytes) {
            return Err(format!("{} has an unexpected download size", file.name));
        }

        use tokio::io::AsyncWriteExt;
        let mut downloaded = 0_u64;
        let mut digest = Sha256::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|error| format!("download failed for {}: {error}", file.name))?
        {
            downloaded = downloaded
                .checked_add(chunk.len() as u64)
                .ok_or_else(|| format!("download size overflow for {}", file.name))?;
            if downloaded > file.bytes {
                return Err(format!("{} exceeded its expected size", file.name));
            }
            digest.update(&chunk);
            output
                .write_all(&chunk)
                .await
                .map_err(|error| format!("cannot write {}: {error}", partial.display()))?;
        }
        if downloaded != file.bytes {
            return Err(format!(
                "{} is incomplete: received {downloaded} of {} bytes",
                file.name, file.bytes
            ));
        }
        let actual = format!("{:x}", digest.finalize());
        if actual != file.sha256 {
            return Err(format!("SHA-256 verification failed for {}", file.name));
        }
        output
            .sync_all()
            .await
            .map_err(|error| format!("cannot flush {}: {error}", partial.display()))?;
        Ok::<(), String>(())
    }
    .await;

    drop(output);
    if let Err(error) = result {
        let _ = tokio::fs::remove_file(&partial).await;
        return Err(error);
    }
    if let Err(error) = tokio::fs::rename(&partial, &destination).await {
        let _ = tokio::fs::remove_file(&partial).await;
        return Err(format!("cannot install {}: {error}", destination.display()));
    }
    Ok(destination)
}

async fn install_ljspeech_bundle(directory: &Path) -> Result<PathBuf, String> {
    let destination = directory.join("ljspeech-medium");
    match std::fs::symlink_metadata(&destination) {
        Ok(_) => {
            validate_ljspeech_layout(&destination)?;
            println!("verified installed LJSpeech TTS bundle at {}", destination.display());
            return Ok(destination);
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(format!("cannot inspect {}: {error}", destination.display()));
        }
    }

    let archive = download_ljspeech_archive(directory).await?;
    let destination_for_worker = destination.clone();
    let parent_for_worker = directory.to_path_buf();
    tokio::task::spawn_blocking(move || {
        extract_ljspeech_archive(&archive, &parent_for_worker, &destination_for_worker)
    })
    .await
    .map_err(|error| format!("TTS model extraction worker failed: {error}"))??;
    println!(
        "verified LJSpeech TTS bundle at {} ({} bytes expanded)",
        destination.display(),
        LJ_SPEECH_UNPACKED_BYTES
    );
    Ok(destination)
}

async fn download_ljspeech_archive(directory: &Path) -> Result<tempfile::TempPath, String> {
    let temporary = tempfile::Builder::new()
        .prefix(".picogent-ljspeech-")
        .tempfile_in(directory)
        .map_err(|error| format!("cannot create temporary TTS download: {error}"))?;
    let mut output = tokio::fs::File::from_std(
        temporary
            .reopen()
            .map_err(|error| format!("cannot open temporary TTS download: {error}"))?,
    );
    let result = async {
        let client = reqwest::Client::builder()
            .user_agent(concat!("Picogent/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|error| format!("cannot initialize model downloader: {error}"))?;
        let mut response = client
            .get(LJ_SPEECH_ARCHIVE_URL)
            .send()
            .await
            .and_then(reqwest::Response::error_for_status)
            .map_err(|error| format!("cannot download the LJSpeech TTS bundle: {error}"))?;
        if response.content_length().is_some_and(|length| length != LJ_SPEECH_ARCHIVE_BYTES) {
            return Err("LJSpeech TTS bundle has an unexpected download size".into());
        }

        use tokio::io::AsyncWriteExt;
        let mut downloaded = 0_u64;
        let mut digest = Sha256::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|error| format!("LJSpeech TTS download failed: {error}"))?
        {
            downloaded = downloaded
                .checked_add(chunk.len() as u64)
                .ok_or_else(|| "LJSpeech TTS download size overflow".to_string())?;
            if downloaded > LJ_SPEECH_ARCHIVE_BYTES {
                return Err("LJSpeech TTS bundle exceeded its expected size".into());
            }
            digest.update(&chunk);
            output
                .write_all(&chunk)
                .await
                .map_err(|error| format!("cannot write temporary TTS bundle: {error}"))?;
        }
        if downloaded != LJ_SPEECH_ARCHIVE_BYTES {
            return Err(format!(
                "LJSpeech TTS bundle is incomplete: received {downloaded} of {LJ_SPEECH_ARCHIVE_BYTES} bytes"
            ));
        }
        if format!("{:x}", digest.finalize()) != LJ_SPEECH_ARCHIVE_SHA256 {
            return Err("SHA-256 verification failed for the LJSpeech TTS bundle".into());
        }
        output
            .sync_all()
            .await
            .map_err(|error| format!("cannot flush temporary TTS bundle: {error}"))?;
        Ok::<(), String>(())
    }
    .await;
    drop(output);
    result?;
    Ok(temporary.into_temp_path())
}

fn extract_ljspeech_archive(
    archive_path: &Path,
    parent: &Path,
    destination: &Path,
) -> Result<(), String> {
    match std::fs::symlink_metadata(destination) {
        Ok(_) => {
            return Err(format!(
                "refusing to overwrite existing TTS directory {}",
                destination.display()
            ));
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(format!("cannot inspect {}: {error}", destination.display()));
        }
    }
    let staging = tempfile::Builder::new()
        .prefix(".picogent-ljspeech-extract-")
        .tempdir_in(parent)
        .map_err(|error| format!("cannot create TTS extraction directory: {error}"))?;
    let extracted_root = staging.path().join("ljspeech-medium");
    std::fs::create_dir(&extracted_root)
        .map_err(|error| format!("cannot create extracted TTS root: {error}"))?;

    let compressed = std::fs::File::open(archive_path)
        .map_err(|error| format!("cannot read temporary TTS bundle: {error}"))?;
    let decoder = bzip2::read::BzDecoder::new(compressed);
    let mut archive = tar::Archive::new(decoder);
    let mut expanded_bytes = 0_u64;
    let mut file_count = 0_usize;
    let mut directory_count = 0_usize;
    let mut entry_count = 0_usize;
    let entries =
        archive.entries().map_err(|error| format!("cannot read TTS archive entries: {error}"))?;
    for entry in entries {
        let mut entry = entry.map_err(|error| format!("cannot read TTS archive entry: {error}"))?;
        entry_count += 1;
        if entry_count > 512 {
            return Err("LJSpeech TTS archive contains too many entries".into());
        }
        let relative = safe_ljspeech_archive_path(entry.path_bytes().as_ref())?;
        let target = extracted_root.join(relative);
        if !target.starts_with(&extracted_root) {
            return Err("LJSpeech TTS archive path escaped its extraction root".into());
        }
        let entry_type = entry.header().entry_type();
        if entry_type.is_dir() {
            directory_count += 1;
            std::fs::create_dir_all(&target)
                .map_err(|error| format!("cannot create TTS asset directory: {error}"))?;
        } else if entry_type.is_file() {
            file_count += 1;
            let size = entry
                .header()
                .size()
                .map_err(|error| format!("cannot read TTS asset size: {error}"))?;
            expanded_bytes = expanded_bytes
                .checked_add(size)
                .ok_or_else(|| "LJSpeech TTS expanded size overflow".to_string())?;
            if expanded_bytes > LJ_SPEECH_UNPACKED_BYTES {
                return Err("LJSpeech TTS bundle exceeded its expected expanded size".into());
            }
            let parent = target
                .parent()
                .ok_or_else(|| "TTS archive file has no parent directory".to_string())?;
            std::fs::create_dir_all(parent)
                .map_err(|error| format!("cannot create TTS asset directory: {error}"))?;
            let mut output =
                std::fs::OpenOptions::new().write(true).create_new(true).open(&target).map_err(
                    |error| format!("cannot create TTS asset {}: {error}", target.display()),
                )?;
            let copied = std::io::copy(&mut entry, &mut output).map_err(|error| {
                format!("cannot extract TTS asset {}: {error}", target.display())
            })?;
            if copied != size {
                return Err(format!(
                    "extracted TTS asset {} has an unexpected size",
                    target.display()
                ));
            }
            output
                .sync_all()
                .map_err(|error| format!("cannot flush TTS asset {}: {error}", target.display()))?;
        } else {
            return Err("LJSpeech TTS archive contains a link or special file".into());
        }
    }
    if file_count != 359 || directory_count != 38 || expanded_bytes != LJ_SPEECH_UNPACKED_BYTES {
        return Err("LJSpeech TTS bundle contents do not match the pinned manifest".into());
    }
    validate_ljspeech_layout(&extracted_root)?;
    std::fs::rename(&extracted_root, destination)
        .map_err(|error| format!("cannot install LJSpeech TTS assets: {error}"))?;
    Ok(())
}

fn safe_ljspeech_archive_path(raw_path: &[u8]) -> Result<PathBuf, String> {
    let path = std::str::from_utf8(raw_path)
        .map_err(|_| "LJSpeech TTS archive contains a non-UTF-8 path".to_string())?;
    if path.contains('\\') || path.starts_with('/') || path.contains(':') {
        return Err("LJSpeech TTS archive contains an absolute or platform-specific path".into());
    }
    let mut components = path.trim_end_matches('/').split('/');
    if components.next() != Some("vits-piper-en_US-ljspeech-medium") {
        return Err("LJSpeech TTS archive contains a path outside its model directory".into());
    }
    let mut relative = PathBuf::new();
    for component in components {
        if component.is_empty() || component == "." || component == ".." {
            return Err("LJSpeech TTS archive contains an unsafe path component".into());
        }
        relative.push(component);
    }
    Ok(relative)
}

fn validate_ljspeech_layout(directory: &Path) -> Result<(), String> {
    let metadata = std::fs::symlink_metadata(directory).map_err(|error| {
        format!("cannot inspect TTS model directory {}: {error}", directory.display())
    })?;
    if !metadata.file_type().is_dir() {
        return Err(format!("TTS model path is not a directory: {}", directory.display()));
    }
    for (name, expected_size) in [
        ("en_US-ljspeech-medium.onnx", 63_531_507),
        ("tokens.txt", 940),
        ("MODEL_CARD", 517),
        ("en_US-ljspeech-medium.onnx.json", 4_972),
    ] {
        let path = directory.join(name);
        let metadata = std::fs::symlink_metadata(&path)
            .map_err(|error| format!("cannot inspect TTS asset {}: {error}", path.display()))?;
        if !metadata.file_type().is_file() || metadata.len() != expected_size {
            return Err(format!("TTS asset does not match the pinned bundle: {}", path.display()));
        }
    }
    let dictionary = directory.join("espeak-ng-data");
    let metadata = std::fs::symlink_metadata(&dictionary).map_err(|error| {
        format!("cannot inspect phoneme dictionary {}: {error}", dictionary.display())
    })?;
    if !metadata.file_type().is_dir() {
        return Err(format!(
            "phoneme dictionary path is not a directory: {}",
            dictionary.display()
        ));
    }
    for name in ["phontab", "en_dict"] {
        let path = dictionary.join(name);
        let metadata = std::fs::symlink_metadata(&path)
            .map_err(|error| format!("cannot inspect phoneme data {}: {error}", path.display()))?;
        if !metadata.file_type().is_file() {
            return Err(format!("phoneme data file is missing: {}", path.display()));
        }
    }
    Ok(())
}

fn verify_file(path: &Path, expected: &ModelFile) -> Result<(), String> {
    let metadata = std::fs::symlink_metadata(path)
        .map_err(|error| format!("cannot inspect {}: {error}", path.display()))?;
    if !metadata.file_type().is_file() {
        return Err(format!("refusing non-regular model file {}", path.display()));
    }
    if metadata.len() != expected.bytes {
        return Err(format!(
            "{} already exists with {} bytes; expected {}",
            path.display(),
            metadata.len(),
            expected.bytes
        ));
    }
    let mut input = std::fs::File::open(path)
        .map_err(|error| format!("cannot read {}: {error}", path.display()))?;
    let mut digest = Sha256::new();
    let mut buffer = [0_u8; 64 * 1024];
    loop {
        let count = input
            .read(&mut buffer)
            .map_err(|error| format!("cannot read {}: {error}", path.display()))?;
        if count == 0 {
            break;
        }
        digest.update(&buffer[..count]);
    }
    if format!("{:x}", digest.finalize()) != expected.sha256 {
        return Err(format!("SHA-256 verification failed for {}", path.display()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn curated_model_manifest_has_pinned_sizes_and_digests() {
        assert_eq!(MODEL_FILES.iter().map(|file| file.bytes).sum::<u64>(), 104_271_045);
        assert_eq!(LJ_SPEECH_ARCHIVE_BYTES, 67_169_893);
        assert_eq!(LJ_SPEECH_UNPACKED_BYTES, 81_529_587);
        assert_eq!(LJ_SPEECH_ARCHIVE_SHA256.len(), 64);
        assert!(MODEL_FILES.iter().all(|file| {
            file.sha256.len() == 64
                && file.sha256.bytes().all(|byte| byte.is_ascii_hexdigit())
                && file.url.contains(WHISPER_REVISION)
                    == (file.model == VoiceDownloadModelArg::WhisperTinyEn)
        }));
    }

    #[test]
    fn ljspeech_archive_paths_are_confined_to_the_expected_bundle_root() {
        assert_eq!(
            safe_ljspeech_archive_path(b"vits-piper-en_US-ljspeech-medium/espeak-ng-data/en_dict")
                .unwrap(),
            PathBuf::from("espeak-ng-data/en_dict")
        );
        for path in [
            b"../escape".as_slice(),
            b"vits-piper-en_US-ljspeech-medium/../../escape",
            b"vits-piper-en_US-ljspeech-medium/drive:C",
            b"vits-piper-en_US-ljspeech-medium\\..\\escape",
            b"other-model/file",
        ] {
            assert!(safe_ljspeech_archive_path(path).is_err());
        }
    }

    #[test]
    fn voice_status_reports_unavailable_backend_and_unconfigured_models() {
        let report = status_report(&serde_json::Value::Null, false);
        assert_eq!(report["backend"]["available"], false);
        assert_eq!(report["stt"]["status"], "not_configured");
        assert_eq!(report["tts"]["status"], "not_configured");
        assert_eq!(report["vad"]["status"], "not_configured");
        let text = status_text(&report);
        assert!(text.contains("--features voice-sherpa"));
        assert!(text.contains("picogent voice setup"));
        assert!(text.contains("No audio device probe was run"));
    }

    #[test]
    fn voice_status_shows_default_audio_device_capabilities_without_claiming_a_stream_test() {
        let mut report = status_report(&serde_json::Value::Null, true);
        add_audio_device_probe(
            &mut report,
            &picogent_audio::AudioDeviceProbe {
                input: picogent_audio::AudioDeviceStatus {
                    available: true,
                    sample_rate: Some(48_000),
                    channels: Some(1),
                    error: None,
                },
                output: picogent_audio::AudioDeviceStatus {
                    available: false,
                    sample_rate: None,
                    channels: None,
                    error: Some("no default speaker device is available".into()),
                },
            },
        );
        let text = status_text(&report);
        assert!(text.contains("Default microphone: available (48000 Hz, 1 channel)"));
        assert!(text.contains("Default speaker: unavailable"));
        assert!(text.contains("Audio probe does not start streams"));
        assert_eq!(report["audio_devices"]["input"]["sample_rate"], 48_000);
        assert_eq!(
            report["audio_devices"]["output"]["error"],
            "no default speaker device is available"
        );
    }

    #[test]
    fn voice_status_checks_required_files_and_reports_sizes() {
        let directory = tempfile::tempdir().unwrap();
        let encoder = directory.path().join("encoder.onnx");
        let decoder = directory.path().join("decoder.onnx");
        let tokens = directory.path().join("tokens.txt");
        std::fs::write(&encoder, b"encoder").unwrap();
        std::fs::write(&decoder, b"decoder").unwrap();
        std::fs::write(&tokens, b"tokens").unwrap();
        let voice = serde_json::json!({
            "stt": {
                "encoder": encoder,
                "decoder": decoder,
                "tokens": tokens,
                "language": "en"
            }
        });

        let report = status_report(&voice, true);
        assert_eq!(report["backend"]["available"], true);
        assert_eq!(report["stt"]["status"], "files_present");
        assert_eq!(report["stt"]["assets"][0]["bytes"], 7);
        assert_eq!(report["configuration"]["stt"]["language"], "en");
        assert_eq!(report["tts"]["status"], "not_configured");
        assert!(status_text(&report).contains("STT (en): files present"));
    }

    #[test]
    fn voice_status_distinguishes_incomplete_configuration_from_missing_files() {
        let directory = tempfile::tempdir().unwrap();
        let encoder = directory.path().join("encoder.onnx");
        std::fs::write(&encoder, b"encoder").unwrap();
        let incomplete = serde_json::json!({"stt": {"encoder": encoder}});
        assert_eq!(status_report(&incomplete, true)["stt"]["status"], "incomplete");

        let missing = serde_json::json!({
            "stt": {
                "encoder": encoder,
                "decoder": directory.path().join("missing-decoder.onnx"),
                "tokens": directory.path().join("missing-tokens.txt"),
            }
        });
        assert_eq!(status_report(&missing, true)["stt"]["status"], "missing_files");
    }

    #[test]
    fn voice_status_renders_explicit_verification_results() {
        let mut report = status_report(&serde_json::Value::Null, false);
        report["verification"] = serde_json::json!({
            "status": "backend_unavailable",
            "stt": {"status": "not_configured"},
            "tts": {"status": "load_failed", "error": "bad model"},
            "vad": {"status": "passed"}
        });
        report["audio_verification"] = serde_json::json!({
            "microphone": {"status": "failed", "error": "no device"},
            "speaker": {"status": "passed"}
        });
        let text = status_text(&report);
        assert!(text.contains("Verification:"));
        assert!(text.contains("TTS: load failed · bad model"));
        assert!(text.contains("Audio verification:"));
        assert!(text.contains("microphone: failed · no device"));
    }
}
