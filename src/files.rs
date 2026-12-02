use anyhow::Result;
use std::{fs, path::Path};

// Linux can publish without requiring hard-link support from the filesystem.
pub(crate) fn publish_noclobber(partial: &Path, final_path: &Path) -> Result<()> {
    #[cfg(target_os = "linux")]
    let publication = {
        use std::{ffi::CString, os::unix::ffi::OsStrExt};
        let from = CString::new(partial.as_os_str().as_bytes())?;
        let to = CString::new(final_path.as_os_str().as_bytes())?;
        let result = unsafe {
            // musl does not expose a renameat2 wrapper on every toolchain.
            libc::syscall(
                libc::SYS_renameat2,
                libc::AT_FDCWD,
                from.as_ptr(),
                libc::AT_FDCWD,
                to.as_ptr(),
                libc::RENAME_NOREPLACE,
            )
        };
        if result == 0 {
            Ok(())
        } else {
            Err(std::io::Error::last_os_error())
        }
    };
    #[cfg(not(target_os = "linux"))]
    let publication = fs::hard_link(partial, final_path);

    if let Err(error) = publication {
        if error.kind() != std::io::ErrorKind::AlreadyExists {
            return Err(error.into());
        }
        use std::os::unix::fs::MetadataExt;
        let source = fs::symlink_metadata(partial)?;
        let target = fs::symlink_metadata(final_path)?;
        // A crash between linking and unlinking leaves two names for the same
        // file. Resume only that case; equal contents or a symlink are not proof
        // that the existing destination belongs to this publication.
        if partial == final_path
            || !source.is_file()
            || !target.is_file()
            || source.dev() != target.dev()
            || source.ino() != target.ino()
        {
            return Err(error.into());
        }
        fs::remove_file(partial)?;
        return Ok(());
    }
    #[cfg(not(target_os = "linux"))]
    fs::remove_file(partial)?;
    Ok(())
}
