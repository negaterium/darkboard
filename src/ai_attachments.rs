//! Session-only image and text-file attachments shared by the local and Codex AI providers.
//! Clipboard file drops are read with strict size limits and are never persisted or executed.

use crate::codex_image::{
    ImageAttachment, MAX_IMAGE_DATA_URL_BYTES, MAX_PIXELS, MAX_TOTAL_DATA_URL_BYTES,
    clipboard_image, encode_rgba,
};
use std::{
    fs::File,
    io::{Cursor, Read},
    path::{Path, PathBuf},
};

pub const MAX_ATTACHMENTS: usize = 8;
pub const MAX_IMAGES: usize = 4;
pub const MAX_TEXT_FILE_BYTES: usize = 512 * 1024;
pub const MAX_TOTAL_TEXT_BYTES: usize = 2 * 1024 * 1024;
const MAX_FILE_BYTES: usize = 16 * 1024 * 1024;
const MAX_CLIPBOARD_FILES: usize = 8;
const MAX_CLIPBOARD_RAW_BYTES: usize = 32 * 1024 * 1024;
const MAX_IMAGE_EDGE: u32 = 16_384;
const MAX_DECODE_BYTES: u64 = 96 * 1024 * 1024;

#[derive(Clone, Debug)]
pub enum AttachmentKind {
    Image(ImageAttachment),
    Text(String),
}

#[derive(Clone, Debug)]
pub struct Attachment {
    pub name: String,
    pub kind: AttachmentKind,
    source_bytes: usize,
    context: bool,
}

impl Attachment {
    pub fn text(name: impl Into<String>, contents: impl Into<String>) -> Self {
        Self::text_with_kind(name, contents, false)
    }

    pub fn context_text(name: impl Into<String>, contents: impl Into<String>) -> Self {
        Self::text_with_kind(name, contents, true)
    }

    pub fn image(name: impl Into<String>, image: ImageAttachment) -> Self {
        let source_bytes = image.encoded_bytes();
        Self {
            name: name.into(),
            kind: AttachmentKind::Image(image),
            source_bytes,
            context: false,
        }
    }

    fn text_with_kind(
        name: impl Into<String>,
        contents: impl Into<String>,
        context: bool,
    ) -> Self {
        let contents = contents.into();
        let source_bytes = contents.len();
        Self {
            name: name.into(),
            kind: AttachmentKind::Text(contents),
            source_bytes,
            context,
        }
    }

    pub fn is_image(&self) -> bool {
        matches!(&self.kind, AttachmentKind::Image(_))
    }

    pub fn is_context(&self) -> bool {
        self.context
    }

    pub fn display_detail(&self) -> String {
        match &self.kind {
            AttachmentKind::Image(image) => format!(
                "Image · {} × {} · {} KB",
                image.width,
                image.height,
                self.source_bytes.div_ceil(1024)
            ),
            AttachmentKind::Text(_) => {
                format!("Text file · {} KB", self.source_bytes.div_ceil(1024))
            }
        }
    }
}

pub fn try_extend(current: &mut Vec<Attachment>, incoming: Vec<Attachment>) -> Result<(), String> {
    if current.len().saturating_add(incoming.len()) > MAX_ATTACHMENTS {
        return Err(format!("Up to {MAX_ATTACHMENTS} files can be attached to one message"));
    }
    let images = current
        .iter()
        .chain(incoming.iter())
        .filter(|item| item.is_image())
        .count();
    if images > MAX_IMAGES {
        return Err(format!("Up to {MAX_IMAGES} images can be attached to one message"));
    }
    let image_bytes = current
        .iter()
        .chain(incoming.iter())
        .filter_map(|item| match &item.kind {
            AttachmentKind::Image(image) => Some(image.encoded_bytes()),
            AttachmentKind::Text(_) => None,
        })
        .sum::<usize>();
    if image_bytes > MAX_TOTAL_DATA_URL_BYTES {
        return Err("Attached images exceed the 24 MiB combined limit".into());
    }
    let text_bytes = current
        .iter()
        .chain(incoming.iter())
        .filter_map(|item| match &item.kind {
            AttachmentKind::Text(text) => Some(text.len()),
            AttachmentKind::Image(_) => None,
        })
        .sum::<usize>();
    if text_bytes > MAX_TOTAL_TEXT_BYTES {
        return Err("Attached text files exceed the 2 MiB combined limit".into());
    }
    current.extend(incoming);
    Ok(())
}

/// Replaces the generated context attachment while preserving user attachments.
/// Validation happens on a clone so an over-limit replacement leaves the current
/// selection untouched.
pub fn replace_context(
    current: &mut Vec<Attachment>,
    incoming: Attachment,
) -> Result<String, String> {
    let mut next = current.clone();
    next.retain(|item| !item.is_context());
    try_extend(&mut next, vec![incoming])?;
    let result = summary(&next);
    *current = next;
    Ok(result)
}

/// Removes generated context attachments while preserving user attachments.
/// Returns the number of context attachments removed.
pub fn clear_context(current: &mut Vec<Attachment>) -> usize {
    let before = current.len();
    current.retain(|item| !item.is_context());
    before - current.len()
}

pub fn summary(attachments: &[Attachment]) -> String {
    let images = attachments.iter().filter(|item| item.is_image()).count();
    let files = attachments.len().saturating_sub(images);
    let mut parts = Vec::new();
    if images > 0 {
        parts.push(format!("{images} image{}", if images == 1 { "" } else { "s" }));
    }
    if files > 0 {
        parts.push(format!("{files} file{}", if files == 1 { "" } else { "s" }));
    }
    let names = attachments
        .iter()
        .map(|item| item.name.as_str())
        .collect::<Vec<_>>()
        .join(" · ");
    format!("{} attached · {names}", parts.join(" + "))
}

/// Returns the exact generated context text currently attached to a message.
/// User-provided files are intentionally omitted from this preview so the UI
/// can show the context that will be sent without duplicating arbitrary files.
pub fn context_preview(attachments: &[Attachment]) -> String {
    attachments
        .iter()
        .filter(|item| item.is_context())
        .map(|item| match &item.kind {
            AttachmentKind::Text(contents) => contents.clone(),
            AttachmentKind::Image(_) => item.display_detail(),
        })
        .collect::<Vec<_>>()
        .join("\n\n")
}

#[cfg(windows)]
pub fn clipboard_has_attachments() -> bool {
    use windows_sys::Win32::{
        System::{DataExchange::IsClipboardFormatAvailable, Ole::{CF_DIB, CF_DIBV5, CF_HDROP}},
    };
    unsafe {
        IsClipboardFormatAvailable(u32::from(CF_HDROP)) != 0
            || IsClipboardFormatAvailable(u32::from(CF_DIBV5)) != 0
            || IsClipboardFormatAvailable(u32::from(CF_DIB)) != 0
    }
}

#[cfg(not(windows))]
pub fn clipboard_has_attachments() -> bool {
    false
}

pub fn read_clipboard_attachments() -> Result<Vec<Attachment>, String> {
    #[cfg(windows)]
    {
        if let Some(paths) = clipboard_file_paths()? {
            if !paths.is_empty() {
                if paths.len() > MAX_CLIPBOARD_FILES {
                    return Err(format!("Select up to {MAX_CLIPBOARD_FILES} files at a time"));
                }
                let mut total_raw = 0usize;
                let mut attachments = Vec::with_capacity(paths.len());
                for path in paths {
                    let (attachment, bytes) = read_file(&path)?;
                    total_raw = total_raw.saturating_add(bytes);
                    if total_raw > MAX_CLIPBOARD_RAW_BYTES {
                        return Err("Selected files exceed the 32 MiB total read limit".into());
                    }
                    attachments.push(attachment);
                }
                return Ok(attachments);
            }
        }
        clipboard_image().map(|image| {
            vec![Attachment {
                name: "Clipboard image".into(),
                source_bytes: image.encoded_bytes(),
                kind: AttachmentKind::Image(image),
                context: false,
            }]
        })
    }
    #[cfg(not(windows))]
    {
        Err("Image and file paste is currently supported on Windows".into())
    }
}

#[cfg(windows)]
fn clipboard_file_paths() -> Result<Option<Vec<PathBuf>>, String> {
    use std::ptr::null_mut;
    use windows_sys::Win32::{
        System::{DataExchange::{GetClipboardData, OpenClipboard}, Ole::CF_HDROP},
        UI::Shell::DragQueryFileW,
    };
    use std::os::windows::ffi::OsStringExt;

    if unsafe { OpenClipboard(null_mut()) } == 0 {
        return Err("Could not open the clipboard. Try pasting again.".into());
    }
    struct Guard;
    impl Drop for Guard {
        fn drop(&mut self) {
            use windows_sys::Win32::System::DataExchange::CloseClipboard;
            unsafe { CloseClipboard() };
        }
    }
    let _guard = Guard;
    let handle = unsafe { GetClipboardData(u32::from(CF_HDROP)) };
    if handle.is_null() {
        return Ok(None);
    }
    let hdrop = handle;
    let count = unsafe { DragQueryFileW(hdrop, u32::MAX, null_mut(), 0) } as usize;
    if count > MAX_CLIPBOARD_FILES {
        return Err(format!("Select up to {MAX_CLIPBOARD_FILES} files at a time"));
    }
    let mut paths = Vec::with_capacity(count);
    for index in 0..count {
        let length = unsafe { DragQueryFileW(hdrop, index as u32, null_mut(), 0) } as usize;
        if length == 0 || length > 32_768 {
            return Err("A clipboard file path is invalid or too long".into());
        }
        let mut path = vec![0u16; length + 1];
        let copied = unsafe {
            DragQueryFileW(hdrop, index as u32, path.as_mut_ptr(), path.len() as u32)
        } as usize;
        if copied == 0 || copied > length {
            return Err("Could not read a file path from the clipboard".into());
        }
        path.truncate(copied);
        paths.push(PathBuf::from(std::ffi::OsString::from_wide(&path)));
    }
    Ok(Some(paths))
}

#[cfg(windows)]
fn read_file(path: &Path) -> Result<(Attachment, usize), String> {
    let name = safe_file_name(path);
    let file = File::open(path).map_err(|error| format!("Could not read {name}: {error}"))?;
    let mut bytes = Vec::new();
    file.take((MAX_FILE_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|error| format!("Could not read {name}: {error}"))?;
    if bytes.len() > MAX_FILE_BYTES {
        return Err(format!("{name} exceeds the 16 MiB per-file limit"));
    }
    let source_bytes = bytes.len();

    let image_reader = image::ImageReader::new(Cursor::new(bytes.as_slice()))
        .with_guessed_format()
        .ok();
    if let Some(reader) = image_reader.filter(|reader| reader.format().is_some()) {
        let (width, height) = reader
            .into_dimensions()
            .map_err(|error| format!("Could not read image dimensions for {name}: {error}"))?;
        let pixels = (width as usize)
            .checked_mul(height as usize)
            .ok_or_else(|| format!("{name} has unsupported image dimensions"))?;
        if width > MAX_IMAGE_EDGE || height > MAX_IMAGE_EDGE || pixels > MAX_PIXELS {
            return Err(format!("{name} exceeds the safe image dimensions limit"));
        }
        let mut reader = image::ImageReader::new(Cursor::new(bytes.as_slice()))
            .with_guessed_format()
            .map_err(|error| format!("Could not identify image {name}: {error}"))?;
        let mut limits = image::Limits::default();
        limits.max_image_width = Some(MAX_IMAGE_EDGE);
        limits.max_image_height = Some(MAX_IMAGE_EDGE);
        limits.max_alloc = Some(MAX_DECODE_BYTES);
        reader.limits(limits);
        let decoded = reader
            .decode()
            .map_err(|error| format!("Could not decode image {name}: {error}"))?;
        let rgba = decoded.to_rgba8();
        let image = encode_rgba(width as usize, height as usize, rgba.as_raw())
            .map_err(|error| format!("Could not attach image {name}: {error}"))?;
        if image.encoded_bytes() > MAX_IMAGE_DATA_URL_BYTES {
            return Err(format!("Encoded image {name} exceeds the 12 MiB per-image limit"));
        }
        return Ok((
            Attachment {
                name,
                kind: AttachmentKind::Image(image),
                source_bytes,
                context: false,
            },
            source_bytes,
        ));
    }

    if bytes.len() > MAX_TEXT_FILE_BYTES {
        return Err(format!("{name} is not an image and exceeds the 512 KiB text-file limit"));
    }
    if bytes.contains(&0) {
        return Err(format!("{name} is binary; attach an image or a UTF-8 text file"));
    }
    let text = String::from_utf8(bytes)
        .map_err(|_| format!("{name} is not UTF-8 text; attach an image or a text file"))?;
    Ok((
        Attachment {
            name,
            kind: AttachmentKind::Text(text),
            source_bytes,
            context: false,
        },
        source_bytes,
    ))
}

#[cfg(windows)]
fn safe_file_name(path: &Path) -> String {
    let name = path
        .file_name()
        .and_then(|value| value.to_str())
        .unwrap_or("Clipboard file");
    let cleaned: String = name
        .chars()
        .filter(|character| !character.is_control())
        .take(120)
        .collect();
    if cleaned.is_empty() {
        "Clipboard file".into()
    } else {
        cleaned
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn context_text_is_distinct_from_user_text() {
        assert!(!Attachment::text("note.txt", "user text").is_context());
        assert!(Attachment::context_text("context: note", "cached note").is_context());
    }

    #[test]
    fn replacing_context_preserves_user_attachments_and_is_atomic() {
        let user = Attachment::text("note.txt", "user text");
        let old_context = Attachment::context_text("context: old", "old context");
        let new_context = Attachment::context_text("context: new", "new context");
        let mut current = vec![user.clone(), old_context];

        replace_context(&mut current, new_context).unwrap();
        assert_eq!(current.len(), 2);
        assert_eq!(current[0].name, user.name);
        assert!(current[1].is_context());
        assert_eq!(current[1].name, "context: new");

        let mut full = (0..MAX_ATTACHMENTS)
            .map(|index| Attachment::text(format!("file-{index}"), "user text"))
            .collect::<Vec<_>>();
        let before = summary(&full);
        assert!(replace_context(
            &mut full,
            Attachment::context_text("context: rejected", "context")
        )
        .is_err());
        assert_eq!(summary(&full), before);
    }

    #[test]
    fn clear_context_preserves_user_attachments_and_reports_removed_count() {
        let user = Attachment::text("note.txt", "user text");
        let context = Attachment::context_text("context: hardware", "Source: hardware");
        let mut current = vec![user.clone(), context];

        assert_eq!(clear_context(&mut current), 1);
        assert_eq!(current.len(), 1);
        assert_eq!(current[0].name, user.name);
        assert!(!current[0].is_context());

        assert_eq!(clear_context(&mut current), 0);
        assert_eq!(current.len(), 1);
    }

    #[test]
    fn context_preview_contains_only_the_exact_context_payload() {
        let attachments = vec![
            Attachment::text("user.txt", "private user file"),
            Attachment::context_text("context: hardware", "Source: hardware\n\nGPU: RTX 5090"),
        ];
        assert_eq!(
            context_preview(&attachments),
            "Source: hardware\n\nGPU: RTX 5090"
        );
    }

    #[test]
    fn attachment_limits_are_checked_before_mutation() {
        let mut current = vec![Attachment::text("existing", "ok")];
        let before = current.clone();
        let too_many = (0..MAX_ATTACHMENTS)
            .map(|index| Attachment::text(format!("file-{index}"), "ok"))
            .collect::<Vec<_>>();
        assert!(try_extend(&mut current, too_many).is_err());
        assert_eq!(current.len(), before.len());
        assert_eq!(summary(&current), summary(&before));

        let mut text_full = vec![Attachment::text(
            "large",
            "x".repeat(MAX_TOTAL_TEXT_BYTES),
        )];
        let before = summary(&text_full);
        assert!(try_extend(
            &mut text_full,
            vec![Attachment::text("one-more-byte", "x")]
        )
        .is_err());
        assert_eq!(summary(&text_full), before);
    }
}
