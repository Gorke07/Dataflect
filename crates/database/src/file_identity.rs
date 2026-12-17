use std::fs::{File, Metadata};
use std::io;
use std::path::Path;

/// Identity of a regular SQLite file, independent of its name and ordinary writes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SqliteFileIdentity(FileIdentity);

#[cfg(unix)]
type FileIdentity = (u64, u64, Option<std::time::SystemTime>);
#[cfg(windows)]
type FileIdentity = std::sync::Arc<same_file::Handle>;

impl SqliteFileIdentity {
    /// Read the identity using ordinary read access.
    ///
    /// # Errors
    /// Returns an error when the path does not refer to an accessible regular file.
    pub fn read(path: &Path) -> io::Result<Self> {
        let metadata = std::fs::metadata(path)?;
        require_regular(&metadata)?;
        #[cfg(unix)]
        let identity = unix_identity(&metadata);
        #[cfg(windows)]
        let identity = std::sync::Arc::new(same_file::Handle::from_path(path)?);
        Ok(Self(identity))
    }

    /// Read the identity of the regular file already held open by the caller.
    ///
    /// # Errors
    /// Returns an error if the file is not regular or its identity cannot be read.
    pub fn from_open_file(file: &File) -> io::Result<Self> {
        let metadata = file.metadata()?;
        require_regular(&metadata)?;
        #[cfg(unix)]
        let identity = unix_identity(&metadata);
        #[cfg(windows)]
        let identity = std::sync::Arc::new(same_file::Handle::from_file(file.try_clone()?)?);
        Ok(Self(identity))
    }
}

fn require_regular(metadata: &Metadata) -> io::Result<()> {
    if !metadata.is_file() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "Expected a regular SQLite file."));
    }
    Ok(())
}

#[cfg(unix)]
fn unix_identity(metadata: &Metadata) -> FileIdentity {
    use std::os::unix::fs::MetadataExt as _;
    (metadata.dev(), metadata.ino(), metadata.created().ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renamed_file_keeps_its_identity_and_replacement_does_not() {
        let directory = tempfile::tempdir().unwrap();
        let original = directory.path().join("original.sqlite");
        let renamed = directory.path().join("renamed.sqlite");
        std::fs::write(&original, b"same file").unwrap();
        let identity = SqliteFileIdentity::read(&original).unwrap();
        let opened = File::open(&original).unwrap();
        assert_eq!(SqliteFileIdentity::from_open_file(&opened).unwrap(), identity);
        std::fs::rename(&original, &renamed).unwrap();
        std::fs::write(&original, b"replacement").unwrap();
        assert_eq!(SqliteFileIdentity::read(&renamed).unwrap(), identity);
        assert_eq!(SqliteFileIdentity::from_open_file(&opened).unwrap(), identity);
        assert_ne!(SqliteFileIdentity::read(&original).unwrap(), identity);
    }
}
