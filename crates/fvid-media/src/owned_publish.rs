//! Shared no-clobber publication for media outputs.
use std::io;
use std::path::Path;

/// Publish `temporary` as `destination` without replacing an existing file.
///
/// A same-directory hard link is atomic and cheap. File systems without hard
/// links (FAT/exFAT, many SMB shares) fall through to `rename_noreplace`; when
/// even the no-replace rename flag is unsupported, the platform helper copies
/// into a newly created destination and removes the temporary. The copy keeps
/// the no-clobber guarantee but not atomic visibility.
pub(crate) fn publish_file(temporary: &Path, destination: &Path) -> io::Result<()> {
    match std::fs::hard_link(temporary, destination) {
        Ok(()) => {
            let _ = std::fs::remove_file(temporary);
            Ok(())
        }
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Err(error),
        Err(hard_link_error) => fvid_platform::rename_noreplace(temporary, destination).map_err(
            |rename_error| {
                io::Error::new(
                    rename_error.kind(),
                    format!("publish failed (hard_link: {hard_link_error}; rename: {rename_error})"),
                )
            },
        ),
    }
}
