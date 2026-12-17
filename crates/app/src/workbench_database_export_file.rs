//! Publish a complete Database Manager export without replacing existing files.

use std::fmt;
use std::fs;
use std::io::{self, BufWriter, Write};
use std::path::Path;

use database::QueryCancellation;

#[derive(Debug)]
pub(super) enum PublishError<E> {
    DestinationExists,
    Cancelled,
    Io(io::Error),
    Producer(E),
}

impl<E: fmt::Display> fmt::Display for PublishError<E> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::DestinationExists => formatter.write_str("The export file already exists. Choose a new filename."),
            Self::Cancelled => formatter.write_str("Export cancelled."),
            Self::Io(error) => error.fmt(formatter),
            Self::Producer(error) => error.fmt(formatter),
        }
    }
}

impl<E: std::error::Error + 'static> std::error::Error for PublishError<E> {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::DestinationExists | Self::Cancelled => None,
            Self::Io(error) => Some(error),
            Self::Producer(error) => Some(error),
        }
    }
}

pub(super) fn publish_export<T, E>(
    destination: &Path,
    cancellation: &QueryCancellation,
    write: impl FnOnce(&mut dyn Write) -> Result<T, E>,
) -> Result<T, PublishError<E>> {
    publish(destination, cancellation, false, write)
}

pub(super) fn publish_private_export<T, E>(
    destination: &Path,
    cancellation: &QueryCancellation,
    write: impl FnOnce(&mut dyn Write) -> Result<T, E>,
) -> Result<T, PublishError<E>> {
    publish(destination, cancellation, true, write)
}

fn publish<T, E>(
    destination: &Path,
    cancellation: &QueryCancellation,
    private: bool,
    write: impl FnOnce(&mut dyn Write) -> Result<T, E>,
) -> Result<T, PublishError<E>> {
    check_cancelled(cancellation)?;
    let name = destination.file_name().ok_or_else(|| PublishError::Io(io::Error::new(io::ErrorKind::InvalidInput, "Choose an export filename.")))?;
    let parent = destination.parent().filter(|path| !path.as_os_str().is_empty()).unwrap_or(Path::new("."));
    let parent = parent.canonicalize().map_err(PublishError::Io)?;
    let destination = parent.join(name);
    match fs::symlink_metadata(&destination) {
        Ok(_) => return Err(PublishError::DestinationExists),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(PublishError::Io(error)),
    }

    // Keep the unpublished file on the destination filesystem. Private exports protect the staging path before writing.
    let mut staging = tempfile::Builder::new();
    staging.prefix(".dataflect-export-");
    if private {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            staging.permissions(fs::Permissions::from_mode(0o700));
        }
    }
    let staging = staging.tempdir_in(parent).map_err(PublishError::Io)?;
    #[cfg(windows)]
    if private {
        crate::fsutil::acl::protect_required(staging.path(), true).map_err(PublishError::Io)?;
    }
    let mut file = tempfile::NamedTempFile::new_in(staging.path()).map_err(PublishError::Io)?;
    #[cfg(unix)]
    if private {
        use std::os::unix::fs::PermissionsExt;
        let staging_mode = fs::symlink_metadata(staging.path()).map_err(PublishError::Io)?.permissions().mode();
        let file_mode = file.as_file().metadata().map_err(PublishError::Io)?.permissions().mode();
        if (staging_mode | file_mode) & 0o077 != 0 {
            return Err(PublishError::Io(io::Error::new(io::ErrorKind::PermissionDenied, "The export destination does not support private files.")));
        }
    }
    #[cfg(windows)]
    if private {
        crate::fsutil::acl::protect_required(file.path(), false).map_err(PublishError::Io)?;
    }
    let receipt = {
        let mut buffer = BufWriter::new(file.as_file_mut());
        let receipt = write(&mut buffer).map_err(PublishError::Producer)?;
        buffer.flush().map_err(PublishError::Io)?;
        receipt
    };
    file.as_file().sync_all().map_err(PublishError::Io)?;
    check_cancelled(cancellation)?;
    file.persist_noclobber(destination).map_err(|failure| {
        if failure.error.kind() == io::ErrorKind::AlreadyExists { PublishError::DestinationExists } else { PublishError::Io(failure.error) }
    })?;
    Ok(receipt)
}

fn check_cancelled<E>(cancellation: &QueryCancellation) -> Result<(), PublishError<E>> {
    if cancellation.is_cancelled() { Err(PublishError::Cancelled) } else { Ok(()) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn publishes_complete_bytes_and_removes_staging() {
        let directory = tempfile::tempdir().unwrap();
        let destination = directory.path().join("result.csv");
        let receipt = publish_export(&destination, &QueryCancellation::default(), |output| {
            output.write_all(b"name\nAda\n").unwrap();
            assert!(!destination.exists());
            Ok::<_, database::Error>(1)
        })
        .unwrap();
        assert_eq!(receipt, 1);
        assert_eq!(fs::read(destination).unwrap(), b"name\nAda\n");
        assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 1);
    }

    #[test]
    fn leaves_existing_destination_and_does_not_start_producer() {
        let directory = tempfile::tempdir().unwrap();
        let destination = directory.path().join("source.sqlite");
        fs::write(&destination, b"existing database").unwrap();
        let result = publish_export::<(), database::Error>(&destination, &QueryCancellation::default(), |_| panic!("must not run"));
        assert!(matches!(result, Err(PublishError::DestinationExists)));
        assert_eq!(fs::read(destination).unwrap(), b"existing database");
        assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 1);
    }

    #[test]
    fn leaves_destination_created_during_export() {
        let directory = tempfile::tempdir().unwrap();
        let destination = directory.path().join("result.jsonl");
        let result = publish_export(&destination, &QueryCancellation::default(), |output| {
            output.write_all(b"staged result").unwrap();
            fs::write(&destination, b"other writer").unwrap();
            Ok::<_, database::Error>(())
        });
        assert!(matches!(result, Err(PublishError::DestinationExists)));
        assert_eq!(fs::read(destination).unwrap(), b"other writer");
        assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 1);
    }

    #[test]
    fn errors_and_cancellation_leave_no_destination_or_staged_files() {
        let directory = tempfile::tempdir().unwrap();
        let destination = directory.path().join("result.csv");
        let cancellation = QueryCancellation::default();
        let result = publish_export(&destination, &cancellation, |output| {
            output.write_all(b"partial export").unwrap();
            Err::<(), _>(database::Error::InvalidQuery)
        });
        assert!(matches!(result, Err(PublishError::Producer(database::Error::InvalidQuery))));
        let result = publish_export(&destination, &cancellation, |output| {
            output.write_all(b"written before cancellation").unwrap();
            cancellation.cancel();
            Ok::<_, database::Error>(())
        });
        assert!(matches!(result, Err(PublishError::Cancelled)));
        assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 0);
    }

    #[cfg(unix)]
    #[test]
    fn rejects_dangling_destination_symlinks() {
        let directory = tempfile::tempdir().unwrap();
        let target = directory.path().join("missing.csv");
        let destination = directory.path().join("result.csv");
        std::os::unix::fs::symlink(&target, &destination).unwrap();
        let result = publish_export::<(), database::Error>(&destination, &QueryCancellation::default(), |_| panic!("must not run"));
        assert!(matches!(result, Err(PublishError::DestinationExists)));
        assert_eq!(fs::read_link(destination).unwrap(), target);
        assert!(!target.exists());
    }
}
