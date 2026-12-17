//! Capture a regular local import file as immutable UTF-8 before preview.

use std::fs::OpenOptions;
use std::io::Read;
use std::path::Path;
use std::sync::Arc;

use crate::i18n::t;
use database::{ExportFormat, QueryCancellation};

const MAX_FILE_BYTES: u64 = 16 * 1024 * 1024;

pub(super) struct CapturedFile {
    pub(super) name: Arc<str>,
    pub(super) format: ExportFormat,
    pub(super) contents: Arc<str>,
}

impl CapturedFile {
    pub(super) fn capture(path: &Path, cancellation: &QueryCancellation) -> Result<Self, CaptureError> {
        if cancellation.is_cancelled() {
            return Err(CaptureError::Cancelled);
        }
        let name = path.file_name().and_then(|name| name.to_str()).ok_or(CaptureError::InvalidFile)?;
        let ext = path.extension().and_then(|name| name.to_str()).ok_or(CaptureError::UnsupportedFormat)?;
        let format = if ext.eq_ignore_ascii_case("csv") {
            ExportFormat::Csv
        } else if ext.eq_ignore_ascii_case("jsonl") {
            ExportFormat::JsonLines
        } else {
            return Err(CaptureError::UnsupportedFormat);
        };
        let metadata = path.symlink_metadata().map_err(|_| CaptureError::Unavailable)?;
        check_file_metadata(&metadata)?;

        let mut options = OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            // Refuse a final symlink or blocked FIFO even if the path changed
            // between the first metadata check and opening the descriptor.
            options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
            options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
        }
        let file = options.open(path).map_err(|_| CaptureError::Unavailable)?;
        let opened = file.metadata().map_err(|_| CaptureError::Unavailable)?;
        check_file_metadata(&opened)?;
        let mut bytes = Vec::with_capacity(opened.len() as usize);
        file.take(MAX_FILE_BYTES + 1).read_to_end(&mut bytes).map_err(|_| CaptureError::Unavailable)?;
        if cancellation.is_cancelled() {
            return Err(CaptureError::Cancelled);
        }
        if bytes.len() as u64 > MAX_FILE_BYTES {
            return Err(CaptureError::TooLarge);
        }
        let text = std::str::from_utf8(&bytes).map_err(|_| CaptureError::InvalidEncoding)?;
        if text.is_empty() {
            return Err(CaptureError::InvalidFile);
        }
        let contents = Arc::from(text);
        if cancellation.is_cancelled() {
            return Err(CaptureError::Cancelled);
        }
        Ok(Self { name: name.into(), format, contents })
    }
}

fn check_file_metadata(metadata: &std::fs::Metadata) -> Result<(), CaptureError> {
    if !metadata.is_file() {
        return Err(CaptureError::InvalidFile);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(CaptureError::InvalidFile);
        }
    }
    if metadata.len() > MAX_FILE_BYTES {
        return Err(CaptureError::TooLarge);
    }
    Ok(())
}

#[derive(Debug, Eq, PartialEq)]
pub(super) enum CaptureError {
    Cancelled,
    UnsupportedFormat,
    InvalidFile,
    InvalidEncoding,
    TooLarge,
    Unavailable,
}

impl std::fmt::Display for CaptureError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Cancelled => "Import file selection cancelled.",
            Self::UnsupportedFormat => "Choose a CSV or JSON Lines file.",
            Self::InvalidFile => "Choose a nonempty regular local file.",
            Self::InvalidEncoding => "The import file must contain UTF-8 text.",
            Self::TooLarge => "The import file exceeds 16 MiB.",
            Self::Unavailable => "The import file could not be read.",
        })
    }
}

impl std::error::Error for CaptureError {}

impl CaptureError {
    pub(super) fn label(&self) -> &'static str {
        match self {
            Self::Cancelled => t("Database operation cancelled."),
            Self::UnsupportedFormat => t("Choose a CSV or JSON Lines file."),
            Self::InvalidFile => t("Choose a regular import file."),
            Self::InvalidEncoding => t("The import file must contain valid UTF-8."),
            Self::TooLarge => t("The import file exceeds 16 MiB."),
            Self::Unavailable => t("Could not read the import file. Check that it is still available."),
        }
    }
}
