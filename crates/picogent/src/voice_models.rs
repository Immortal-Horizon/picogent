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
}
