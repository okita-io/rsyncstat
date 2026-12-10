//! A synced file keeps its modified time, permissions and (on macOS) tags,
//! and Stop never leaves half a file behind.
//!
//! On APFS a copy is an instant clone, which is not interruptible and keeps
//! everything. Elsewhere bytes are streamed. These tests hold on both paths.

use rsyncstat_exec::{execute, COPY_TEMP_SUFFIX};
use rsyncstat_plan::{CopyOp, SyncPlan};
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

struct Sandbox(PathBuf);

impl Sandbox {
    fn new(label: &str) -> Self {
        static N: AtomicU64 = AtomicU64::new(0);
        let root = std::env::temp_dir().join(format!(
            "rsyncstat-fidelity-{label}-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("A")).unwrap();
        fs::create_dir_all(root.join("B")).unwrap();
        Self(root)
    }

    fn a(&self) -> PathBuf {
        self.0.join("A")
    }

    fn b(&self) -> PathBuf {
        self.0.join("B")
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn long_ago() -> SystemTime {
    SystemTime::UNIX_EPOCH + Duration::from_secs(1_577_836_800) // 2020-01-01
}

fn write_old(root: &Path, rel: &str, len: usize) -> u64 {
    let path = root.join(rel);
    fs::write(&path, vec![9u8; len]).unwrap();
    File::options()
        .write(true)
        .open(&path)
        .unwrap()
        .set_modified(long_ago())
        .unwrap();
    len as u64
}

fn plan_for(rel: &str, bytes: u64) -> SyncPlan {
    SyncPlan {
        a_to_b: vec![CopyOp {
            rel: rel.to_string(),
            bytes,
        }],
        ..SyncPlan::default()
    }
}

fn modified(path: &Path) -> SystemTime {
    fs::metadata(path).unwrap().modified().unwrap()
}

fn within_two_seconds(a: SystemTime, b: SystemTime) -> bool {
    a.duration_since(b).unwrap_or_else(|err| err.duration()) < Duration::from_secs(2)
}

fn leftovers(root: &Path) -> Vec<String> {
    fs::read_dir(root)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| name.ends_with(COPY_TEMP_SUFFIX))
        .collect()
}

#[test]
fn a_synced_file_keeps_its_modified_time() {
    let sb = Sandbox::new("mtime");
    let bytes = write_old(&sb.a(), "photo.raw", 700_000);
    let report = execute(
        &sb.a(),
        &sb.b(),
        &plan_for("photo.raw", bytes),
        &AtomicBool::new(false),
        |_| {},
        |_| {},
    );
    assert_eq!(report.copied, 1);
    assert!(
        within_two_seconds(modified(&sb.b().join("photo.raw")), long_ago()),
        "the copy was stamped with the time of the sync"
    );
}

#[cfg(unix)]
#[test]
fn a_read_only_file_keeps_its_time_and_its_permissions() {
    use std::os::unix::fs::PermissionsExt;
    let sb = Sandbox::new("readonly");
    let bytes = write_old(&sb.a(), "locked.txt", 4_000);
    fs::set_permissions(sb.a().join("locked.txt"), fs::Permissions::from_mode(0o444)).unwrap();
    let report = execute(
        &sb.a(),
        &sb.b(),
        &plan_for("locked.txt", bytes),
        &AtomicBool::new(false),
        |_| {},
        |_| {},
    );
    assert_eq!(report.copied, 1, "errors: {:?}", report.errors);
    let copy = sb.b().join("locked.txt");
    assert!(within_two_seconds(modified(&copy), long_ago()));
    assert_eq!(
        fs::metadata(&copy).unwrap().permissions().mode() & 0o777,
        0o444
    );
}

#[cfg(target_os = "macos")]
#[test]
fn finder_tags_survive_a_sync_on_macos() {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let sb = Sandbox::new("tags");
    let bytes = write_old(&sb.a(), "tagged.txt", 50_000);
    let name = CString::new("com.apple.metadata:_kMDItemUserTags").unwrap();
    let value = b"Red";
    let src = CString::new(sb.a().join("tagged.txt").as_os_str().as_bytes()).unwrap();
    // SAFETY: valid NUL-terminated strings and a buffer of `value.len()` bytes.
    let rc = unsafe {
        libc::setxattr(
            src.as_ptr(),
            name.as_ptr(),
            value.as_ptr().cast(),
            value.len(),
            0,
            0,
        )
    };
    assert_eq!(rc, 0, "could not tag the source file");

    let report = execute(
        &sb.a(),
        &sb.b(),
        &plan_for("tagged.txt", bytes),
        &AtomicBool::new(false),
        |_| {},
        |_| {},
    );
    assert_eq!(report.copied, 1);

    let dst = CString::new(sb.b().join("tagged.txt").as_os_str().as_bytes()).unwrap();
    let mut buf = [0u8; 16];
    // SAFETY: valid NUL-terminated strings and a writable buffer of `buf.len()` bytes.
    let n = unsafe {
        libc::getxattr(
            dst.as_ptr(),
            name.as_ptr(),
            buf.as_mut_ptr().cast(),
            buf.len(),
            0,
            0,
        )
    };
    assert_eq!(n, value.len() as isize, "the Finder tag was lost");
    assert_eq!(&buf[..value.len()], value);
}

#[test]
fn stop_during_a_big_file_never_leaves_half_a_file() {
    let sb = Sandbox::new("stop");
    // Big enough that the streamed copy outlives several PROGRESS_EVERY (50ms)
    // throttle windows even on a fast runner: the first mid-file progress emit
    // lands the cancel, and the next between-buffer check ends the copy. A
    // 4 MiB file finished inside one window on the CI runners, so the cancel
    // never fired there and this test only ever passed on macOS.
    let bytes = write_old(&sb.a(), "big.bin", 256 * 1024 * 1024);
    let cancel = AtomicBool::new(false);
    let report = execute(
        &sb.a(),
        &sb.b(),
        &plan_for("big.bin", bytes),
        &cancel,
        |progress| {
            // Stop as soon as bytes have started to move.
            if progress.file_done > 0 && !progress.file_settled {
                cancel.store(true, Ordering::Relaxed);
            }
        },
        |_| {},
    );
    let dest = sb.b().join("big.bin");
    assert!(leftovers(&sb.b()).is_empty(), "a temp file was left behind");
    if report.copied == 1 {
        // An APFS clone finishes before Stop can land. It must be whole.
        assert_eq!(
            fs::read(&dest).unwrap(),
            fs::read(sb.a().join("big.bin")).unwrap()
        );
    } else {
        assert!(report.stopped);
        assert_eq!(report.copied, 0);
        assert!(report.errors.is_empty(), "a stop is not a failure");
        assert!(!dest.exists(), "half a file was left at the destination");
    }
    #[cfg(not(target_os = "macos"))]
    assert!(report.stopped, "streamed copies must stop between buffers");

    // Running it again finishes the job.
    let rest = execute(
        &sb.a(),
        &sb.b(),
        &plan_for("big.bin", bytes),
        &AtomicBool::new(false),
        |_| {},
        |_| {},
    );
    assert!(rest.copied + rest.skipped == 1);
    assert_eq!(fs::read(&dest).unwrap().len() as u64, bytes);
}
