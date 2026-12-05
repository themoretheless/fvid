//! Keep user-requested playback active when its macOS window loses focus.
//! This does not prevent display or system sleep, and calls no media decoder.
#[cfg(target_os = "macos")]
use objc2::{rc::Retained, runtime::ProtocolObject};
#[cfg(target_os = "macos")]
use objc2_foundation::{NSActivityOptions, NSObjectProtocol, NSProcessInfo, NSString};

pub struct PlaybackActivity {
    #[cfg(target_os = "macos")]
    token: Retained<ProtocolObject<dyn NSObjectProtocol>>,
}
impl PlaybackActivity {
    pub fn new() -> Self {
        Self {
            #[cfg(target_os = "macos")]
            token: NSProcessInfo::processInfo().beginActivityWithOptions_reason(
                NSActivityOptions::UserInitiatedAllowingIdleSystemSleep
                    | NSActivityOptions::LatencyCritical,
                &NSString::from_str("Playing video"),
            ),
        }
    }
}
impl Default for PlaybackActivity {
    fn default() -> Self {
        Self::new()
    }
}
impl Drop for PlaybackActivity {
    fn drop(&mut self) {
        #[cfg(target_os = "macos")]
        // SAFETY: this is the unchanged token returned by beginActivity, retained
        // for this guard's lifetime. The non-Clone guard ends it exactly once.
        unsafe {
            NSProcessInfo::processInfo().endActivity(&self.token);
        }
    }
}

/// Mark a playback worker as user-initiated work instead of leaving its
/// scheduling class implicit. Other platforms retain their normal scheduler.
pub fn prioritize_playback_thread() {
    #[cfg(target_os = "macos")]
    {
        unsafe extern "C" {
            fn pthread_set_qos_class_self_np(class: u32, relative_priority: i32) -> i32;
        }
        // SAFETY: the function affects only the calling thread and takes no
        // pointers. 0x19 is QOS_CLASS_USER_INITIATED; zero is a valid relative priority.
        let status = unsafe { pthread_set_qos_class_self_np(0x19, 0) };
        if status != 0 {
            eprintln!("FVid: playback thread QoS request failed ({status})");
        }
    }
}

/// Prepare optional caches below interactive playback scheduling priority.
pub fn background_preparation_thread() {
    #[cfg(target_os = "macos")]
    {
        unsafe extern "C" {
            fn pthread_set_qos_class_self_np(class: u32, relative_priority: i32) -> i32;
        }
        // SAFETY: affects only this thread, no pointers; 0x11 is utility QoS.
        let status = unsafe { pthread_set_qos_class_self_np(0x11, 0) };
        if status != 0 { eprintln!("FVid: preparation thread QoS request failed ({status})"); }
    }
}

/// Query currently available physical memory without spawning external subprocesses.
pub fn available_memory() -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        let info = std::fs::read_to_string("/proc/meminfo").ok()?;
        let line = info
            .lines()
            .find(|line| line.starts_with("MemAvailable:"))?;
        return line
            .split_whitespace()
            .nth(1)?
            .parse::<u64>()
            .ok()?
            .checked_mul(1024);
    }
    #[cfg(target_os = "macos")]
    {
        #[repr(C)]
        #[derive(Default)]
        struct VmStatistics64 {
            free_count: u32,
            active_count: u32,
            inactive_count: u32,
            wire_count: u32,
            zero_fill_count: u64,
            reactivations: u64,
            pageins: u64,
            pageouts: u64,
            faults: u64,
            cow_faults: u64,
            lookups: u64,
            hits: u64,
            purges: u64,
            purgeable_count: u32,
            speculative_count: u32,
            decompressions: u64,
            compressions: u64,
            swapins: u64,
            swapouts: u64,
            compressor_page_count: u32,
            throttled_count: u32,
            external_page_count: u32,
            internal_page_count: u32,
            total_uncompressed_pages_in_compressor: u64,
        }
        const HOST_VM_INFO64: i32 = 4;
        const HOST_VM_INFO64_COUNT: u32 =
            (std::mem::size_of::<VmStatistics64>() / std::mem::size_of::<i32>()) as u32;
        unsafe extern "C" {
            static mach_task_self_: u32;
            fn mach_host_self() -> u32;
            fn mach_port_deallocate(task: u32, name: u32) -> i32;
            fn host_page_size(host: u32, out_page_size: *mut usize) -> i32;
            fn host_statistics64(
                host: u32,
                flavor: i32,
                host_info_out: *mut i32,
                host_info_out_cnt: *mut u32,
            ) -> i32;
        }
        let mut page_size = 0usize;
        let mut stats = VmStatistics64::default();
        let mut count = HOST_VM_INFO64_COUNT;
        // SAFETY: `mach_host_self` returns the Mach port for the current host;
        // `stats` and `page_size` are properly aligned stack locals matching XNU's ABI.
        let ok = unsafe {
            let host = mach_host_self();
            let read = host_page_size(host, &mut page_size) == 0
                && host_statistics64(
                    host,
                    HOST_VM_INFO64,
                    (&raw mut stats).cast::<i32>(),
                    &mut count,
                ) == 0;
            // `mach_host_self` returns a send right and increments its urefs on
            // every call. The player asks for memory often (every cache-block
            // reservation and every two seconds); without this the process hits
            // MACH_PORT_UREFS_MAX after a long session and host-port calls start
            // failing.
            let _ = mach_port_deallocate(mach_task_self_, host);
            read
        };
        if !ok || page_size == 0 {
            return None;
        }
        let pages = u64::from(stats.free_count).checked_add(u64::from(stats.inactive_count))?;
        return pages.checked_mul(page_size as u64);
    }
    #[cfg(target_os = "windows")]
    {
        #[repr(C)]
        struct MemoryStatusEx {
            length: u32,
            memory_load: u32,
            total_phys: u64,
            avail_phys: u64,
            total_page_file: u64,
            avail_page_file: u64,
            total_virtual: u64,
            avail_virtual: u64,
            avail_extended_virtual: u64,
        }
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GlobalMemoryStatusEx(buffer: *mut MemoryStatusEx) -> i32;
        }
        let mut status = MemoryStatusEx {
            length: std::mem::size_of::<MemoryStatusEx>() as u32,
            memory_load: 0,
            total_phys: 0,
            avail_phys: 0,
            total_page_file: 0,
            avail_page_file: 0,
            total_virtual: 0,
            avail_virtual: 0,
            avail_extended_virtual: 0,
        };
        // SAFETY: `status` is initialized with `dwLength = sizeof(MEMORYSTATUSEX)`.
        let ok = unsafe { GlobalMemoryStatusEx(&mut status) };
        return (ok != 0 && status.avail_phys > 0).then_some(status.avail_phys);
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
    None
}

/// Copy `from` into a newly created `to` and remove `from`.
///
/// Used only when the file system cannot express a no-replace rename. The
/// destination name is reserved with `create_new`, so an existing file is never
/// replaced; a partially copied destination is removed on failure. This keeps
/// the no-clobber guarantee but not atomic visibility.
fn copy_noreplace(from: &std::path::Path, to: &std::path::Path) -> std::io::Result<()> {
    let mut source = std::fs::File::open(from)?;
    let mut destination = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(to)?;
    let result = (|| {
        std::io::copy(&mut source, &mut destination)?;
        destination.sync_all()
    })();
    if result.is_err() {
        drop(destination);
        let _ = std::fs::remove_file(to);
        return result;
    }
    drop(destination);
    // The destination is complete; a failing cleanup of the temporary name
    // must not turn publication into an error.
    let _ = std::fs::remove_file(from);
    Ok(())
}

/// Atomically rename `from` to `to`, failing with `AlreadyExists` if `to` already exists.
pub fn rename_noreplace(from: & std::path::Path, to: &std::path::Path) -> std::io::Result<()> {
    #[cfg(target_os = "macos")]
    {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        const RENAME_EXCL: u32 = 0x0000_0004;
        unsafe extern "C" {
            fn renamex_np(from: *const i8, to: *const i8, flags: u32) -> i32;
        }
        let c_from = CString::new(from.as_os_str().as_bytes())
            .map_err(|_| std::io::Error::from(std::io::ErrorKind::InvalidInput))?;
        let c_to = CString::new(to.as_os_str().as_bytes())
            .map_err(|_| std::io::Error::from(std::io::ErrorKind::InvalidInput))?;
        // SAFETY: Both paths are valid NUL-terminated C strings; `RENAME_EXCL`
        // atomically fails with `EEXIST` instead of unlinking an existing target.
        let rc = unsafe { renamex_np(c_from.as_ptr(), c_to.as_ptr(), RENAME_EXCL) };
        if rc == 0 {
            return Ok(());
        }
        let error = std::io::Error::last_os_error();
        return match error.raw_os_error() {
            // EINVAL/ENOTSUP/EXDEV: the file system cannot express RENAME_EXCL.
            Some(22 | 45 | 18) => copy_noreplace(from, to),
            _ => Err(error),
        };
    }
    #[cfg(target_os = "linux")]
    {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        const AT_FDCWD: i32 = -100;
        const RENAME_NOREPLACE: u32 = 1;
        unsafe extern "C" {
            fn renameat2(
                olddirfd: i32,
                oldpath: *const std::ffi::c_char,
                newdirfd: i32,
                newpath: *const std::ffi::c_char,
                flags: u32,
            ) -> i32;
        }
        let c_from = CString::new(from.as_os_str().as_bytes())
            .map_err(|_| std::io::Error::from(std::io::ErrorKind::InvalidInput))?;
        let c_to = CString::new(to.as_os_str().as_bytes())
            .map_err(|_| std::io::Error::from(std::io::ErrorKind::InvalidInput))?;
        // SAFETY: Valid C strings with AT_FDCWD and RENAME_NOREPLACE.
        let rc = unsafe {
            renameat2(
                AT_FDCWD,
                c_from.as_ptr(),
                AT_FDCWD,
                c_to.as_ptr(),
                RENAME_NOREPLACE,
            )
        };
        if rc == 0 {
            return Ok(());
        }
        let error = std::io::Error::last_os_error();
        return match error.raw_os_error() {
            // EINVAL/ENOSYS/ENOTSUP/EXDEV: no no-replace rename on this kernel
            // or file system.
            Some(22 | 38 | 95 | 18) => copy_noreplace(from, to),
            _ => Err(error),
        };
    }
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::ffi::OsStrExt;
        const MOVEFILE_COPY_ALLOWED: u32 = 0x2;
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn MoveFileExW(existing: *const u16, new: *const u16, flags: u32) -> i32;
        }
        if from.as_os_str().as_encoded_bytes().contains(&0)
            || to.as_os_str().as_encoded_bytes().contains(&0)
        {
            return Err(std::io::Error::from(std::io::ErrorKind::InvalidInput));
        }
        let w_from: Vec<u16> = from.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
        let w_to: Vec<u16> = to.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
        // SAFETY: Valid NUL-terminated UTF-16 paths; omitting MOVEFILE_REPLACE_EXISTING
        // guarantees an atomic failure when `to` already exists.
        let ok = unsafe { MoveFileExW(w_from.as_ptr(), w_to.as_ptr(), MOVEFILE_COPY_ALLOWED) };
        if ok != 0 {
            return Ok(());
        }
        let error = std::io::Error::last_os_error();
        return match error.raw_os_error() {
            // ERROR_INVALID_FUNCTION/ERROR_NOT_SUPPORTED: the target file
            // system has no atomic move; copy into a reserved name instead.
            Some(1 | 50) => copy_noreplace(from, to),
            _ => Err(error),
        };
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        if to.symlink_metadata().is_ok() {
            return Err(std::io::Error::from(std::io::ErrorKind::AlreadyExists));
        }
        std::fs::rename(from, to)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn available_memory_returns_positive_bytes_without_subprocess() {
        let avail = available_memory().expect("available memory query succeeds");
        assert!(avail > 0);
    }
    #[test]
    fn copy_fallback_refuses_existing_target_and_removes_source_on_success() {
        let dir = std::env::temp_dir().join(format!("fvid-platform-copy-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("src");
        let dst = dir.join("dst");
        std::fs::write(&src, b"new").unwrap();
        copy_noreplace(&src, &dst).unwrap();
        assert!(!src.exists());
        assert_eq!(std::fs::read(&dst).unwrap(), b"new");
        std::fs::write(&src, b"again").unwrap();
        assert!(copy_noreplace(&src, &dst).is_err());
        assert_eq!(std::fs::read(&dst).unwrap(), b"new");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rename_noreplace_refuses_existing_target() {
        let dir = std::env::temp_dir().join(format!("fvid-platform-rename-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("src");
        let dst = dir.join("dst");
        std::fs::write(&src, b"new").unwrap();
        std::fs::write(&dst, b"old").unwrap();
        let err = rename_noreplace(&src, &dst).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read(&dst).unwrap(), b"old");
        std::fs::remove_file(&dst).unwrap();
        rename_noreplace(&src, &dst).unwrap();
        assert_eq!(std::fs::read(&dst).unwrap(), b"new");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
