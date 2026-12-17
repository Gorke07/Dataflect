//! Reading a certificate or key file for a database connection: a regular file only, never blocking on a pipe, never past its size limit.

use super::*;

pub(super) fn read_ca(path: &Path) -> std::io::Result<String> {
    let certificate = read_pem_file(path, MAX_CA_BYTES)?;
    if !profiles::certificate_bundle(&certificate) {
        return Err(std::io::Error::other("invalid certificate file"));
    }
    Ok(certificate)
}

pub(super) fn read_pem_file(path: &Path, limit: u64) -> std::io::Result<String> {
    if !std::fs::metadata(path)?.is_file() {
        return Err(std::io::Error::other("invalid certificate file type"));
    }
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK);
    }
    let file = options.open(path)?;
    if !file.metadata()?.is_file() {
        return Err(std::io::Error::other("invalid certificate file type"));
    }
    let mut bytes = Vec::new();
    if file.take(limit + 1).read_to_end(&mut bytes)? as u64 > limit {
        return Err(std::io::Error::other("PEM file exceeds its size limit"));
    }
    String::from_utf8(bytes).map_err(std::io::Error::other)
}
