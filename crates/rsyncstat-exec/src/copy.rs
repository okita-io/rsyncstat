//! What a copy keeps besides the bytes.
//!
//! A streamed copy reports progress and can be stopped partway, but it starts
//! from an empty file. These helpers give back what a plain file copy keeps:
//! instant copy-on-write clones on APFS, and on macOS the Finder tags, ACLs
//! and other extended attributes. Modified time and permissions are set in
//! `stream_copy`.

use std::fmt;
use std::io;
use std::path::Path;

/// The user pressed Stop while this file was being copied.
#[derive(Debug)]
pub(crate) struct StopRequested;

impl fmt::Display for StopRequested {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("stopped")
    }
}

impl std::error::Error for StopRequested {}

pub(crate) fn stop_error() -> io::Error {
    io::Error::new(io::ErrorKind::Interrupted, StopRequested)
}

/// True for the error [`stop_error`] makes. Other `Interrupted` errors are not a stop.
pub(crate) fn is_stop(err: &io::Error) -> bool {
    err.get_ref()
        .is_some_and(|inner| inner.is::<StopRequested>())
}

/// Copy-on-write clone of `from` at `to`. Instant, takes no extra space, and
/// keeps every attribute. Returns false when the volume or platform cannot
/// clone, in which case `to` does not exist and the caller streams the bytes.
#[cfg(target_os = "macos")]
pub(crate) fn try_clone(from: &Path, to: &Path) -> bool {
    match (c_path(from), c_path(to)) {
        (Some(from), Some(to)) => {
            // SAFETY: both pointers are NUL-terminated strings that outlive the call.
            unsafe { libc::clonefile(from.as_ptr(), to.as_ptr(), 0) == 0 }
        }
        _ => false,
    }
}

#[cfg(not(target_os = "macos"))]
pub(crate) fn try_clone(_from: &Path, _to: &Path) -> bool {
    false
}

/// Copy extended attributes (Finder tags, quarantine), ACLs and stat flags from
/// `from` onto `to`. Best effort: a file that cannot take them is still copied.
#[cfg(target_os = "macos")]
pub(crate) fn copy_extended_metadata(from: &Path, to: &Path) {
    if let (Some(from), Some(to)) = (c_path(from), c_path(to)) {
        // SAFETY: both pointers are NUL-terminated strings that outlive the
        // call, and a null state asks copyfile for its own.
        unsafe {
            libc::copyfile(
                from.as_ptr(),
                to.as_ptr(),
                std::ptr::null_mut(),
                libc::COPYFILE_METADATA,
            );
        }
    }
}

#[cfg(not(target_os = "macos"))]
pub(crate) fn copy_extended_metadata(_from: &Path, _to: &Path) {}

#[cfg(target_os = "macos")]
fn c_path(path: &Path) -> Option<std::ffi::CString> {
    use std::os::unix::ffi::OsStrExt;
    std::ffi::CString::new(path.as_os_str().as_bytes()).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::time::{Duration, SystemTime};

    struct Sandbox(std::path::PathBuf);

    impl Sandbox {
        fn new() -> Self {
            static N: AtomicU64 = AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "rsyncstat-copy-{}-{}",
                std::process::id(),
                N.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for Sandbox {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn old_time() -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(1_577_836_800) // 2020-01-01
    }

    fn make_source(sb: &Sandbox) -> std::path::PathBuf {
        let src = sb.0.join("src.bin");
        fs::write(&src, vec![7u8; crate::COPY_BUFFER + 10]).unwrap();
        fs::File::options()
            .write(true)
            .open(&src)
            .unwrap()
            .set_modified(old_time())
            .unwrap();
        src
    }

    fn close(a: SystemTime, b: SystemTime) -> bool {
        let gap = a.duration_since(b).unwrap_or_else(|err| err.duration());
        gap < Duration::from_secs(2)
    }

    #[test]
    fn a_stop_error_is_told_apart_from_other_interrupts() {
        assert!(is_stop(&stop_error()));
        assert!(!is_stop(&io::Error::from(io::ErrorKind::Interrupted)));
        assert!(!is_stop(&io::Error::other("stopped")));
    }

    #[test]
    fn streamed_copy_keeps_modified_time() {
        let sb = Sandbox::new();
        let src = make_source(&sb);
        let dst = sb.0.join("dst.bin");
        let cancel = AtomicBool::new(false);
        crate::stream_copy(&src, &dst, &mut |_| {}, &cancel).unwrap();
        assert!(close(
            fs::metadata(&dst).unwrap().modified().unwrap(),
            old_time()
        ));
    }

    #[cfg(unix)]
    #[test]
    fn streamed_copy_keeps_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let sb = Sandbox::new();
        let src = make_source(&sb);
        fs::set_permissions(&src, fs::Permissions::from_mode(0o640)).unwrap();
        let dst = sb.0.join("dst.bin");
        crate::stream_copy(&src, &dst, &mut |_| {}, &AtomicBool::new(false)).unwrap();
        let mode = fs::metadata(&dst).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o640);
    }

    #[test]
    fn stop_between_buffers_ends_the_copy_with_the_stop_error() {
        let sb = Sandbox::new();
        let src = make_source(&sb);
        let dst = sb.0.join("dst.bin");
        let cancel = AtomicBool::new(false);
        let mut reports = 0;
        let err = crate::stream_copy(
            &src,
            &dst,
            &mut |_| {
                reports += 1;
                cancel.store(true, Ordering::Relaxed);
            },
            &cancel,
        )
        .unwrap_err();
        assert!(is_stop(&err));
        assert_eq!(reports, 1, "no buffer is copied after the stop");
    }

    #[cfg(target_os = "macos")]
    fn set_tag(path: &Path, value: &[u8]) {
        let path = c_path(path).unwrap();
        let name = std::ffi::CString::new("com.rsyncstat.test").unwrap();
        // SAFETY: valid NUL-terminated strings and a buffer of `value.len()` bytes.
        let rc = unsafe {
            libc::setxattr(
                path.as_ptr(),
                name.as_ptr(),
                value.as_ptr().cast(),
                value.len(),
                0,
                0,
            )
        };
        assert_eq!(rc, 0, "setxattr failed");
    }

    #[cfg(target_os = "macos")]
    fn get_tag(path: &Path) -> Option<Vec<u8>> {
        let path = c_path(path).unwrap();
        let name = std::ffi::CString::new("com.rsyncstat.test").unwrap();
        let mut buf = vec![0u8; 64];
        // SAFETY: valid NUL-terminated strings and a writable buffer of `buf.len()` bytes.
        let n = unsafe {
            libc::getxattr(
                path.as_ptr(),
                name.as_ptr(),
                buf.as_mut_ptr().cast(),
                buf.len(),
                0,
                0,
            )
        };
        (n >= 0).then(|| buf[..n as usize].to_vec())
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn streamed_copy_keeps_extended_attributes_on_macos() {
        let sb = Sandbox::new();
        let src = make_source(&sb);
        set_tag(&src, b"red");
        let dst = sb.0.join("dst.bin");
        crate::stream_copy(&src, &dst, &mut |_| {}, &AtomicBool::new(false)).unwrap();
        assert_eq!(get_tag(&dst).as_deref(), Some(&b"red"[..]));
        assert!(close(
            fs::metadata(&dst).unwrap().modified().unwrap(),
            old_time()
        ));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_clone_keeps_bytes_attributes_and_time() {
        let sb = Sandbox::new();
        let src = make_source(&sb);
        set_tag(&src, b"blue");
        let dst = sb.0.join("clone.bin");
        if !try_clone(&src, &dst) {
            // The temp directory is not on APFS. Nothing to check.
            assert!(!dst.exists(), "a failed clone must leave nothing behind");
            return;
        }
        assert_eq!(fs::read(&dst).unwrap(), fs::read(&src).unwrap());
        assert_eq!(get_tag(&dst).as_deref(), Some(&b"blue"[..]));
        assert!(close(
            fs::metadata(&dst).unwrap().modified().unwrap(),
            old_time()
        ));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_clone_never_replaces_an_existing_file() {
        let sb = Sandbox::new();
        let src = make_source(&sb);
        let dst = sb.0.join("exists.bin");
        fs::write(&dst, b"keep me").unwrap();
        assert!(!try_clone(&src, &dst));
        assert_eq!(fs::read(&dst).unwrap(), b"keep me");
    }
}
