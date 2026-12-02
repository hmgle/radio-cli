use std::{fs, io, os::unix::fs::MetadataExt, path::Path};
use uuid::Uuid;

#[cfg(any(target_os = "linux", target_os = "macos"))]
const MARKER: &std::ffi::CStr = c"user.radio-cli.download-id";

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Ownership {
    Missing,
    // A pre-marker record can be reused for reads if its media still matches.
    Legacy,
    Unverified,
    Verified,
}

pub(super) fn stamp(file: &fs::File) -> io::Result<String> {
    let meta = file.metadata()?;
    let identity = format!("{}:{}", meta.dev(), meta.ino());
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        use rustix::fs::{XattrFlags, fsetxattr};
        let marker = Uuid::new_v4();
        match fsetxattr(file, MARKER, marker.as_bytes(), XattrFlags::empty()) {
            Ok(()) => {
                file.sync_all()?;
                return Ok(format!("{identity}:{marker}"));
            }
            Err(rustix::io::Errno::NOTSUP) => (),
            #[cfg(target_os = "macos")]
            Err(rustix::io::Errno::OPNOTSUPP) => (),
            Err(error) => return Err(error.into()),
        }
    }
    // A filesystem without user attributes still supports downloads. Keep the
    // legacy identity for read-only reuse; it cannot authorize deletion.
    Ok(identity)
}

pub(super) fn inspect(path: &Path, recorded: Option<&str>) -> io::Result<Ownership> {
    let meta = match fs::symlink_metadata(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Ownership::Missing),
        result => result?,
    };
    if !meta.is_file() {
        return Ok(Ownership::Unverified);
    }
    let identity = format!("{}:{}", meta.dev(), meta.ino());
    if recorded.is_none() || recorded == Some(&identity) {
        return Ok(Ownership::Legacy);
    }
    if let Some((expected, token)) = recorded.and_then(marked_identity)
        && expected == identity
        && has_marker(path, token)?
    {
        return Ok(Ownership::Verified);
    }
    Ok(Ownership::Unverified)
}

pub(super) fn marked_identity(recorded: &str) -> Option<(&str, Uuid)> {
    let (identity, token) = recorded.rsplit_once(':')?;
    Some((identity, Uuid::parse_str(token).ok()?))
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn has_marker(path: &Path, token: Uuid) -> io::Result<bool> {
    marker_matches(token, |value| rustix::fs::lgetxattr(path, MARKER, value))
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) fn marked_file(file: &fs::File, identity: &str, token: Uuid) -> io::Result<bool> {
    let meta = file.metadata()?;
    Ok(meta.is_file()
        && identity == format!("{}:{}", meta.dev(), meta.ino())
        && marker_matches(token, |value| rustix::fs::fgetxattr(file, MARKER, value))?)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn marker_matches(
    token: Uuid,
    read: impl FnOnce(&mut [u8]) -> rustix::io::Result<usize>,
) -> io::Result<bool> {
    use rustix::io::Errno;
    #[cfg(target_os = "linux")]
    const ABSENT: Errno = Errno::NODATA;
    #[cfg(target_os = "macos")]
    const ABSENT: Errno = Errno::NOATTR;

    let mut value = [0; 16];
    match read(&mut value) {
        Ok(n) => Ok(&value[..n] == token.as_bytes()),
        Err(ABSENT | Errno::NOTSUP | Errno::NOENT | Errno::RANGE | Errno::ACCESS) => Ok(false),
        #[cfg(target_os = "macos")]
        Err(Errno::OPNOTSUPP) => Ok(false),
        Err(error) => Err(error.into()),
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn has_marker(_: &Path, _: Uuid) -> io::Result<bool> {
    Ok(false)
}
