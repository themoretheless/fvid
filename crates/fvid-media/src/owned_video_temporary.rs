//! Private staging directory shared by video exports with companion tracks.
use std::{
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
};
type Result<T> = std::result::Result<T, String>;
static SERIAL: AtomicU64 = AtomicU64::new(0);
pub(crate) struct Directory(pub(crate) PathBuf);
impl Directory {
    pub(crate) fn stage_path(&mut self, name: &str) -> PathBuf {
        self.0.join(name)
    }
    pub(crate) fn new(source: &std::path::Path) -> Result<Self> {
        // The source label keeps concurrent exports of different items apart in
        // the shared temporary directory, which also makes their staging
        // directories distinguishable after a cancelled run.
        let label: String = source
            .file_stem()
            .and_then(|stem| stem.to_str())
            .unwrap_or_default()
            .chars()
            .filter(char::is_ascii_alphanumeric)
            .take(24)
            .collect();
        let suffix = if label.is_empty() {
            String::new()
        } else {
            format!("-{label}")
        };
        loop {
            let path = std::env::temp_dir().join(format!(
                "fvid-video-companions-{}-{}{suffix}",
                std::process::id(),
                SERIAL.fetch_add(1, Ordering::Relaxed)
            ));
            #[cfg_attr(not(unix), allow(unused_mut))]
            let mut builder = std::fs::DirBuilder::new();
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                builder.mode(0o700);
            }
            match builder.create(&path) {
                Ok(()) => return Ok(Self(path)),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e.to_string()),
            }
        }
    }
}
impl Drop for Directory {
    fn drop(&mut self) {
        // Remove the whole staging tree: callers may have written files that
        // were never registered with `stage_path`, and a failed single-file
        // removal must not leave the directory behind.
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
