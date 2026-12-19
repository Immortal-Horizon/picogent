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
         Use `picogent voice setup --download whisper-tiny-en` or `--download silero-vad`.\n\
         TTS models remain available through manual paths with `picogent voice setup`; no curated TTS asset is offered yet."
    )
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

    let directory = crate::paths::data_dir().join("models").join("voice");
    tokio::fs::create_dir_all(&directory)
        .await
        .map_err(|error| format!("cannot create {}: {error}", directory.display()))?;

    let mut updates = Vec::new();
    for file in MODEL_FILES.iter().filter(|file| selected.contains(&file.model)) {
        let path = install_file(file, &directory).await?;
        println!("verified {} ({} bytes)", path.display(), file.bytes);
        updates.push((
            file.config_key.to_string(),
            serde_json::Value::String(path.display().to_string()),
        ));
    }
    if selected.contains(&VoiceDownloadModelArg::WhisperTinyEn) {
        updates.push((
            "extensions.picogent.voice.stt.language".into(),
            serde_json::Value::String("en".into()),
        ));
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
        assert!(MODEL_FILES.iter().all(|file| {
            file.sha256.len() == 64
                && file.sha256.bytes().all(|byte| byte.is_ascii_hexdigit())
                && file.url.contains(WHISPER_REVISION)
                    == (file.model == VoiceDownloadModelArg::WhisperTinyEn)
        }));
    }
}
