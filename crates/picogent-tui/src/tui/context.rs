//! Workspace files and images attached to a prompt.

use base64::Engine;
use neurust::session::{Attachment, AttachmentKind};
use std::path::Path;

pub const MAX_TEXT_FILE_BYTES: u64 = 512 * 1024;
pub const MAX_IMAGE_BYTES: usize = 12 * 1024 * 1024;
pub const MAX_ATTACHMENTS: usize = 8;
pub const MAX_TOTAL_ATTACHMENT_BYTES: usize = 24 * 1024 * 1024;

/// Finds visible workspace files while respecting ignore files.
pub fn workspace_files(root: &Path) -> Vec<String> {
    let mut files = ignore::WalkBuilder::new(root)
        .hidden(false)
        .git_ignore(true)
        .git_exclude(true)
        .parents(true)
        .build()
        .filter_map(Result::ok)
        .filter(|entry| entry.file_type().is_some_and(|kind| kind.is_file()))
        .filter_map(|entry| entry.path().strip_prefix(root).ok().map(Path::to_path_buf))
        .map(|path| path.to_string_lossy().replace('\\', "/"))
        .collect::<Vec<_>>();
    files.sort_by_key(|path| path.to_ascii_lowercase());
    files
}

/// Resolves `@{path}` references into durable engine attachments.
///
/// References are explicit and stay visible in the user's transcript. Files are
/// read only when a message is sent, then stored with the message so a resumed
/// session has the same context even if the workspace file later changes.
pub fn resolve_mentions(
    text: &str,
    root: &Path,
    existing: &[Attachment],
) -> Result<(Vec<Attachment>, Vec<String>), String> {
    let mut attachments = existing.to_vec();
    let mut names = Vec::new();
    let mut start = 0;
    while let Some(relative_start) = text[start..].find("@{") {
        let token_start = start + relative_start + 2;
        let bytes = text.as_bytes();
        let mut token_end = token_start;
        while token_end < bytes.len() {
            if bytes[token_end] == b'\\' {
                token_end += 1;
                if token_end < bytes.len() {
                    token_end += text[token_end..].chars().next().map_or(1, char::len_utf8);
                }
            } else if bytes[token_end] == b'}' {
                break;
            } else {
                token_end += 1;
            }
        }
        if token_end == bytes.len() {
            break;
        }
        let relative = text[token_start..token_end].replace("\\}", "}");
        let relative = relative.trim();
        start = token_end + 1;
        if relative.is_empty() {
            continue;
        }
        if attachments.len() >= MAX_ATTACHMENTS {
            return Err(format!("a prompt can include at most {MAX_ATTACHMENTS} attachments"));
        }

        let path = root.join(relative);
        let canonical_root = root.canonicalize().map_err(|error| {
            format!("could not resolve workspace path {}: {error}", root.display())
        })?;
        let canonical_path = path
            .canonicalize()
            .map_err(|error| format!("could not read `@{{{relative}}}`: {error}"))?;
        if !canonical_path.starts_with(&canonical_root) {
            return Err(format!("`@{{{relative}}}` points outside the workspace"));
        }
        if !canonical_path.is_file() {
            return Err(format!("`@{{{relative}}}` is not a file"));
        }
        let bytes = std::fs::read(&canonical_path)
            .map_err(|error| format!("could not read `@{{{relative}}}`: {error}"))?;
        if let Some(mime) = image_mime(&bytes) {
            if bytes.len() > MAX_IMAGE_BYTES {
                return Err(format!("image `@{{{relative}}}` exceeds the 12 MiB limit"));
            }
            attachments.push(Attachment {
                kind: AttachmentKind::Image,
                mime: mime.to_string(),
                data: base64::engine::general_purpose::STANDARD.encode(bytes),
                name: Some(relative.to_string()),
            });
        } else {
            if bytes.len() as u64 > MAX_TEXT_FILE_BYTES {
                return Err(format!("file `@{{{relative}}}` exceeds the 512 KiB limit"));
            }
            let body = String::from_utf8(bytes)
                .map_err(|_| format!("`@{{{relative}}}` is not a supported text or image file"))?;
            attachments.push(Attachment {
                kind: AttachmentKind::File,
                mime: "text/plain".to_string(),
                data: body,
                name: Some(relative.to_string()),
            });
        }
        names.push(relative.to_string());
    }
    let total_bytes = attachments.iter().map(|attachment| attachment.data.len()).sum::<usize>();
    if total_bytes > MAX_TOTAL_ATTACHMENT_BYTES {
        return Err("attachments exceed the 24 MiB total size limit".into());
    }
    Ok((attachments, names))
}

/// Encodes a system clipboard image as PNG for provider APIs.
pub fn png_from_rgba(width: usize, height: usize, rgba: &[u8]) -> Result<Vec<u8>, String> {
    let expected = width
        .checked_mul(height)
        .and_then(|pixels| pixels.checked_mul(4))
        .ok_or_else(|| "clipboard image dimensions overflowed".to_string())?;
    if width == 0 || height == 0 || rgba.len() != expected {
        return Err("clipboard returned an invalid image".to_string());
    }
    if expected > MAX_IMAGE_BYTES {
        return Err("clipboard image exceeds the 12 MiB limit".to_string());
    }
    let mut encoded = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut encoded, width as u32, height as u32);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().map_err(|error| error.to_string())?;
        writer.write_image_data(rgba).map_err(|error| error.to_string())?;
    }
    if encoded.len() > MAX_IMAGE_BYTES {
        return Err("clipboard image exceeds the 12 MiB limit when encoded".to_string());
    }
    Ok(encoded)
}

pub fn clipboard_attachment(
    width: usize,
    height: usize,
    rgba: &[u8],
) -> Result<Attachment, String> {
    let png = png_from_rgba(width, height, rgba)?;
    Ok(Attachment {
        kind: AttachmentKind::Image,
        mime: "image/png".to_string(),
        data: base64::engine::general_purpose::STANDARD.encode(png),
        name: Some("clipboard.png".to_string()),
    })
}

fn image_mime(bytes: &[u8]) -> Option<&'static str> {
    match bytes {
        [0x89, b'P', b'N', b'G', ..] => Some("image/png"),
        [0xFF, 0xD8, 0xFF, ..] => Some("image/jpeg"),
        [b'G', b'I', b'F', b'8', ..] => Some("image/gif"),
        [b'R', b'I', b'F', b'F', ..] if bytes.get(8..12) == Some(b"WEBP") => Some("image/webp"),
        _ => None,
    }
}

#[must_use]
pub fn file_reference(path: &str) -> String {
    let escaped = path.replace('}', "\\}");
    format!("@{{{escaped}}}")
}
