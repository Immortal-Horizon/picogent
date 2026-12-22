//! Workspace files, images, and bounded document text attached to a prompt.

use base64::Engine;
use neurust::session::{Attachment, AttachmentKind};
use std::io::Cursor;
use std::io::Read;
use std::path::Path;

pub const MAX_TEXT_FILE_BYTES: u64 = 512 * 1024;
pub const MAX_IMAGE_BYTES: usize = 12 * 1024 * 1024;
pub const MAX_PDF_BYTES: usize = 8 * 1024 * 1024;
pub const MAX_DOCX_BYTES: usize = 8 * 1024 * 1024;
pub const MAX_OFFICE_BYTES: usize = MAX_DOCX_BYTES;
pub const MAX_ATTACHMENTS: usize = 8;
pub const MAX_TOTAL_ATTACHMENT_BYTES: usize = 24 * 1024 * 1024;
pub const MAX_DIRECTORY_FILES: usize = 500;
pub const MAX_DIRECTORY_LISTING_BYTES: usize = 64 * 1024;
pub const MAX_CONTEXT_DIAGNOSTIC_ENTRIES: usize = 2_000;
const MAX_PDF_PAGES: usize = 200;
const MAX_PDF_PAGE_DECOMPRESSED_BYTES: usize = 1024 * 1024;
const MAX_PDF_DOCUMENT_DECOMPRESSED_BYTES: usize = 8 * 1024 * 1024;
const MAX_PDF_TEXT_BYTES: usize = 512 * 1024;
const MAX_DOCX_XML_BYTES: usize = 16 * 1024 * 1024;
const MAX_DOCX_ZIP_ENTRIES: usize = 4096;
const MAX_DOCX_XML_EVENTS: usize = 500_000;
const MAX_DOCX_XML_DEPTH: usize = 128;
const MAX_DOCX_TEXT_BYTES: usize = 512 * 1024;
const MAX_ARCHIVE_ENTRIES: usize = 512;
const MAX_ARCHIVE_ENTRY_BYTES: usize = 256 * 1024;
const MAX_ARCHIVE_TEXT_BYTES: usize = 1 * 1024 * 1024;
const MAX_RAW_ATTACHMENT_BYTES: usize = MAX_IMAGE_BYTES;
const MAX_PREVIEW_CHARS: usize = 8 * 1024;
const MAX_PREVIEW_CHARS_PER_ATTACHMENT: usize = 2 * 1024;
type FileReference<'a> = (&'a str, Option<(usize, usize)>);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContextIgnoreReason {
    pub path: String,
    pub source: String,
    pub pattern: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WorkspaceContextReport {
    pub visible_files: Vec<String>,
    pub ignored_files: Vec<ContextIgnoreReason>,
    pub capped: bool,
}

/// Finds visible workspace files while respecting ignore files.
pub fn workspace_files(root: &Path) -> Vec<String> {
    let mut files = ignore::WalkBuilder::new(root)
        .hidden(false)
        .git_ignore(true)
        .git_exclude(true)
        .parents(true)
        .add_custom_ignore_filename(".picogentignore")
        .filter_entry(|entry| entry.file_name() != std::ffi::OsStr::new(".picogentignore"))
        .build()
        .filter_map(Result::ok)
        .filter(|entry| entry.file_type().is_some_and(|kind| kind.is_file()))
        .filter_map(|entry| entry.path().strip_prefix(root).ok().map(Path::to_path_buf))
        .map(|path| path.to_string_lossy().replace('\\', "/"))
        .collect::<Vec<_>>();
    files.sort_by_key(|path| path.to_ascii_lowercase());
    files
}

/// Returns visible files and bounded reasons for files omitted by Git or
/// Picogent ignore files. The diagnostic scan is separate from normal context
/// selection so it never changes what tools can read or write.
pub fn workspace_context_report(root: &Path) -> Result<WorkspaceContextReport, String> {
    let visible_files = workspace_files(root);
    let mut report = WorkspaceContextReport { visible_files, ..Default::default() };
    let candidates = ignore::WalkBuilder::new(root)
        .hidden(false)
        .standard_filters(false)
        .filter_entry(|entry| entry.file_name() != std::ffi::OsStr::new(".picogentignore"))
        .build();
    for entry in candidates {
        let entry =
            entry.map_err(|error| format!("could not inspect workspace context: {error}"))?;
        if report.ignored_files.len() >= MAX_CONTEXT_DIAGNOSTIC_ENTRIES {
            report.capped = true;
            break;
        }
        let Some(kind) = entry.file_type() else { continue };
        if !kind.is_file() {
            continue;
        }
        let path = entry.path();
        let Some(relative) = path.strip_prefix(root).ok() else { continue };
        if relative == Path::new(".picogentignore") {
            continue;
        }
        if let Some(reason) = ignore_reason(root, path) {
            let relative = relative.to_string_lossy().replace('\\', "/");
            report.visible_files.retain(|item| item != &relative);
            report.ignored_files.push(reason);
        }
    }
    report.ignored_files.sort_by(|left, right| left.path.cmp(&right.path));
    Ok(report)
}

fn ignore_reason(root: &Path, path: &Path) -> Option<ContextIgnoreReason> {
    let mut directory = path.parent()?;
    loop {
        for filename in [".picogentignore", ".gitignore"] {
            let ignore_path = directory.join(filename);
            if !ignore_path.is_file() {
                continue;
            }
            let mut builder = ignore::gitignore::GitignoreBuilder::new(directory);
            if builder.add(&ignore_path).is_some() {
                continue;
            }
            let Ok(matcher) = builder.build() else { continue };
            let matched = matcher.matched(path.strip_prefix(directory).unwrap_or(path), false);
            if let ignore::Match::Ignore(pattern) = matched {
                return Some(ContextIgnoreReason {
                    path: path.strip_prefix(root).ok()?.to_string_lossy().replace('\\', "/"),
                    source: ignore_path
                        .strip_prefix(root)
                        .unwrap_or(&ignore_path)
                        .to_string_lossy()
                        .replace('\\', "/"),
                    pattern: pattern.original().to_owned(),
                });
            }
        }
        if directory == root || !directory.starts_with(root) {
            break;
        }
        directory = directory.parent()?;
    }
    None
}

/// Resolves `@{path}` and `@{path#L10-L20}` references into durable attachments.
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
        let reference = text[token_start..token_end].replace("\\}", "}");
        let reference = reference.trim();
        start = token_end + 1;
        if reference.is_empty() {
            continue;
        }
        let (relative, line_range) = parse_line_range(reference)?;
        if attachments.len() >= MAX_ATTACHMENTS {
            return Err(format!("a prompt can include at most {MAX_ATTACHMENTS} attachments"));
        }

        let path = root.join(relative);
        let canonical_root = root.canonicalize().map_err(|error| {
            format!("could not resolve workspace path {}: {error}", root.display())
        })?;
        let canonical_path = path
            .canonicalize()
            .map_err(|error| format!("could not read `@{{{reference}}}`: {error}"))?;
        if !canonical_path.starts_with(&canonical_root) {
            return Err(format!("`@{{{reference}}}` points outside the workspace"));
        }
        if canonical_path.is_dir() {
            if line_range.is_some() {
                return Err(format!(
                    "line ranges cannot be used with directory `@{{{reference}}}`"
                ));
            }
            let listing = directory_listing(root, &canonical_path)?;
            attachments.push(Attachment {
                kind: AttachmentKind::File,
                mime: "text/plain".to_string(),
                data: listing,
                name: Some(reference.to_string()),
            });
            names.push(reference.to_string());
            continue;
        }
        if !canonical_path.is_file() {
            return Err(format!("`@{{{reference}}}` is not a file or directory"));
        }
        let office_format = canonical_path.extension().and_then(|extension| {
            if extension.eq_ignore_ascii_case("docx") {
                Some(OfficeFormat::Docx)
            } else if extension.eq_ignore_ascii_case("pptx") {
                Some(OfficeFormat::Pptx)
            } else if extension.eq_ignore_ascii_case("xlsx") {
                Some(OfficeFormat::Xlsx)
            } else {
                None
            }
        });
        let bytes = read_bounded(
            &canonical_path,
            if office_format.is_some() { MAX_OFFICE_BYTES } else { MAX_RAW_ATTACHMENT_BYTES },
            reference,
        )?;
        if let Some(mime) = image_mime(&bytes) {
            if line_range.is_some() {
                return Err(format!(
                    "line ranges are only supported for text file `@{{{reference}}}`"
                ));
            }
            if bytes.len() > MAX_IMAGE_BYTES {
                return Err(format!("image `@{{{reference}}}` exceeds the 12 MiB limit"));
            }
            attachments.push(Attachment {
                kind: AttachmentKind::Image,
                mime: mime.to_string(),
                data: base64::engine::general_purpose::STANDARD.encode(bytes),
                name: Some(reference.to_string()),
            });
        } else if is_pdf(&bytes) {
            if line_range.is_some() {
                return Err(format!("line ranges are not supported for PDF `@{{{reference}}}`"));
            }
            let body = extract_pdf_text(&bytes)
                .map_err(|error| format!("could not extract `@{{{reference}}}`: {error}"))?;
            attachments.push(Attachment {
                kind: AttachmentKind::File,
                mime: "text/plain".to_string(),
                data: body,
                name: Some(reference.to_string()),
            });
        } else if let Some(format) = office_format {
            if line_range.is_some() {
                return Err(format!(
                    "line ranges are not supported for Office document `@{{{reference}}}`"
                ));
            }
            let body = extract_office_text(&bytes, format)
                .map_err(|error| format!("could not extract `@{{{reference}}}`: {error}"))?;
            attachments.push(Attachment {
                kind: AttachmentKind::File,
                mime: "text/plain".to_string(),
                data: body,
                name: Some(reference.to_string()),
            });
        } else if archive_format(&canonical_path, &bytes).is_some() {
            if line_range.is_some() {
                return Err(format!(
                    "line ranges are not supported for archive `@{{{reference}}}`"
                ));
            }
            let body = extract_archive_text(&bytes, &canonical_path, reference)
                .map_err(|error| format!("could not extract `@{{{reference}}}`: {error}"))?;
            attachments.push(Attachment {
                kind: AttachmentKind::File,
                mime: "text/plain".to_string(),
                data: body,
                name: Some(reference.to_string()),
            });
        } else {
            if bytes.len() as u64 > MAX_TEXT_FILE_BYTES {
                return Err(format!("file `@{{{relative}}}` exceeds the 512 KiB limit"));
            }
            let body = String::from_utf8(bytes)
                .map_err(|_| format!("`@{{{reference}}}` is not a supported text or image file"))?;
            let body = match line_range {
                Some((first, last)) => select_lines(&body, first, last, reference)?,
                None => body,
            };
            attachments.push(Attachment {
                kind: AttachmentKind::File,
                mime: "text/plain".to_string(),
                data: body,
                name: Some(reference.to_string()),
            });
        }
        names.push(reference.to_string());
    }
    let total_bytes = attachments.iter().map(|attachment| attachment.data.len()).sum::<usize>();
    if total_bytes > MAX_TOTAL_ATTACHMENT_BYTES {
        return Err("attachments exceed the 24 MiB total size limit".into());
    }
    Ok((attachments, names))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ArchiveFormat {
    Zip,
    Tar,
    TarGz,
}

fn archive_format(path: &Path, bytes: &[u8]) -> Option<ArchiveFormat> {
    let extension = path.extension().and_then(|value| value.to_str()).unwrap_or_default();
    let lower = extension.to_ascii_lowercase();
    if lower == "zip" {
        return Some(ArchiveFormat::Zip);
    }
    if lower == "tgz"
        || lower == "gz"
            && path
                .file_stem()
                .and_then(|value| value.to_str())
                .is_some_and(|name| name.to_ascii_lowercase().ends_with(".tar"))
    {
        return Some(ArchiveFormat::TarGz);
    }
    if lower == "tar" || bytes.get(257..262) == Some(b"ustar") {
        return Some(ArchiveFormat::Tar);
    }
    None
}

fn extract_archive_text(bytes: &[u8], path: &Path, reference: &str) -> Result<String, String> {
    let format = archive_format(path, bytes).ok_or("unsupported archive format")?;
    let mut output = format!("Archive `{reference}` (bounded text entries):\n");
    match format {
        ArchiveFormat::Zip => {
            let mut archive = zip::ZipArchive::new(Cursor::new(bytes))
                .map_err(|_| "archive is not a valid ZIP file".to_owned())?;
            if archive.len() > MAX_ARCHIVE_ENTRIES {
                return Err(format!("archive contains more than {MAX_ARCHIVE_ENTRIES} entries"));
            }
            for index in 0..archive.len() {
                let mut entry = archive
                    .by_index(index)
                    .map_err(|_| "archive contains an invalid ZIP entry".to_owned())?;
                if entry.encrypted() {
                    return Err("encrypted ZIP archives are not supported".to_owned());
                }
                let name = entry
                    .enclosed_name()
                    .ok_or_else(|| "ZIP entry escapes the archive root".to_owned())?;
                if entry.is_dir() {
                    continue;
                }
                if entry.unix_mode().is_some_and(|mode| mode & 0o170000 == 0o120000) {
                    return Err("ZIP symlink entries are not supported".to_owned());
                }
                if !is_text_archive_name(&name) {
                    continue;
                }
                let mut body = Vec::new();
                entry
                    .by_ref()
                    .take(MAX_ARCHIVE_ENTRY_BYTES as u64 + 1)
                    .read_to_end(&mut body)
                    .map_err(|_| "ZIP entry could not be decompressed".to_owned())?;
                append_archive_entry(&mut output, name.to_string_lossy().as_ref(), &body)?;
            }
        }
        ArchiveFormat::Tar => {
            let archive = tar::Archive::new(Cursor::new(bytes));
            extract_tar_text(archive, &mut output)?;
        }
        ArchiveFormat::TarGz => {
            let decoder = flate2::read::GzDecoder::new(Cursor::new(bytes));
            let archive = tar::Archive::new(decoder);
            extract_tar_text(archive, &mut output)?;
        }
    }
    if output == format!("Archive `{reference}` (bounded text entries):\n") {
        output.push_str("[no supported text entries]\n");
    }
    Ok(output)
}

fn extract_tar_text<R: Read>(
    mut archive: tar::Archive<R>,
    output: &mut String,
) -> Result<(), String> {
    let entries = archive.entries().map_err(|_| "archive entries could not be read".to_owned())?;
    let mut count = 0;
    for entry in entries {
        count += 1;
        if count > MAX_ARCHIVE_ENTRIES {
            return Err(format!("archive contains more than {MAX_ARCHIVE_ENTRIES} entries"));
        }
        let mut entry = entry.map_err(|_| "archive contains an invalid TAR entry".to_owned())?;
        let entry_type = entry.header().entry_type();
        if entry_type.is_symlink() || entry_type.is_hard_link() {
            return Err("TAR link entries are not supported".to_owned());
        }
        if !entry_type.is_file() {
            continue;
        }
        let path =
            entry.path().map_err(|_| "TAR entry has an invalid path".to_owned())?.into_owned();
        if !safe_archive_components(&path) {
            return Err("TAR entry escapes the archive root".to_owned());
        }
        if !is_text_archive_name(&path) {
            continue;
        }
        let mut body = Vec::new();
        entry
            .by_ref()
            .take(MAX_ARCHIVE_ENTRY_BYTES as u64 + 1)
            .read_to_end(&mut body)
            .map_err(|_| "TAR entry could not be decompressed".to_owned())?;
        append_archive_entry(output, path.to_string_lossy().as_ref(), &body)?;
    }
    Ok(())
}

fn safe_archive_components(path: &Path) -> bool {
    path.components().all(|component| {
        matches!(component, std::path::Component::Normal(_) | std::path::Component::CurDir)
    })
}

fn is_text_archive_name(path: &Path) -> bool {
    matches!(
        path.extension()
            .and_then(|value| value.to_str())
            .map(|value| value.to_ascii_lowercase())
            .as_deref(),
        Some(
            "txt"
                | "md"
                | "markdown"
                | "rs"
                | "py"
                | "js"
                | "jsx"
                | "ts"
                | "tsx"
                | "json"
                | "toml"
                | "yaml"
                | "yml"
                | "xml"
                | "html"
                | "htm"
                | "css"
                | "csv"
                | "log"
                | "sh"
                | "bash"
                | "zsh"
                | "fish"
                | "go"
                | "c"
                | "h"
                | "cpp"
                | "hpp"
                | "java"
                | "rb"
                | "php"
                | "sql"
        )
    )
}

fn append_archive_entry(output: &mut String, name: &str, body: &[u8]) -> Result<(), String> {
    if body.len() > MAX_ARCHIVE_ENTRY_BYTES {
        return Err(format!(
            "archive entry `{name}` exceeds the {MAX_ARCHIVE_ENTRY_BYTES} byte limit"
        ));
    }
    let text = String::from_utf8(body.to_vec())
        .map_err(|_| format!("archive entry `{name}` is not UTF-8 text"))?;
    if output.len().saturating_add(text.len()).saturating_add(name.len() + 8)
        > MAX_ARCHIVE_TEXT_BYTES
    {
        return Err(format!("archive text exceeds the {MAX_ARCHIVE_TEXT_BYTES} byte limit"));
    }
    output.push_str("\n--- ");
    output.push_str(&name.replace('\\', "/"));
    output.push_str(" ---\n");
    output.push_str(&text);
    if !text.ends_with('\n') {
        output.push('\n');
    }
    Ok(())
}

fn extract_docx_text(bytes: &[u8]) -> Result<String, String> {
    if bytes.len() > MAX_DOCX_BYTES {
        return Err("DOCX exceeds the 8 MiB input limit".to_owned());
    }
    let mut archive = zip::ZipArchive::new(Cursor::new(bytes))
        .map_err(|_| "DOCX is not a valid ZIP archive".to_owned())?;
    if archive.len() > MAX_DOCX_ZIP_ENTRIES {
        return Err(format!("DOCX contains more than {MAX_DOCX_ZIP_ENTRIES} ZIP entries"));
    }
    let mut document_index = None;
    for index in 0..archive.len() {
        let entry_name = archive
            .by_index(index)
            .map_err(|_| "DOCX contains an invalid ZIP entry".to_owned())?
            .name()
            .map_err(|_| "DOCX contains an invalid ZIP entry name".to_owned())?
            .into_owned();
        if entry_name != "word/document.xml" {
            continue;
        }
        if document_index.is_some() {
            return Err("DOCX contains duplicate document XML entries".to_owned());
        }
        document_index = Some(index);
    }
    let index = document_index.ok_or_else(|| "DOCX is missing word/document.xml".to_owned())?;
    let entry =
        archive.by_index(index).map_err(|_| "DOCX document XML entry is invalid".to_owned())?;
    if entry.encrypted() {
        return Err("encrypted DOCX files are not supported".to_owned());
    }
    if entry.size() > MAX_DOCX_XML_BYTES as u64 {
        return Err("DOCX document XML exceeds the 16 MiB decompression limit".to_owned());
    }
    let mut xml = Vec::with_capacity(entry.size() as usize);
    entry
        .take(MAX_DOCX_XML_BYTES as u64 + 1)
        .read_to_end(&mut xml)
        .map_err(|_| "DOCX document XML could not be decompressed".to_owned())?;
    if xml.len() > MAX_DOCX_XML_BYTES {
        return Err("DOCX document XML exceeds the 16 MiB decompression limit".to_owned());
    }
    parse_docx_document(&xml)
}

#[derive(Clone, Copy)]
enum OfficeFormat {
    Docx,
    Pptx,
    Xlsx,
}

fn extract_office_text(bytes: &[u8], format: OfficeFormat) -> Result<String, String> {
    match format {
        OfficeFormat::Docx => extract_docx_text(bytes),
        OfficeFormat::Pptx => extract_pptx_text(bytes),
        OfficeFormat::Xlsx => extract_xlsx_text(bytes),
    }
}

fn office_archive<'a>(
    bytes: &'a [u8],
    label: &str,
) -> Result<zip::ZipArchive<Cursor<&'a [u8]>>, String> {
    if bytes.len() > MAX_OFFICE_BYTES {
        return Err(format!("{label} exceeds the 8 MiB input limit"));
    }
    let archive = zip::ZipArchive::new(Cursor::new(bytes))
        .map_err(|_| format!("{label} is not a valid ZIP archive"))?;
    if archive.len() > MAX_DOCX_ZIP_ENTRIES {
        return Err(format!("{label} contains more than {MAX_DOCX_ZIP_ENTRIES} ZIP entries"));
    }
    Ok(archive)
}

fn read_office_entry(
    archive: &mut zip::ZipArchive<Cursor<&[u8]>>,
    name: &str,
    label: &str,
) -> Result<Vec<u8>, String> {
    let mut entry = archive.by_name(name).map_err(|_| format!("{label} is missing {name}"))?;
    if entry.encrypted() {
        return Err(format!("encrypted {label} files are not supported"));
    }
    if entry.size() > MAX_DOCX_XML_BYTES as u64 {
        return Err(format!("{label} XML exceeds the 16 MiB decompression limit"));
    }
    let mut xml = Vec::with_capacity(entry.size() as usize);
    entry
        .by_ref()
        .take(MAX_DOCX_XML_BYTES as u64 + 1)
        .read_to_end(&mut xml)
        .map_err(|_| format!("{label} XML could not be decompressed"))?;
    if xml.len() > MAX_DOCX_XML_BYTES {
        return Err(format!("{label} XML exceeds the 16 MiB decompression limit"));
    }
    Ok(xml)
}

fn office_entry_exists(
    archive: &mut zip::ZipArchive<Cursor<&[u8]>>,
    expected: &str,
    label: &str,
) -> Result<bool, String> {
    let mut found = false;
    for index in 0..archive.len() {
        let entry = archive
            .by_index(index)
            .map_err(|_| format!("{label} contains an invalid ZIP entry"))?;
        let name =
            entry.name().map_err(|_| format!("{label} contains an invalid ZIP entry name"))?;
        if name == expected {
            if found {
                return Err(format!("{label} contains duplicate {expected} entries"));
            }
            found = true;
        }
    }
    Ok(found)
}

fn extract_pptx_text(bytes: &[u8]) -> Result<String, String> {
    let mut archive = office_archive(bytes, "PPTX")?;
    let mut slides = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for index in 0..archive.len() {
        let entry =
            archive.by_index(index).map_err(|_| "PPTX contains an invalid ZIP entry".to_owned())?;
        let name = entry
            .name()
            .map_err(|_| "PPTX contains an invalid ZIP entry name".to_owned())?
            .into_owned();
        if let Some(number) =
            name.strip_prefix("ppt/slides/slide").and_then(|tail| tail.strip_suffix(".xml"))
            && !number.is_empty()
            && number.bytes().all(|byte| byte.is_ascii_digit())
        {
            if !seen.insert(name.clone()) {
                return Err(format!("PPTX contains duplicate {name} entries"));
            }
            slides.push((number.parse::<u32>().unwrap_or(u32::MAX), name));
        }
    }
    slides.sort_by_key(|(number, name)| (*number, name.clone()));
    if slides.is_empty() {
        return Err("PPTX contains no slide XML".to_owned());
    }
    let mut output = String::new();
    for (number, name) in slides {
        let xml = read_office_entry(&mut archive, &name, "PPTX")?;
        let text = parse_pptx_slide(&xml)?;
        if !text.trim().is_empty() {
            append_docx_text(&mut output, &format!("[Slide {number}]\n{text}\n"))?;
        }
    }
    if output.trim().is_empty() {
        return Err("PPTX contains no extractable slide text".to_owned());
    }
    Ok(output.trim().to_owned())
}

fn parse_pptx_slide(xml: &[u8]) -> Result<String, String> {
    use quick_xml::events::Event;
    let mut reader = quick_xml::Reader::from_reader(xml);
    reader.config_mut().trim_text(false);
    let mut output = String::new();
    let mut stack = Vec::<(String, bool)>::new();
    let mut events = 0;
    loop {
        events += 1;
        if events > MAX_DOCX_XML_EVENTS {
            return Err("PPTX slide XML exceeds the event limit".to_owned());
        }
        match reader.read_event() {
            Ok(Event::Start(start)) => {
                if stack.len() >= MAX_DOCX_XML_DEPTH {
                    return Err("PPTX slide XML is nested too deeply".to_owned());
                }
                let name = start.local_name().as_ref().to_owned();
                let in_text = name == "t" || stack.last().is_some_and(|(_, active)| *active);
                stack.push((name, in_text));
            }
            Ok(Event::End(end)) => {
                let name = end.local_name().as_ref().to_owned();
                let Some((opened, _)) = stack.pop() else {
                    return Err("PPTX slide XML has mismatched elements".to_owned());
                };
                if opened != name {
                    return Err("PPTX slide XML has mismatched elements".to_owned());
                }
                if name == "p" {
                    append_docx_text(&mut output, "\n")?;
                }
            }
            Ok(Event::Text(text)) if stack.last().is_some_and(|(_, active)| *active) => {
                let text = text.xml_content(quick_xml::XmlVersion::Implicit1_0);
                append_docx_text(&mut output, &text)?;
            }
            Ok(Event::GeneralRef(reference)) if stack.last().is_some_and(|(_, active)| *active) => {
                let value = xml_reference(&reference)?;
                append_docx_text(&mut output, &value)?;
            }
            Ok(Event::DocType(_)) => {
                return Err("PPTX slide XML may not define entities".to_owned());
            }
            Ok(Event::Eof) => break,
            Ok(_) => {}
            Err(_) => return Err("PPTX slide XML is malformed".to_owned()),
        }
    }
    if !stack.is_empty() {
        return Err("PPTX slide XML has unclosed elements".to_owned());
    }
    Ok(output.trim().to_owned())
}

fn extract_xlsx_text(bytes: &[u8]) -> Result<String, String> {
    let mut archive = office_archive(bytes, "XLSX")?;
    let mut names = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for index in 0..archive.len() {
        let entry =
            archive.by_index(index).map_err(|_| "XLSX contains an invalid ZIP entry".to_owned())?;
        let name = entry
            .name()
            .map_err(|_| "XLSX contains an invalid ZIP entry name".to_owned())?
            .into_owned();
        if let Some(tail) =
            name.strip_prefix("xl/worksheets/sheet").and_then(|tail| tail.strip_suffix(".xml"))
            && !tail.is_empty()
            && tail.bytes().all(|byte| byte.is_ascii_digit())
        {
            if !seen.insert(name.clone()) {
                return Err(format!("XLSX contains duplicate {name} entries"));
            }
            names.push((tail.parse::<u32>().unwrap_or(u32::MAX), name));
        }
    }
    names.sort_by_key(|(number, name)| (*number, name.clone()));
    if names.is_empty() {
        return Err("XLSX contains no worksheet XML".to_owned());
    }
    let shared = if office_entry_exists(&mut archive, "xl/sharedStrings.xml", "XLSX")? {
        let xml = read_office_entry(&mut archive, "xl/sharedStrings.xml", "XLSX")?;
        parse_shared_strings(&xml)?
    } else {
        Vec::new()
    };
    let mut output = String::new();
    for (number, name) in names {
        let xml = read_office_entry(&mut archive, &name, "XLSX")?;
        let rows = parse_xlsx_sheet(&xml, &shared)?;
        append_docx_text(&mut output, &format!("[Sheet {number}]\n{rows}\n"))?;
    }
    if output.trim().is_empty() {
        return Err("XLSX contains no extractable worksheet text".to_owned());
    }
    Ok(output.trim().to_owned())
}

fn parse_shared_strings(xml: &[u8]) -> Result<Vec<String>, String> {
    let mut reader = quick_xml::Reader::from_reader(xml);
    reader.config_mut().trim_text(false);
    let mut strings = Vec::new();
    let mut total_text = 0usize;
    let mut current = String::new();
    let mut in_string = false;
    let mut in_text = false;
    let mut depth = 0usize;
    let mut events = 0usize;
    loop {
        use quick_xml::events::Event;
        events += 1;
        if events > MAX_DOCX_XML_EVENTS {
            return Err("XLSX shared strings exceed the event limit".to_owned());
        }
        match reader.read_event() {
            Ok(Event::Start(start)) => {
                depth += 1;
                if depth > MAX_DOCX_XML_DEPTH {
                    return Err("XLSX shared strings are nested too deeply".to_owned());
                }
                match start.local_name().as_ref() {
                    "si" => {
                        in_string = true;
                        current.clear();
                    }
                    "t" if in_string => in_text = true,
                    _ => {}
                }
            }
            Ok(Event::Text(text)) if in_text => {
                let text = text.xml_content(quick_xml::XmlVersion::Implicit1_0);
                append_docx_text(&mut current, &text)?;
            }
            Ok(Event::GeneralRef(reference)) if in_text => {
                let value = xml_reference(&reference)?;
                append_docx_text(&mut current, &value)?;
            }
            Ok(Event::End(end)) => {
                depth = depth.saturating_sub(1);
                match end.local_name().as_ref() {
                    "t" => in_text = false,
                    "si" if in_string => {
                        total_text = total_text.saturating_add(current.len());
                        if total_text > MAX_DOCX_TEXT_BYTES {
                            return Err("extracted XLSX text exceeds the 512 KiB limit".to_owned());
                        }
                        strings.push(std::mem::take(&mut current));
                        in_string = false;
                    }
                    _ => {}
                }
            }
            Ok(Event::DocType(_)) => {
                return Err("XLSX shared strings may not define entities".to_owned());
            }
            Ok(Event::Eof) => break,
            Ok(_) => {}
            Err(_) => return Err("XLSX shared strings XML is malformed".to_owned()),
        }
    }
    Ok(strings)
}

fn parse_xlsx_sheet(xml: &[u8], shared: &[String]) -> Result<String, String> {
    use quick_xml::events::Event;
    let mut reader = quick_xml::Reader::from_reader(xml);
    reader.config_mut().trim_text(false);
    let mut output = String::new();
    let mut cell_type = String::new();
    let mut value = String::new();
    let mut in_cell = false;
    let mut in_value = false;
    let mut depth = 0usize;
    let mut stack = Vec::<String>::new();
    let mut events = 0usize;
    loop {
        events += 1;
        if events > MAX_DOCX_XML_EVENTS {
            return Err("XLSX worksheet exceeds the event limit".to_owned());
        }
        match reader.read_event() {
            Ok(Event::Start(start)) => {
                depth += 1;
                if depth > MAX_DOCX_XML_DEPTH {
                    return Err("XLSX worksheet is nested too deeply".to_owned());
                }
                let name = start.local_name().as_ref().to_owned();
                stack.push(name.clone());
                match name.as_str() {
                    "c" => {
                        in_cell = true;
                        value.clear();
                        cell_type.clear();
                        for attribute in start.attributes().with_checks(true) {
                            let attribute = attribute
                                .map_err(|_| "XLSX worksheet has invalid attributes".to_owned())?;
                            if attribute.key.local_name().as_ref() == "t" {
                                cell_type = attribute
                                    .normalized_value(quick_xml::XmlVersion::Implicit1_0)
                                    .map_err(|_| "XLSX worksheet has invalid cell type".to_owned())?
                                    .into_owned();
                            }
                        }
                    }
                    "v" | "t" if in_cell => in_value = true,
                    _ => {}
                }
            }
            Ok(Event::Text(text)) if in_value => {
                let text = text.xml_content(quick_xml::XmlVersion::Implicit1_0);
                append_docx_text(&mut value, &text)?;
            }
            Ok(Event::GeneralRef(reference)) if in_value => {
                let text = xml_reference(&reference)?;
                append_docx_text(&mut value, &text)?;
            }
            Ok(Event::End(end)) => {
                depth = depth.saturating_sub(1);
                let name = end.local_name().as_ref().to_owned();
                let Some(opened) = stack.pop() else {
                    return Err("XLSX worksheet has mismatched elements".to_owned());
                };
                if opened != name {
                    return Err("XLSX worksheet has mismatched elements".to_owned());
                }
                match name.as_str() {
                    "v" | "t" => in_value = false,
                    "c" if in_cell => {
                        let cell_value = if cell_type == "s" {
                            value
                                .parse::<usize>()
                                .ok()
                                .and_then(|index| shared.get(index))
                                .cloned()
                                .unwrap_or_default()
                        } else {
                            value.clone()
                        };
                        append_docx_text(&mut output, &cell_value)?;
                        append_docx_text(&mut output, "\t")?;
                        in_cell = false;
                    }
                    "row" => append_docx_text(&mut output, "\n")?,
                    _ => {}
                }
            }
            Ok(Event::DocType(_)) => {
                return Err("XLSX worksheet may not define entities".to_owned());
            }
            Ok(Event::Eof) => break,
            Ok(_) => {}
            Err(_) => return Err("XLSX worksheet XML is malformed".to_owned()),
        }
    }
    if !stack.is_empty() {
        return Err("XLSX worksheet has unclosed elements".to_owned());
    }
    Ok(output.trim().to_owned())
}

fn xml_reference(reference: &quick_xml::events::BytesRef<'_>) -> Result<String, String> {
    if let Some(character) = reference
        .resolve_char_ref()
        .map_err(|_| "Office XML contains an invalid character reference".to_owned())?
    {
        return Ok(character.to_string());
    }
    match reference.as_ref() {
        "amp" => Ok("&".to_owned()),
        "lt" => Ok("<".to_owned()),
        "gt" => Ok(">".to_owned()),
        "quot" => Ok("\"".to_owned()),
        "apos" => Ok("'".to_owned()),
        _ => Err("Office XML contains an unsupported XML entity".to_owned()),
    }
}

fn parse_docx_document(xml: &[u8]) -> Result<String, String> {
    use quick_xml::events::Event;

    let mut reader = quick_xml::Reader::from_reader(xml);
    reader.config_mut().trim_text(false);
    let mut output = String::new();
    let mut stack = Vec::<(String, bool)>::new();
    let mut events = 0usize;
    loop {
        events += 1;
        if events > MAX_DOCX_XML_EVENTS {
            return Err("DOCX document XML exceeds the event limit".to_owned());
        }
        match reader.read_event() {
            Ok(Event::Start(start)) => {
                if stack.len() >= MAX_DOCX_XML_DEPTH {
                    return Err("DOCX document XML is nested too deeply".to_owned());
                }
                let name = start.local_name().as_ref().to_owned();
                let in_text = name == "t" || stack.last().is_some_and(|(_, in_text)| *in_text);
                if name == "tab" && stack.iter().any(|(name, _)| name == "p") {
                    append_docx_text(&mut output, "\t")?;
                } else if name == "br" || name == "cr" {
                    append_docx_text(&mut output, "\n")?;
                }
                stack.push((name, in_text));
            }
            Ok(Event::Empty(element)) => {
                let name = element.local_name();
                match name.as_ref() {
                    "tab" => append_docx_text(&mut output, "\t")?,
                    "br" | "cr" => append_docx_text(&mut output, "\n")?,
                    _ => {}
                }
            }
            Ok(Event::End(end)) => {
                let name = end.local_name().as_ref().to_owned();
                let Some((opened, _)) = stack.pop() else {
                    return Err("DOCX document XML has mismatched elements".to_owned());
                };
                if opened != name {
                    return Err("DOCX document XML has mismatched elements".to_owned());
                }
                if name == "p" && !stack.iter().any(|(parent, _)| parent == "tc") {
                    append_docx_text(&mut output, "\n")?;
                } else if name == "tc" {
                    append_docx_text(&mut output, "\t")?;
                } else if name == "tr" {
                    append_docx_text(&mut output, "\n")?;
                }
            }
            Ok(Event::Text(text)) if stack.last().is_some_and(|(_, in_text)| *in_text) => {
                let decoded = text.xml_content(quick_xml::XmlVersion::Implicit1_0);
                append_docx_text(&mut output, &decoded)?;
            }
            Ok(Event::CData(text)) if stack.last().is_some_and(|(_, in_text)| *in_text) => {
                let decoded = text.xml_content(quick_xml::XmlVersion::Implicit1_0);
                append_docx_text(&mut output, &decoded)?;
            }
            Ok(Event::GeneralRef(reference))
                if stack.last().is_some_and(|(_, in_text)| *in_text) =>
            {
                let value = if let Some(character) = reference.resolve_char_ref().map_err(|_| {
                    "DOCX document XML contains an invalid character reference".to_owned()
                })? {
                    character.to_string()
                } else {
                    match reference.as_ref() {
                        "amp" => "&".to_owned(),
                        "lt" => "<".to_owned(),
                        "gt" => ">".to_owned(),
                        "quot" => "\"".to_owned(),
                        "apos" => "'".to_owned(),
                        _ => return Err("DOCX contains an unsupported XML entity".to_owned()),
                    }
                };
                append_docx_text(&mut output, &value)?;
            }
            Ok(Event::DocType(_)) => {
                return Err("DOCX document XML may not define entities".to_owned());
            }
            Ok(Event::Eof) => break,
            Ok(_) => {}
            Err(_) => return Err("DOCX document XML is malformed".to_owned()),
        }
    }
    if !stack.is_empty() {
        return Err("DOCX document XML has unclosed elements".to_owned());
    }
    let text = output.trim().to_owned();
    if text.is_empty() {
        return Err("DOCX contains no extractable document text".to_owned());
    }
    Ok(text)
}

fn append_docx_text(output: &mut String, text: &str) -> Result<(), String> {
    if output.len().saturating_add(text.len()) > MAX_DOCX_TEXT_BYTES {
        return Err("extracted DOCX text exceeds the 512 KiB limit".to_owned());
    }
    output.push_str(text);
    Ok(())
}

fn read_bounded(path: &Path, max_bytes: usize, reference: &str) -> Result<Vec<u8>, String> {
    let file = std::fs::File::open(path)
        .map_err(|error| format!("could not read `@{{{reference}}}`: {error}"))?;
    let mut bytes = Vec::new();
    file.take(max_bytes.saturating_add(1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|error| format!("could not read `@{{{reference}}}`: {error}"))?;
    if bytes.len() > max_bytes {
        return Err(format!("`@{{{reference}}}` exceeds the {max_bytes}-byte attachment limit"));
    }
    Ok(bytes)
}

fn is_pdf(bytes: &[u8]) -> bool {
    bytes.starts_with(b"%PDF-")
}

fn extract_pdf_text(bytes: &[u8]) -> Result<String, String> {
    if bytes.len() > MAX_PDF_BYTES {
        return Err(format!("PDF exceeds the {} MiB input limit", MAX_PDF_BYTES / (1024 * 1024)));
    }
    let document = lopdf::Document::load_mem_with_options(
        bytes,
        lopdf::LoadOptions::with_max_decompressed_size(MAX_PDF_DOCUMENT_DECOMPRESSED_BYTES),
    )
    .map_err(|_| "PDF is malformed, encrypted, or exceeds the decompression limit".to_owned())?;
    let pages = document.get_pages();
    if pages.is_empty() {
        return Err("PDF contains no pages".to_owned());
    }
    if pages.len() > MAX_PDF_PAGES {
        return Err(format!("PDF contains more than {MAX_PDF_PAGES} pages"));
    }

    let mut output = String::new();
    for page in pages.keys() {
        let text = document
            .extract_text_with_limit(&[*page], MAX_PDF_PAGE_DECOMPRESSED_BYTES)
            .map_err(|_| format!("page {page} is malformed or exceeds its extraction limit"))?;
        if text.trim().is_empty() {
            continue;
        }
        let page_header = format!("\n\n[PDF page {page}]\n");
        if output.len().saturating_add(page_header.len()).saturating_add(text.len())
            > MAX_PDF_TEXT_BYTES
        {
            return Err(format!(
                "extracted PDF text exceeds the {} KiB limit",
                MAX_PDF_TEXT_BYTES / 1024
            ));
        }
        output.push_str(&page_header);
        output.push_str(&text);
    }
    if output.trim().is_empty() {
        return Err("PDF contains no extractable text; image-only PDFs need OCR".to_owned());
    }
    Ok(output.trim().to_owned())
}

/// Renders bounded, text-first details for attachments before they are sent.
/// Image payload bytes are never copied into the preview.
#[must_use]
pub fn render_preview(attachments: &[Attachment]) -> String {
    if attachments.is_empty() {
        return "No file context to preview. Add an `@{path}` reference or attach a file first."
            .to_owned();
    }

    let mut preview = String::new();
    for attachment in attachments {
        if preview.chars().count() >= MAX_PREVIEW_CHARS {
            break;
        }
        let remaining = MAX_PREVIEW_CHARS.saturating_sub(preview.chars().count());
        let kind = if attachment.kind == AttachmentKind::Image { "image" } else { "text" };
        let name = attachment
            .name
            .as_deref()
            .unwrap_or("attachment")
            .chars()
            .map(|character| if character.is_control() { ' ' } else { character })
            .collect::<String>();
        let header = format!("--- {name} · {kind} · {} bytes ---\n", attachment.data.len());
        preview.extend(header.chars().take(remaining));
        if attachment.kind == AttachmentKind::Image {
            let remaining = MAX_PREVIEW_CHARS.saturating_sub(preview.chars().count());
            preview.extend(
                format!("[image payload omitted; MIME type {}]\n", attachment.mime)
                    .chars()
                    .take(remaining),
            );
            continue;
        }

        let remaining = MAX_PREVIEW_CHARS.saturating_sub(preview.chars().count());
        let text_limit = MAX_PREVIEW_CHARS_PER_ATTACHMENT.min(remaining);
        let mut safe_text = attachment
            .data
            .chars()
            .filter(|character| !character.is_control() || matches!(*character, '\n' | '\t'))
            .map(|character| if character == '\t' { ' ' } else { character });
        let text = safe_text.by_ref().take(text_limit).collect::<String>();
        let truncated = safe_text.next().is_some();
        preview.push_str(&text);
        if truncated {
            let remaining = MAX_PREVIEW_CHARS.saturating_sub(preview.chars().count());
            preview.extend("\n[… preview truncated …]\n".chars().take(remaining));
        } else if !preview.ends_with('\n') {
            preview.push('\n');
        }
    }
    if preview.chars().count() >= MAX_PREVIEW_CHARS {
        preview.truncate(
            preview.char_indices().nth(MAX_PREVIEW_CHARS).map_or(preview.len(), |(i, _)| i),
        );
        preview.push_str("\n[… preview output limit reached …]");
    }
    preview
}

/// Resolves explicit workspace references and renders them without admitting a
/// prompt or evaluating shell interpolation.
pub fn preview_mentions(
    references: &str,
    root: &Path,
    existing: &[Attachment],
) -> Result<String, String> {
    let (attachments, _) = resolve_mentions(references, root, existing)?;
    Ok(render_preview(&attachments))
}

fn directory_listing(root: &Path, directory: &Path) -> Result<String, String> {
    let mut files = workspace_files(root)
        .into_iter()
        .filter(|relative| {
            root.join(relative)
                .canonicalize()
                .is_ok_and(|path| path.is_file() && path.starts_with(directory))
        })
        .collect::<Vec<_>>();
    files.sort_by_key(|path| path.to_ascii_lowercase());
    if files.len() > MAX_DIRECTORY_FILES {
        return Err(format!(
            "directory contains more than {MAX_DIRECTORY_FILES} visible files; attach a narrower directory"
        ));
    }
    let listing =
        if files.is_empty() { "(no visible files)".to_string() } else { files.join("\n") };
    let file_word = if files.len() == 1 { "file" } else { "files" };
    let output = format!(
        "{} {file_word} visible after Git and Picogent ignore rules:\n{listing}",
        files.len()
    );
    if output.len() > MAX_DIRECTORY_LISTING_BYTES {
        return Err(format!(
            "directory listing exceeds {} KiB; attach a narrower directory",
            MAX_DIRECTORY_LISTING_BYTES / 1024
        ));
    }
    Ok(output)
}

fn parse_line_range(reference: &str) -> Result<FileReference<'_>, String> {
    let Some(marker) = reference.rfind("#L") else { return Ok((reference, None)) };
    let path = &reference[..marker];
    let range = &reference[marker + 2..];
    let (first, last) = match range.split_once("-L") {
        Some((first, last)) => (parse_line_number(first), parse_line_number(last)),
        None => {
            let first = parse_line_number(range);
            (first, first)
        }
    };
    let first = first.ok_or_else(|| format!("invalid line range in `@{{{reference}}}`"))?;
    let last = last.ok_or_else(|| format!("invalid line range in `@{{{reference}}}`"))?;
    if path.trim().is_empty() || first == 0 || last < first || last - first >= 200 {
        return Err(format!("line range in `@{{{reference}}}` must span 1 to 200 lines"));
    }
    Ok((path, Some((first, last))))
}

fn parse_line_number(value: &str) -> Option<usize> {
    (!value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit()))
        .then(|| value.parse().ok())
        .flatten()
}

fn select_lines(body: &str, first: usize, last: usize, reference: &str) -> Result<String, String> {
    let lines = body.lines().collect::<Vec<_>>();
    if last > lines.len() {
        return Err(format!(
            "line range in `@{{{reference}}}` ends at {last}, but the file has {} lines",
            lines.len()
        ));
    }
    Ok(lines[first - 1..last]
        .iter()
        .enumerate()
        .map(|(offset, line)| format!("{}: {line}", first + offset))
        .collect::<Vec<_>>()
        .join("\n"))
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

#[cfg(test)]
mod tests {
    use super::*;

    fn docx_with_document(xml: &str) -> Vec<u8> {
        use std::io::Write;
        use zip::write::SimpleFileOptions;

        let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
        writer
            .start_file("word/document.xml", SimpleFileOptions::default())
            .expect("start document XML");
        writer.write_all(xml.as_bytes()).expect("write document XML");
        writer.finish().expect("finish DOCX archive").into_inner()
    }

    fn office_zip(files: &[(&str, &str)]) -> Vec<u8> {
        use std::io::Write;
        use zip::write::SimpleFileOptions;

        let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
        for (name, contents) in files {
            writer.start_file(*name, SimpleFileOptions::default()).expect("start Office part");
            writer.write_all(contents.as_bytes()).expect("write Office part");
        }
        writer.finish().expect("finish Office archive").into_inner()
    }

    fn tar_archive(path: &str, contents: &[u8]) -> Vec<u8> {
        let mut bytes = Vec::new();
        {
            let mut builder = tar::Builder::new(&mut bytes);
            let mut header = tar::Header::new_gnu();
            header.set_path(path).expect("set TAR path");
            header.set_size(contents.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            builder.append(&header, contents).expect("append TAR entry");
            builder.finish().expect("finish TAR archive");
        }
        bytes
    }

    fn tar_traversal_archive() -> Vec<u8> {
        let mut bytes = tar_archive("outside.txt", b"escape");
        bytes[..100].fill(0);
        bytes[..15].copy_from_slice(b"../outside.txt\0");
        bytes[148..156].fill(b' ');
        let checksum = bytes.iter().map(|byte| u32::from(*byte)).sum::<u32>();
        let encoded = format!("{checksum:06o}\0 ");
        bytes[148..156].copy_from_slice(encoded.as_bytes());
        bytes
    }

    fn pdf_with_pages(texts: &[&str]) -> Vec<u8> {
        use lopdf::content::{Content, Operation};
        use lopdf::{Document, Object, Stream, dictionary};

        let mut document = Document::with_version("1.5");
        let pages_id = document.new_object_id();
        let font_id = document.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type1",
            "BaseFont" => "Courier",
        });
        let resources_id = document.add_object(dictionary! {
            "Font" => dictionary! { "F1" => font_id },
        });
        let page_ids = texts
            .iter()
            .map(|text| {
                let content = Content {
                    operations: vec![
                        Operation::new("BT", vec![]),
                        Operation::new("Tf", vec!["F1".into(), 12.into()]),
                        Operation::new("Tj", vec![Object::string_literal(*text)]),
                        Operation::new("ET", vec![]),
                    ],
                };
                let content_id =
                    document.add_object(Stream::new(dictionary! {}, content.encode().unwrap()));
                document
                    .add_object(dictionary! {
                        "Type" => "Page",
                        "Parent" => pages_id,
                        "Contents" => content_id,
                    })
                    .into()
            })
            .collect::<Vec<Object>>();
        document.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => page_ids,
                "Count" => texts.len() as i64,
                "Resources" => resources_id,
                "MediaBox" => vec![0.into(), 0.into(), 595.into(), 842.into()],
            }),
        );
        let catalog_id = document.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
        });
        document.trailer.set("Root", catalog_id);
        let mut bytes = Vec::new();
        document.save_to(&mut bytes).unwrap();
        bytes
    }

    #[test]
    fn file_mentions_can_select_a_bounded_numbered_line_range() {
        let workspace = tempfile::tempdir().expect("workspace");
        std::fs::write(workspace.path().join("source.rs"), "one\ntwo\nthree\nfour\n")
            .expect("write source");

        let (attachments, names) =
            resolve_mentions("Explain @{source.rs#L2-L3}", workspace.path(), &[])
                .expect("resolve range");

        assert_eq!(names, vec!["source.rs#L2-L3"]);
        assert_eq!(attachments[0].name.as_deref(), Some("source.rs#L2-L3"));
        assert_eq!(attachments[0].data, "2: two\n3: three");
    }

    #[test]
    fn file_mentions_reject_out_of_bounds_and_oversized_ranges() {
        let workspace = tempfile::tempdir().expect("workspace");
        std::fs::write(workspace.path().join("source.rs"), "one\ntwo\n").expect("write source");
        assert!(resolve_mentions("@{source.rs#L1-L3}", workspace.path(), &[]).is_err());
        assert!(resolve_mentions("@{source.rs#L1-L201}", workspace.path(), &[]).is_err());
    }

    #[test]
    fn pdf_mentions_extract_bounded_page_numbered_text() {
        let workspace = tempfile::tempdir().expect("workspace");
        std::fs::write(
            workspace.path().join("spec.pdf"),
            pdf_with_pages(&["first page", "second page"]),
        )
        .expect("write PDF");

        let (attachments, names) =
            resolve_mentions("Summarize @{spec.pdf}", workspace.path(), &[]).expect("PDF text");

        assert_eq!(names, ["spec.pdf"]);
        assert_eq!(attachments[0].kind, AttachmentKind::File);
        assert_eq!(attachments[0].mime, "text/plain");
        assert!(attachments[0].data.contains("[PDF page 1]"));
        assert!(attachments[0].data.contains("first page"));
        assert!(attachments[0].data.contains("[PDF page 2]"));
        assert!(attachments[0].data.contains("second page"));
    }

    #[test]
    fn docx_mentions_extract_paragraphs_tables_and_entities() {
        let workspace = tempfile::tempdir().expect("workspace");
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
            <w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">
              <w:body>
                <w:p><w:r><w:t>First &amp; second</w:t></w:r></w:p>
                <w:tbl><w:tr><w:tc><w:p><w:r><w:t>cell one</w:t></w:r></w:p></w:tc>
                  <w:tc><w:p><w:r><w:t>cell &#x32;</w:t></w:r></w:p></w:tc></w:tr></w:tbl>
                <w:p><w:r><w:t>Last</w:t></w:r></w:p>
              </w:body>
            </w:document>"#;
        std::fs::write(workspace.path().join("spec.DOCX"), docx_with_document(xml))
            .expect("write DOCX");

        let (attachments, names) =
            resolve_mentions("Summarize @{spec.DOCX}", workspace.path(), &[]).expect("DOCX text");

        assert_eq!(names, vec!["spec.DOCX"]);
        assert_eq!(attachments[0].mime, "text/plain");
        assert_eq!(attachments[0].data, "First & second\ncell one\tcell 2\t\nLast");
    }

    #[test]
    fn docx_rejects_malformed_archives_entities_and_line_ranges() {
        assert!(extract_docx_text(b"not a zip file").is_err());
        assert!(parse_docx_document(
            br#"<!DOCTYPE x [<!ENTITY leak "expanded">]><w:document><w:p><w:t>&leak;</w:t></w:p></w:document>"#
        )
        .is_err());

        let workspace = tempfile::tempdir().expect("workspace");
        std::fs::write(
            workspace.path().join("spec.docx"),
            docx_with_document("<w:document><w:p><w:t>text</w:t></w:p></w:document>"),
        )
        .expect("write DOCX");
        assert!(resolve_mentions("@{spec.docx#L1}", workspace.path(), &[]).is_err());
    }

    #[test]
    fn archive_mentions_extract_bounded_text_with_source_attribution() {
        let workspace = tempfile::tempdir().expect("workspace");
        std::fs::write(
            workspace.path().join("sources.zip"),
            office_zip(&[("src/lib.rs", "fn main() {}\n"), ("image.bin", "\0\0")]),
        )
        .expect("write ZIP");

        let (attachments, names) =
            resolve_mentions("Review @{sources.zip}", workspace.path(), &[]).expect("ZIP text");

        assert_eq!(names, ["sources.zip"]);
        assert!(attachments[0].data.contains("src/lib.rs"));
        assert!(attachments[0].data.contains("fn main()"));
        assert!(!attachments[0].data.contains("image.bin"));
    }

    #[test]
    fn tar_mentions_extract_text_and_reject_traversal() {
        let workspace = tempfile::tempdir().expect("workspace");
        std::fs::write(
            workspace.path().join("sources.tar"),
            tar_archive("src/lib.rs", b"pub fn answer() -> u8 { 42 }\n"),
        )
        .expect("write TAR");
        let (attachments, _) =
            resolve_mentions("Review @{sources.tar}", workspace.path(), &[]).expect("TAR text");
        assert!(attachments[0].data.contains("pub fn answer"));

        std::fs::write(workspace.path().join("escape.tar"), tar_traversal_archive())
            .expect("write traversal TAR");
        assert!(resolve_mentions("@{escape.tar}", workspace.path(), &[]).is_err());
    }

    #[test]
    fn archive_mentions_enforce_entry_text_caps() {
        let workspace = tempfile::tempdir().expect("workspace");
        std::fs::write(
            workspace.path().join("large.zip"),
            office_zip(&[("large.txt", &"x".repeat(MAX_ARCHIVE_ENTRY_BYTES + 1))]),
        )
        .expect("write large ZIP");
        assert!(resolve_mentions("@{large.zip}", workspace.path(), &[]).is_err());
    }

    #[test]
    fn docx_extraction_enforces_decompressed_and_text_limits() {
        assert!(
            extract_docx_text(&docx_with_document(&format!(
                "<document><p><t>{}</t></p></document>",
                "x".repeat(MAX_DOCX_TEXT_BYTES + 1)
            )))
            .is_err()
        );
        assert!(
            extract_docx_text(&docx_with_document(&format!(
                "<document><p><t>{}</t></p></document>",
                "x".repeat(MAX_DOCX_XML_BYTES + 1)
            )))
            .is_err()
        );
    }

    #[test]
    fn pptx_mentions_extract_slide_text_in_numeric_order() {
        let workspace = tempfile::tempdir().expect("workspace");
        let pptx = office_zip(&[
            (
                "ppt/slides/slide2.xml",
                r#"<p:sld xmlns:p="p" xmlns:a="a"><a:p><a:r><a:t>Second</a:t></a:r></a:p></p:sld>"#,
            ),
            (
                "ppt/slides/slide1.xml",
                r#"<p:sld xmlns:p="p" xmlns:a="a"><a:p><a:r><a:t>First</a:t></a:r></a:p></p:sld>"#,
            ),
        ]);
        std::fs::write(workspace.path().join("deck.pptx"), pptx).expect("write PPTX");

        let (attachments, _) = resolve_mentions("Summarize @{deck.pptx}", workspace.path(), &[])
            .expect("extract PPTX");

        assert!(
            attachments[0].data.find("[Slide 1]").expect("first")
                < attachments[0].data.find("[Slide 2]").expect("second")
        );
        assert!(attachments[0].data.contains("First"));
        assert!(attachments[0].data.contains("Second"));
    }

    #[test]
    fn xlsx_mentions_resolve_shared_and_inline_strings() {
        let workspace = tempfile::tempdir().expect("workspace");
        let xlsx = office_zip(&[
            (
                "xl/sharedStrings.xml",
                r#"<sst><si><t>Name</t></si><si><r><t>Ada</t></r></si></sst>"#,
            ),
            (
                "xl/worksheets/sheet1.xml",
                r#"<worksheet><sheetData><row><c t="s"><v>0</v></c><c t="s"><v>1</v></c></row><row><c t="inlineStr"><is><t>Engineer</t></is></c></row></sheetData></worksheet>"#,
            ),
        ]);
        std::fs::write(workspace.path().join("staff.xlsx"), xlsx).expect("write XLSX");

        let (attachments, _) = resolve_mentions("Summarize @{staff.xlsx}", workspace.path(), &[])
            .expect("extract XLSX");

        assert!(attachments[0].data.contains("[Sheet 1]"));
        assert!(attachments[0].data.contains("Name\tAda\t"));
        assert!(attachments[0].data.contains("Engineer"));
    }

    #[test]
    fn office_extractors_reject_dtds_and_line_ranges() {
        let pptx = office_zip(&[(
            "ppt/slides/slide1.xml",
            "<!DOCTYPE x [<!ENTITY leak 'x'>]><s><p><t>&leak;</t></p></s>",
        )]);
        assert!(extract_pptx_text(&pptx).is_err());
        let xlsx = office_zip(&[(
            "xl/worksheets/sheet1.xml",
            "<!DOCTYPE x><worksheet><sheetData/></worksheet>",
        )]);
        assert!(extract_xlsx_text(&xlsx).is_err());

        let workspace = tempfile::tempdir().expect("workspace");
        std::fs::write(
            workspace.path().join("deck.pptx"),
            office_zip(&[("ppt/slides/slide1.xml", "<s/>")]),
        )
        .expect("write PPTX");
        assert!(resolve_mentions("@{deck.pptx#L1}", workspace.path(), &[]).is_err());
    }

    #[test]
    fn pdf_mentions_reject_line_ranges_page_overflow_and_scanned_documents() {
        let workspace = tempfile::tempdir().expect("workspace");
        std::fs::write(workspace.path().join("one.pdf"), pdf_with_pages(&["one page"]))
            .expect("write PDF");
        assert!(
            resolve_mentions("@{one.pdf#L1-L2}", workspace.path(), &[])
                .unwrap_err()
                .contains("line ranges")
        );

        std::fs::write(
            workspace.path().join("many.pdf"),
            pdf_with_pages(&vec!["page"; MAX_PDF_PAGES + 1]),
        )
        .expect("write large page count PDF");
        assert!(
            resolve_mentions("@{many.pdf}", workspace.path(), &[])
                .unwrap_err()
                .contains("more than 200 pages")
        );

        std::fs::write(workspace.path().join("scan.pdf"), pdf_with_pages(&[""]))
            .expect("write empty page PDF");
        assert!(
            resolve_mentions("@{scan.pdf}", workspace.path(), &[])
                .unwrap_err()
                .contains("image-only PDFs need OCR")
        );

        let long_page = "x".repeat(MAX_PDF_TEXT_BYTES + 1);
        std::fs::write(workspace.path().join("long.pdf"), pdf_with_pages(&[long_page.as_str()]))
            .expect("write long-text PDF");
        assert!(
            resolve_mentions("@{long.pdf}", workspace.path(), &[])
                .unwrap_err()
                .contains("extracted PDF text")
        );
    }

    #[test]
    fn directory_mentions_attach_an_ignore_aware_bounded_file_listing() {
        let workspace = tempfile::tempdir().expect("workspace");
        std::fs::create_dir(workspace.path().join(".git")).expect("create repository marker");
        std::fs::create_dir_all(workspace.path().join("src/nested")).expect("create src");
        std::fs::write(workspace.path().join("src/lib.rs"), "source").expect("source");
        std::fs::write(workspace.path().join("src/local.tmp"), "ignored").expect("ignored");
        std::fs::write(workspace.path().join("src/private.txt"), "private")
            .expect("Picogent-ignored file");
        std::fs::write(workspace.path().join("src/nested/secret.txt"), "nested private")
            .expect("nested Picogent-ignored file");
        std::fs::write(workspace.path().join(".gitignore"), "src/local.tmp\n")
            .expect("ignore file");
        std::fs::write(workspace.path().join(".picogentignore"), "src/private.txt\n")
            .expect("Picogent ignore file");
        std::fs::write(workspace.path().join("src/nested/.picogentignore"), "secret.txt\n")
            .expect("nested Picogent ignore file");

        let visible_files = workspace_files(workspace.path());
        assert!(visible_files.contains(&"src/lib.rs".to_owned()));
        assert!(!visible_files.contains(&"src/local.tmp".to_owned()));
        assert!(!visible_files.contains(&"src/private.txt".to_owned()));
        assert!(!visible_files.contains(&"src/nested/secret.txt".to_owned()));

        let (attachments, names) =
            resolve_mentions("Review @{src}", workspace.path(), &[]).expect("directory context");

        assert_eq!(names, vec!["src"]);
        assert_eq!(attachments.len(), 1);
        assert_eq!(
            attachments[0].data,
            "1 file visible after Git and Picogent ignore rules:\nsrc/lib.rs"
        );
        assert!(!attachments[0].data.contains("local.tmp"));
        assert!(!attachments[0].data.contains("private.txt"));
        assert!(!attachments[0].data.contains("secret.txt"));

        let preview = preview_mentions("Review @{src}", workspace.path(), &[])
            .expect("preview directory context");
        assert!(preview.contains("1 file visible after Git and Picogent ignore rules"));
        assert!(preview.contains("src/lib.rs"));
        assert!(!preview.contains("private.txt"));
    }

    #[test]
    fn directory_mentions_refuse_unbounded_or_line_ranged_requests() {
        let workspace = tempfile::tempdir().expect("workspace");
        std::fs::create_dir_all(workspace.path().join("src")).expect("create src");
        assert!(resolve_mentions("@{src#L1-L2}", workspace.path(), &[]).is_err());
        for index in 0..=MAX_DIRECTORY_FILES {
            std::fs::write(workspace.path().join(format!("src/{index}.txt")), "x")
                .expect("create listed file");
        }
        assert!(
            resolve_mentions("@{src}", workspace.path(), &[])
                .unwrap_err()
                .contains("narrower directory")
        );
    }

    #[test]
    fn context_report_explains_picogent_and_git_ignore_matches() {
        let workspace = tempfile::tempdir().expect("workspace");
        std::fs::create_dir_all(workspace.path().join("src/nested")).expect("create tree");
        std::fs::write(workspace.path().join("src/lib.rs"), "pub fn run() {}").unwrap();
        std::fs::write(workspace.path().join("src/private.txt"), "secret").unwrap();
        std::fs::write(workspace.path().join("src/nested/generated.rs"), "generated").unwrap();
        std::fs::write(workspace.path().join(".picogentignore"), "src/private.txt\n").unwrap();
        std::fs::write(workspace.path().join("src/nested/.gitignore"), "generated.rs\n").unwrap();

        let report = workspace_context_report(workspace.path()).expect("context report");
        assert!(report.visible_files.iter().any(|path| path == "src/lib.rs"));
        assert!(report.ignored_files.iter().any(|entry| {
            entry.path == "src/private.txt"
                && entry.source == ".picogentignore"
                && entry.pattern == "src/private.txt"
        }));
        assert!(report.ignored_files.iter().any(|entry| {
            entry.path == "src/nested/generated.rs"
                && entry.source == "src/nested/.gitignore"
                && entry.pattern == "generated.rs"
        }));
    }

    #[test]
    fn explicit_file_reference_overrides_context_ignore_selection() {
        let workspace = tempfile::tempdir().expect("workspace");
        std::fs::write(workspace.path().join(".picogentignore"), "private.txt\n").unwrap();
        std::fs::write(workspace.path().join("private.txt"), "explicitly requested\n").unwrap();

        let report = workspace_context_report(workspace.path()).expect("context report");
        assert!(!report.visible_files.iter().any(|path| path == "private.txt"));
        let (attachments, names) =
            resolve_mentions("Read @{private.txt}", workspace.path(), &[]).expect("explicit read");
        assert_eq!(names, ["private.txt"]);
        assert_eq!(attachments[0].data, "explicitly requested\n");
    }

    #[test]
    fn preview_shows_text_and_image_metadata_without_image_payload() {
        let attachments = vec![
            Attachment {
                kind: AttachmentKind::File,
                mime: "text/plain".to_owned(),
                data: "useful context".to_owned(),
                name: Some("notes.md".to_owned()),
            },
            Attachment {
                kind: AttachmentKind::Image,
                mime: "image/png".to_owned(),
                data: "encoded-image-payload".to_owned(),
                name: Some("diagram.png".to_owned()),
            },
        ];

        let preview = render_preview(&attachments);

        assert!(preview.contains("notes.md"));
        assert!(preview.contains("useful context"));
        assert!(preview.contains("diagram.png"));
        assert!(preview.contains("image/png"));
        assert!(!preview.contains("encoded-image-payload"));
    }

    #[test]
    fn preview_removes_terminal_control_characters_from_text() {
        let attachments = vec![Attachment {
            kind: AttachmentKind::File,
            mime: "text/plain".to_owned(),
            data: "before\u{1b}[31mafter\u{7}".to_owned(),
            name: Some("notes.txt".to_owned()),
        }];

        let preview = render_preview(&attachments);

        assert!(preview.contains("before[31mafter"));
        assert!(!preview.contains('\u{1b}'));
        assert!(!preview.contains('\u{7}'));
    }

    #[test]
    fn preview_is_bounded_for_large_text_attachments() {
        let attachments = vec![Attachment {
            kind: AttachmentKind::File,
            mime: "text/plain".to_owned(),
            data: "x".repeat(MAX_PREVIEW_CHARS * 2),
            name: Some("large.txt".to_owned()),
        }];

        let preview = render_preview(&attachments);

        assert!(preview.chars().count() <= MAX_PREVIEW_CHARS + 40);
        assert!(preview.contains("preview truncated") || preview.contains("output limit reached"));
    }

    #[test]
    fn preview_resolves_workspace_references_without_admitting_them() {
        let workspace = tempfile::tempdir().expect("workspace");
        std::fs::write(workspace.path().join("notes.md"), "review these notes")
            .expect("write context file");

        let preview =
            preview_mentions("@{notes.md}", workspace.path(), &[]).expect("preview workspace file");

        assert!(preview.contains("notes.md"));
        assert!(preview.contains("review these notes"));
    }
}
