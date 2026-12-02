use std::{fs, io, os::unix::fs::MetadataExt, path::Path};
use uuid::Uuid;

#[cfg(any(target_os = "linux", target_os = "macos"))]
const MARKER: &std::ffi::CStr = c"user.radio-cli.download-id";

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Ownership {
    Missing,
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
    if meta.is_file()
        && let Some((identity, token)) = recorded.and_then(|s| s.rsplit_once(':'))
        && let Ok(token) = Uuid::parse_str(token)
        && identity == format!("{}:{}", meta.dev(), meta.ino())
        && has_marker(path, token)?
    {
        return Ok(Ownership::Verified);
    }
    Ok(Ownership::Unverified)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn has_marker(path: &Path, token: Uuid) -> io::Result<bool> {
    use rustix::{fs::lgetxattr, io::Errno};
    #[cfg(target_os = "linux")]
    const ABSENT: Errno = Errno::NODATA;
    #[cfg(target_os = "macos")]
    const ABSENT: Errno = Errno::NOATTR;

    let mut value = [0; 16];
    match lgetxattr(path, MARKER, &mut value[..]) {
        Ok(n) => Ok(&value[..n] == token.as_bytes()),
        Err(ABSENT | Errno::NOTSUP | Errno::NOENT | Errno::RANGE) => Ok(false),
        Err(error) => Err(error.into()),
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn has_marker(_: &Path, _: Uuid) -> io::Result<bool> {
    Ok(false)
}
