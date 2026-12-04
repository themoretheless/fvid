//! Atomic-ish output publication: prefer hard link, fall back to rename.
use std::fs;
use std::io;
use std::path::Path;

/// Publish `temporary` as `destination` without clobbering an existing file.
///
/// Prefers `hard_link` then unlinks the temporary name. When hard links are
/// unavailable (cross-volume paths, FAT, some network filesystems), falls back
/// to `rename`. Rename still respects a prior no-clobber check but is not the
/// same atomic visibility guarantee as a same-volume hard-link publish.
///
/// On success the temporary path no longer names the payload (removed or renamed).
pub fn publish_file(temporary: &Path, destination: &Path) -> io::Result<()> {
    match fs::hard_link(temporary, destination) {
        Ok(()) => {
            let _ = fs::remove_file(temporary);
            Ok(())
        }
        // The destination appeared after the caller's no-clobber check (a
        // concurrent job or another process). Never replace it.
        Err(hard_link_err) if hard_link_err.kind() == io::ErrorKind::AlreadyExists => {
            Err(hard_link_err)
        }
        Err(hard_link_err) => {
            fvid_platform::rename_noreplace(temporary, destination).map_err(|rename_err| {
                let kind = if rename_err.kind() == io::ErrorKind::AlreadyExists {
                    io::ErrorKind::AlreadyExists
                } else {
                    rename_err.kind()
                };
                io::Error::new(
                    kind,
                    format!("publish failed (hard_link: {hard_link_err}; rename: {rename_err})"),
                )
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::publish_file;
    use std::fs;
    use std::io;

    fn scratch(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("fvid-publish-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn publishes_to_a_free_destination() {
        let dir = scratch("free");
        let (temporary, destination) = (dir.join("t"), dir.join("d"));
        fs::write(&temporary, b"new").unwrap();
        publish_file(&temporary, &destination).unwrap();
        assert_eq!(fs::read(&destination).unwrap(), b"new");
        assert!(!temporary.exists());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn refuses_to_replace_an_existing_destination() {
        let dir = scratch("taken");
        let (temporary, destination) = (dir.join("t"), dir.join("d"));
        fs::write(&temporary, b"new").unwrap();
        fs::write(&destination, b"old").unwrap();
        let error = publish_file(&temporary, &destination).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read(&destination).unwrap(), b"old");
        assert!(temporary.exists(), "the caller still owns the temporary");
        fs::remove_dir_all(dir).unwrap();
    }
}
