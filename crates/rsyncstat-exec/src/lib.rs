//! Run a sync plan: copy files from source to target.
//!
//! Copies files that are missing on the target. When the target file already
//! exists, the contents are hashed: a match is skipped, and a different hash
//! is recorded and left in place. Nothing is overwritten or deleted.

mod copy;

use rsyncstat_plan::SyncPlan;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

const COPY_ATTEMPTS: u32 = 3;
/// Appended to the destination file name while bytes are copied, then removed on rename.
pub const COPY_TEMP_SUFFIX: &str = ".rsyncstat-tmp";
/// How often a running copy reports byte progress. The start and end of a file always report.
const PROGRESS_EVERY: Duration = Duration::from_millis(50);
/// Read size for a streamed copy. Each full buffer can emit progress.
const COPY_BUFFER: usize = 256 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CopyFailure {
    pub rel: String,
    pub direction: &'static str,
    pub attempts: u32,
    pub message: String,
}

/// A destination file whose contents differ. It was not replaced.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Mismatch {
    pub rel: String,
    pub direction: &'static str,
}

#[derive(Clone, Debug, Default)]
pub struct SyncReport {
    pub copied: u64,
    pub bytes: u64,
    /// Copies that failed once and then succeeded.
    pub recovered: u64,
    /// Destination already had the same bytes.
    pub skipped: u64,
    /// Destination existed with different bytes and was left alone.
    pub mismatched: Vec<Mismatch>,
    pub errors: Vec<CopyFailure>,
    /// The user stopped the run. Files not started yet were left in place.
    pub stopped: bool,
}

enum Placed {
    Copied { bytes: u64, recovered: bool },
    Skipped,
    Mismatch,
}

/// Byte progress for the file currently being placed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TransferProgress {
    /// 1-based index of this file in the plan.
    pub file_index: u64,
    /// Files in this plan.
    pub file_count: u64,
    pub rel: String,
    /// Bytes written for this file on the current attempt.
    pub file_done: u64,
    /// Source length, or the planned size when the source cannot be measured.
    pub file_total: u64,
    /// Copied, skipped, or left in place because the hash differed.
    pub file_settled: bool,
    /// Successful copy bytes in this plan, plus [`Self::file_done`] while a copy is in flight.
    pub bytes_written: u64,
    /// Planned bytes of finished files, plus this file's share of its planned size.
    pub plan_done: u64,
    /// Planned bytes in this plan.
    pub plan_total: u64,
}

impl TransferProgress {
    fn at(&self, file_done: u64, file_settled: bool, bytes_written: u64, plan_done: u64) -> Self {
        Self {
            file_done,
            file_settled,
            bytes_written,
            plan_done,
            ..self.clone()
        }
    }
}

#[derive(Debug)]
pub enum SyncEvent {
    Progress(TransferProgress),
    /// One recovery-log line: a failed attempt, a retry, or a recovered copy.
    Log(String),
    Finished(SyncReport),
}

struct RetryCopy {
    failure: CopyFailure,
    file_index: u64,
    planned: u64,
}

struct ProgressOut<'a, F> {
    callback: &'a mut F,
    last: Instant,
}

impl<F: FnMut(&TransferProgress)> ProgressOut<'_, F> {
    fn emit(&mut self, snap: &TransferProgress, force: bool) {
        let now = Instant::now();
        if force || now.saturating_duration_since(self.last) >= PROGRESS_EVERY {
            self.last = now;
            (self.callback)(snap);
        }
    }
}

struct FileJob<'a> {
    file_index: u64,
    file_count: u64,
    plan_total: u64,
    op: &'a rsyncstat_plan::CopyOp,
    from_root: &'a Path,
    to_root: &'a Path,
    direction: &'static str,
}

struct RunState<'a> {
    report: &'a mut SyncReport,
    bytes_written: &'a mut u64,
    plan_accounted: &'a mut u64,
}

pub fn execute(
    root_a: &Path,
    root_b: &Path,
    plan: &SyncPlan,
    cancel: &AtomicBool,
    mut progress: impl FnMut(&TransferProgress),
    mut log: impl FnMut(String),
) -> SyncReport {
    let file_count = plan.copy_count() as u64;
    let plan_total = plan.copy_bytes();
    let mut report = SyncReport::default();
    let mut failed: Vec<RetryCopy> = Vec::new();
    let mut bytes_written = 0u64;
    let mut plan_accounted = 0u64;
    let mut out = ProgressOut {
        callback: &mut progress,
        last: Instant::now(),
    };
    for (index, (op, from_root, to_root, direction)) in plan
        .a_to_b
        .iter()
        .map(|op| (op, root_a, root_b, "A→B"))
        .chain(plan.b_to_a.iter().map(|op| (op, root_b, root_a, "B→A")))
        .enumerate()
    {
        if cancel.load(Ordering::Relaxed) {
            report.stopped = true;
            break;
        }
        let file_index = u64::try_from(index).map_or(u64::MAX, |index| index.saturating_add(1));
        let job = FileJob {
            file_index,
            file_count,
            plan_total,
            op,
            from_root,
            to_root,
            direction,
        };
        let outcome = {
            let mut state = RunState {
                report: &mut report,
                bytes_written: &mut bytes_written,
                plan_accounted: &mut plan_accounted,
            };
            run_file(&mut out, &mut state, &job, false, cancel, &mut log)
        };
        match outcome {
            Ok(()) => {}
            Err(failure) => {
                // A stop between retries is not a failed copy.
                if failure.message == "stopped" {
                    report.stopped = true;
                    break;
                }
                failed.push(RetryCopy {
                    failure,
                    file_index,
                    planned: op.bytes,
                });
            }
        }
    }
    if cancel.load(Ordering::Relaxed) {
        report.stopped = true;
    }
    if !failed.is_empty() && !report.stopped {
        log(format!(
            "recovery: retrying {} failed {}",
            failed.len(),
            if failed.len() == 1 { "copy" } else { "copies" }
        ));
        for item in failed {
            if cancel.load(Ordering::Relaxed) {
                report.stopped = true;
                report.errors.push(item.failure);
                continue;
            }
            let (from_root, to_root) = if item.failure.direction == "A→B" {
                (root_a, root_b)
            } else {
                (root_b, root_a)
            };
            let op = rsyncstat_plan::CopyOp {
                rel: item.failure.rel.clone(),
                bytes: item.planned,
            };
            let job = FileJob {
                file_index: item.file_index,
                file_count,
                plan_total,
                op: &op,
                from_root,
                to_root,
                direction: item.failure.direction,
            };
            let outcome = {
                let mut state = RunState {
                    report: &mut report,
                    bytes_written: &mut bytes_written,
                    plan_accounted: &mut plan_accounted,
                };
                run_file(&mut out, &mut state, &job, true, cancel, &mut log)
            };
            if let Err(err) = outcome {
                if err.message == "stopped" {
                    report.stopped = true;
                } else {
                    report.errors.push(err);
                }
            }
        }
    } else {
        report.errors = failed.into_iter().map(|item| item.failure).collect();
    }
    report
}

/// Copy one planned file, reporting byte progress. A later pass counts as recovered.
fn run_file<F: FnMut(&TransferProgress)>(
    out: &mut ProgressOut<'_, F>,
    state: &mut RunState<'_>,
    job: &FileJob<'_>,
    retry_pass: bool,
    cancel: &AtomicBool,
    log: &mut impl FnMut(String),
) -> Result<(), CopyFailure> {
    let file_total = source_len(job.from_root, &job.op.rel).unwrap_or(job.op.bytes);
    let base = TransferProgress {
        file_index: job.file_index,
        file_count: job.file_count,
        rel: job.op.rel.clone(),
        file_done: 0,
        file_total,
        file_settled: false,
        bytes_written: *state.bytes_written,
        plan_done: *state.plan_accounted,
        plan_total: job.plan_total,
    };
    out.emit(&base, true);
    let committed = *state.bytes_written;
    let accounted = *state.plan_accounted;
    let planned = job.op.bytes;
    let placed = copy_with_retry(
        job.from_root,
        job.to_root,
        &job.op.rel,
        job.direction,
        cancel,
        log,
        &mut |copied| {
            let plan_done = accounted.saturating_add(portion(planned, copied, file_total));
            out.emit(
                &base.at(copied, false, committed + copied, plan_done),
                copied == 0,
            );
        },
    )?;
    match &placed {
        Placed::Copied { bytes, recovered } => {
            *state.bytes_written += bytes;
            state.report.copied += 1;
            state.report.bytes += bytes;
            if *recovered || retry_pass {
                state.report.recovered += 1;
            }
        }
        Placed::Skipped => state.report.skipped += 1,
        Placed::Mismatch => state.report.mismatched.push(Mismatch {
            rel: job.op.rel.clone(),
            direction: job.direction,
        }),
    }
    *state.plan_accounted = state.plan_accounted.saturating_add(job.op.bytes);
    out.emit(
        &base.at(
            file_total,
            true,
            *state.bytes_written,
            *state.plan_accounted,
        ),
        true,
    );
    Ok(())
}

/// Run [`execute`] on a background thread and stream [`SyncEvent`]s.
///
/// When `mismatch_list` is set, the list of files that already existed with
/// different bytes is written there (or the file is removed when the list is
/// empty).
pub fn spawn_sync(
    root_a: PathBuf,
    root_b: PathBuf,
    plan: SyncPlan,
    cancel: Arc<AtomicBool>,
    mismatch_list: Option<PathBuf>,
    tx: crossbeam_channel::Sender<SyncEvent>,
) {
    std::thread::spawn(move || {
        let tx_log = tx.clone();
        let mut announced = false;
        let mut logged = 0usize;
        let report = execute(
            &root_a,
            &root_b,
            &plan,
            &cancel,
            |snap| {
                let _ = tx.send(SyncEvent::Progress(snap.clone()));
            },
            |line| {
                const MAX_LOG_LINES: usize = 200;
                if !announced {
                    announced = true;
                    if let Some(path) = rsyncstat_scan::recovery_log_path() {
                        let header = format!("recovery log {}", path.display());
                        write_recovery(&header, &tx_log);
                    }
                }
                if logged < MAX_LOG_LINES {
                    write_recovery(&line, &tx_log);
                    logged += 1;
                } else if logged == MAX_LOG_LINES {
                    write_recovery(
                        "recovery: further copy retries omitted from the log",
                        &tx_log,
                    );
                    logged += 1;
                }
            },
        );
        if let Some(path) = persist_mismatches(mismatch_list.as_deref(), &report.mismatched) {
            write_recovery(&format!("mismatch list {}", path.display()), &tx_log);
        }
        let _ = tx.send(SyncEvent::Finished(report));
    });
}

fn write_recovery(line: &str, tx: &crossbeam_channel::Sender<SyncEvent>) {
    eprintln!("rsyncstat: {line}");
    let _ = rsyncstat_scan::append_recovery_log(line);
    let _ = tx.send(SyncEvent::Log(line.to_string()));
}

fn copy_with_retry(
    from_root: &Path,
    to_root: &Path,
    rel: &str,
    direction: &'static str,
    cancel: &AtomicBool,
    log: &mut impl FnMut(String),
    on_bytes: &mut dyn FnMut(u64),
) -> Result<Placed, CopyFailure> {
    let mut attempt = 0u32;
    loop {
        if attempt > 0 && cancel.load(Ordering::Relaxed) {
            return Err(CopyFailure {
                rel: rel.to_string(),
                direction,
                attempts: attempt,
                message: "stopped".to_string(),
            });
        }
        attempt += 1;
        if attempt > 1 {
            on_bytes(0);
        }
        match place_file(from_root, to_root, rel, on_bytes, cancel) {
            Ok(Placed::Copied { bytes, .. }) => {
                if attempt > 1 {
                    log(format!(
                        "recovered {direction} {rel} after {attempt} attempts"
                    ));
                }
                return Ok(Placed::Copied {
                    bytes,
                    recovered: attempt > 1,
                });
            }
            Ok(Placed::Skipped) => {
                log(format!(
                    "skip {direction} {rel}: hash matches, left in place"
                ));
                return Ok(Placed::Skipped);
            }
            Ok(Placed::Mismatch) => {
                log(format!(
                    "mismatch {direction} {rel}: hash differs, not overwritten"
                ));
                return Ok(Placed::Mismatch);
            }
            // A stop is not a failed attempt: nothing to log, nothing to retry.
            Err(err) if copy::is_stop(&err) => {
                return Err(CopyFailure {
                    rel: rel.to_string(),
                    direction,
                    attempts: attempt,
                    message: "stopped".to_string(),
                });
            }
            Err(err) => {
                log(format!(
                    "attempt {attempt}/{COPY_ATTEMPTS} {direction} {rel}: {err}"
                ));
                match retry_wait(attempt, &err) {
                    Some(_) if cancel.load(Ordering::Relaxed) => {
                        return Err(CopyFailure {
                            rel: rel.to_string(),
                            direction,
                            attempts: attempt,
                            message: err.to_string(),
                        });
                    }
                    Some(wait) if !wait.is_zero() => thread::sleep(wait),
                    Some(_) => {}
                    None => {
                        return Err(CopyFailure {
                            rel: rel.to_string(),
                            direction,
                            attempts: attempt,
                            message: err.to_string(),
                        });
                    }
                }
            }
        }
    }
}

/// `Some` means try again after waiting. `None` means keep the failure.
fn retry_wait(attempt: u32, err: &io::Error) -> Option<Duration> {
    if attempt >= COPY_ATTEMPTS || err.kind() == io::ErrorKind::InvalidInput {
        return None;
    }
    let transient = matches!(
        err.kind(),
        io::ErrorKind::Interrupted
            | io::ErrorKind::WouldBlock
            | io::ErrorKind::TimedOut
            | io::ErrorKind::UnexpectedEof
    ) || matches!(err.raw_os_error(), Some(11 | 16 | 26 | 35 | 60));
    if transient {
        Some(Duration::from_millis(50 * u64::from(attempt)))
    } else if attempt == 1 {
        // One immediate retry for races (file locked, dest just created).
        Some(Duration::ZERO)
    } else {
        None
    }
}

/// Copy `rel` when the destination is absent. An existing file is hashed and
/// either skipped or reported. It is never replaced.
fn place_file(
    from_root: &Path,
    to_root: &Path,
    rel: &str,
    on_bytes: &mut dyn FnMut(u64),
    cancel: &AtomicBool,
) -> io::Result<Placed> {
    let rel_path = safe_rel(rel).ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidInput, "refusing unsafe relative path")
    })?;
    let from = from_root.join(&rel_path);
    let to = to_root.join(&rel_path);
    if to.is_file() {
        return classify_existing(&from, &to);
    }
    let parent = to
        .parent()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "destination has no parent"))?;
    refuse_symlinked_parents(to_root, &rel_path)?;
    fs::create_dir_all(parent)?;
    let mut tmp_name = to
        .file_name()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "destination has no file name"))?
        .to_os_string();
    tmp_name.push(COPY_TEMP_SUFFIX);
    let tmp = to.with_file_name(tmp_name);
    // A leftover temp from an earlier attempt makes macOS clonefile return
    // "file exists" instead of replacing it.
    let _ = fs::remove_file(&tmp);
    // An APFS clone is instant and keeps every attribute. Anything else is
    // streamed, so progress shows and Stop can end a large file early.
    let copied = if copy::try_clone(&from, &tmp) {
        fs::metadata(&tmp)
            .map(|meta| meta.len())
            .inspect(|len| on_bytes(*len))
    } else {
        stream_copy(&from, &tmp, on_bytes, cancel)
    };
    let bytes = match copied {
        Ok(bytes) => bytes,
        Err(err) => {
            let _ = fs::remove_file(&tmp);
            return Err(err);
        }
    };
    // The destination showed up while the bytes were copying. Keep it and compare.
    if to.is_file() {
        let _ = fs::remove_file(&tmp);
        return classify_existing(&from, &to);
    }
    if let Err(err) = fs::rename(&tmp, &to) {
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }
    Ok(Placed::Copied {
        bytes,
        recovered: false,
    })
}

/// A symlinked directory on the target would carry the write outside `to_root`.
/// Refuse it rather than follow the link.
fn refuse_symlinked_parents(to_root: &Path, rel_path: &Path) -> io::Result<()> {
    let mut current = to_root.to_path_buf();
    let depth = rel_path.components().count().saturating_sub(1);
    for part in rel_path.components().take(depth) {
        current.push(part);
        match fs::symlink_metadata(&current) {
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "refusing to write through a symlinked directory",
                ));
            }
            Ok(_) => {}
            // Not created yet, so nothing below it can be a link either.
            Err(err) if err.kind() == io::ErrorKind::NotFound => break,
            Err(err) => return Err(err),
        }
    }
    Ok(())
}

fn classify_existing(from: &Path, to: &Path) -> io::Result<Placed> {
    if same_content(from, to)? {
        Ok(Placed::Skipped)
    } else {
        Ok(Placed::Mismatch)
    }
}

/// Equal lengths still get a content hash. Different lengths cannot match.
fn same_content(from: &Path, to: &Path) -> io::Result<bool> {
    if fs::metadata(from)?.len() != fs::metadata(to)?.len() {
        return Ok(false);
    }
    Ok(content_hash(from)? == content_hash(to)?)
}

fn content_hash(path: &Path) -> io::Result<blake3::Hash> {
    let file = File::open(path)?;
    let mut hasher = blake3::Hasher::new();
    hasher.update_reader(file)?;
    Ok(hasher.finalize())
}

/// Where the last sync wrote files that existed and did not match.
pub fn mismatch_list_path() -> Option<PathBuf> {
    let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"))?;
    Some(
        PathBuf::from(home)
            .join(".rsyncstat")
            .join("mismatched-files.txt"),
    )
}

fn persist_mismatches(path: Option<&Path>, items: &[Mismatch]) -> Option<PathBuf> {
    let path = path?;
    if items.is_empty() {
        if path.exists() {
            let _ = fs::remove_file(path);
        }
        return None;
    }
    write_mismatch_list(path, items).ok()?;
    Some(path.to_path_buf())
}

fn write_mismatch_list(path: &Path, items: &[Mismatch]) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }
    let mut body = String::from(
        "# Files that already existed with a different hash. They were not overwritten.\n",
    );
    for item in items {
        body.push_str(item.direction);
        body.push(' ');
        body.push_str(&item.rel);
        body.push('\n');
    }
    fs::write(path, body)
}

/// Copy `from` onto `tmp`, reporting the running byte count. Returns the
/// [`copy::stop_error`] between buffers once `cancel` is set. The caller
/// removes `tmp` on error. Keeps the modified time and permissions, and on
/// macOS the extended attributes, as a plain file copy does.
fn stream_copy(
    from: &Path,
    tmp: &Path,
    on_bytes: &mut dyn FnMut(u64),
    cancel: &AtomicBool,
) -> io::Result<u64> {
    let mut reader = File::open(from)?;
    let mut writer = File::create(tmp)?;
    let mut buf = vec![0u8; COPY_BUFFER];
    let mut copied = 0u64;
    loop {
        if cancel.load(Ordering::Relaxed) {
            return Err(copy::stop_error());
        }
        let n = match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        };
        writer.write_all(&buf[..n])?;
        copied += u64::try_from(n).unwrap_or(u64::MAX);
        on_bytes(copied);
    }
    let source = fs::metadata(from).ok();
    // Set the time through the open handle: a read-only source would make a
    // reopen for writing fail once the permissions are copied.
    if let Some(modified) = source.as_ref().and_then(|meta| meta.modified().ok()) {
        let _ = writer.set_modified(modified);
    }
    // Drop the handle before the caller renames. Windows refuses a rename while it is open.
    drop(writer);
    copy::copy_extended_metadata(from, tmp);
    if let Some(meta) = source {
        let _ = fs::set_permissions(tmp, meta.permissions());
    }
    Ok(copied)
}

/// Share of `planned` bytes represented by `done` of `total` source bytes.
fn portion(planned: u64, done: u64, total: u64) -> u64 {
    if planned == 0 || total == 0 || done == 0 {
        return 0;
    }
    let done = u128::from(done.min(total));
    ((u128::from(planned) * done) / u128::from(total)) as u64
}

fn source_len(root: &Path, rel: &str) -> Option<u64> {
    let rel_path = safe_rel(rel)?;
    let meta = fs::metadata(root.join(rel_path)).ok()?;
    meta.is_file().then_some(meta.len())
}

fn safe_rel(rel: &str) -> Option<PathBuf> {
    if rel.is_empty() {
        return None;
    }
    let mut out = PathBuf::new();
    for part in rel.split('/') {
        if part.is_empty() || part == "." || part == ".." {
            return None;
        }
        out.push(part);
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rsyncstat_plan::CopyOp;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn execute_copies_missing_file_and_refuses_parent_segments() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("rsyncstat-sync-{nanos}"));
        let a = root.join("a");
        let b = root.join("b");
        fs::create_dir_all(a.join("sub")).unwrap();
        fs::create_dir_all(&b).unwrap();
        fs::write(a.join("sub/hello.txt"), b"hello").unwrap();
        let plan = SyncPlan {
            a_to_b: vec![
                CopyOp {
                    rel: "sub/hello.txt".into(),
                    bytes: 5,
                },
                CopyOp {
                    rel: "../escape.txt".into(),
                    bytes: 1,
                },
            ],
            ..SyncPlan::default()
        };
        let mut lines = Vec::new();
        let report = execute(
            &a,
            &b,
            &plan,
            &AtomicBool::new(false),
            |_| {},
            |line| lines.push(line),
        );
        assert_eq!(report.copied, 1);
        assert_eq!(fs::read(b.join("sub/hello.txt")).unwrap(), b"hello");
        assert_eq!(report.errors.len(), 1);
        assert_eq!(report.errors[0].rel, "../escape.txt");
        assert!(lines
            .iter()
            .any(|line| line.contains("unsafe relative path")));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn missing_file_is_retried_and_logged_for_another_pass() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("rsyncstat-retry-{nanos}"));
        let a = root.join("a");
        let b = root.join("b");
        fs::create_dir_all(&a).unwrap();
        fs::create_dir_all(&b).unwrap();
        let plan = SyncPlan {
            a_to_b: vec![CopyOp {
                rel: "missing.txt".into(),
                bytes: 1,
            }],
            ..SyncPlan::default()
        };
        let mut lines = Vec::new();
        let report = execute(
            &a,
            &b,
            &plan,
            &AtomicBool::new(false),
            |_| {},
            |line| lines.push(line),
        );
        let _ = fs::remove_dir_all(&root);
        assert_eq!(report.copied, 0);
        assert_eq!(report.errors.len(), 1);
        assert_eq!(report.errors[0].rel, "missing.txt");
        assert_eq!(report.errors[0].direction, "A→B");
        assert!(report.errors[0].attempts >= 2);
        assert!(lines
            .iter()
            .any(|line| line.starts_with("recovery: retrying")));
        assert!(lines.iter().filter(|line| line.contains("attempt")).count() >= 2);
    }

    #[test]
    fn stop_leaves_files_that_have_not_started() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("rsyncstat-stop-{nanos}"));
        let a = root.join("a");
        let b = root.join("b");
        fs::create_dir_all(&a).unwrap();
        fs::create_dir_all(&b).unwrap();
        fs::write(a.join("one.txt"), b"one").unwrap();
        fs::write(a.join("two.txt"), b"two").unwrap();
        fs::write(a.join("three.txt"), b"three").unwrap();
        let plan = SyncPlan {
            a_to_b: vec![
                CopyOp {
                    rel: "one.txt".into(),
                    bytes: 3,
                },
                CopyOp {
                    rel: "two.txt".into(),
                    bytes: 3,
                },
                CopyOp {
                    rel: "three.txt".into(),
                    bytes: 3,
                },
            ],
            ..SyncPlan::default()
        };
        let cancel = AtomicBool::new(false);
        let report = execute(
            &a,
            &b,
            &plan,
            &cancel,
            |progress| {
                // Cancel once the second file is underway. The file in
                // flight then ends differently per platform: on APFS the
                // copy is an instant clone that finishes before the next
                // cancel check (copied == 2), elsewhere it is ended between
                // buffers (copied == 1). Either way the third file must
                // never start — that is what this test names.
                if progress.file_index >= 2 {
                    cancel.store(true, Ordering::Relaxed);
                }
            },
            |_| {},
        );
        assert!(report.stopped);
        assert!(
            (1..=2).contains(&report.copied),
            "unexpected copied count: {}",
            report.copied
        );
        assert_eq!(fs::read(b.join("one.txt")).unwrap(), b"one");
        assert!(!b.join("three.txt").exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn transient_errors_wait_and_other_errors_retry_once() {
        let busy = io::Error::from_raw_os_error(16);
        assert_eq!(retry_wait(1, &busy), Some(Duration::from_millis(50)));
        assert_eq!(retry_wait(2, &busy), Some(Duration::from_millis(100)));
        assert_eq!(retry_wait(3, &busy), None);

        let missing = io::Error::new(io::ErrorKind::NotFound, "gone");
        assert_eq!(retry_wait(1, &missing), Some(Duration::ZERO));
        assert_eq!(retry_wait(2, &missing), None);

        let refused = io::Error::new(io::ErrorKind::InvalidInput, "no");
        assert_eq!(retry_wait(1, &refused), None);
    }

    #[test]
    fn existing_file_with_the_same_hash_is_skipped() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("rsyncstat-same-{nanos}"));
        let a = root.join("a");
        let b = root.join("b");
        fs::create_dir_all(&a).unwrap();
        fs::create_dir_all(&b).unwrap();
        fs::write(a.join("chapter.json"), b"{\"act\":2}").unwrap();
        fs::write(b.join("chapter.json"), b"{\"act\":2}").unwrap();
        let plan = SyncPlan {
            a_to_b: vec![CopyOp {
                rel: "chapter.json".into(),
                bytes: 9,
            }],
            ..SyncPlan::default()
        };
        let mut lines = Vec::new();
        let report = execute(
            &a,
            &b,
            &plan,
            &AtomicBool::new(false),
            |_| {},
            |line| lines.push(line),
        );
        assert_eq!(report.copied, 0);
        assert_eq!(report.skipped, 1);
        assert!(report.mismatched.is_empty());
        assert!(report.errors.is_empty());
        assert_eq!(fs::read(b.join("chapter.json")).unwrap(), b"{\"act\":2}");
        assert!(lines.iter().any(|line| line.contains("hash matches")));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn existing_file_with_a_different_hash_is_listed_and_kept() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("rsyncstat-diff-{nanos}"));
        let a = root.join("a");
        let b = root.join("b");
        fs::create_dir_all(&a).unwrap();
        fs::create_dir_all(&b).unwrap();
        fs::write(a.join("chapter.json"), b"source-a").unwrap();
        fs::write(b.join("chapter.json"), b"source-b").unwrap();
        let list = root.join("mismatched-files.txt");
        let plan = SyncPlan {
            a_to_b: vec![CopyOp {
                rel: "chapter.json".into(),
                bytes: 8,
            }],
            ..SyncPlan::default()
        };
        let report = execute(&a, &b, &plan, &AtomicBool::new(false), |_| {}, |_| {});
        assert_eq!(report.copied, 0);
        assert_eq!(report.skipped, 0);
        assert_eq!(report.mismatched.len(), 1);
        assert_eq!(report.mismatched[0].rel, "chapter.json");
        assert_eq!(report.mismatched[0].direction, "A→B");
        assert_eq!(fs::read(b.join("chapter.json")).unwrap(), b"source-b");
        write_mismatch_list(&list, &report.mismatched).unwrap();
        let saved = fs::read_to_string(&list).unwrap();
        assert!(saved.contains("A→B chapter.json"));
        assert!(!saved.contains("destination"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn portion_scales_planned_bytes_and_caps_at_the_file() {
        assert_eq!(portion(0, 10, 10), 0);
        assert_eq!(portion(100, 0, 50), 0);
        assert_eq!(portion(100, 50, 0), 0);
        assert_eq!(portion(100, 50, 100), 50);
        assert_eq!(portion(100, 100, 100), 100);
        assert_eq!(portion(100, 250, 100), 100);
        assert_eq!(portion(10, 1, 3), 3);
    }

    #[test]
    fn stream_copy_reports_each_buffer_and_keeps_the_bytes() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("rsyncstat-stream-{nanos}"));
        fs::create_dir_all(&root).unwrap();
        let src = root.join("src.bin");
        let dst = root.join("dst.bin");
        let mut body = vec![0u8; COPY_BUFFER + 32];
        for (i, byte) in body.iter_mut().enumerate() {
            *byte = u8::try_from(i % 251).unwrap_or(0);
        }
        fs::write(&src, &body).unwrap();
        let mut marks = Vec::new();
        let copied =
            stream_copy(&src, &dst, &mut |n| marks.push(n), &AtomicBool::new(false)).unwrap();
        assert_eq!(copied, body.len() as u64);
        assert!(
            marks.len() >= 2,
            "expected a report per buffer, got {marks:?}"
        );
        assert_eq!(*marks.last().unwrap(), copied);
        assert!(marks.windows(2).all(|pair| pair[1] > pair[0]));
        assert_eq!(fs::read(&dst).unwrap(), body);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn identical_file_settles_without_counting_written_bytes() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("rsyncstat-skip-bytes-{nanos}"));
        let a = root.join("a");
        let b = root.join("b");
        fs::create_dir_all(&a).unwrap();
        fs::create_dir_all(&b).unwrap();
        fs::write(a.join("chapter.json"), b"{\"act\":2}").unwrap();
        fs::write(b.join("chapter.json"), b"{\"act\":2}").unwrap();
        let plan = SyncPlan {
            a_to_b: vec![CopyOp {
                rel: "chapter.json".into(),
                bytes: 9,
            }],
            ..SyncPlan::default()
        };
        let mut settled = None;
        let report = execute(
            &a,
            &b,
            &plan,
            &AtomicBool::new(false),
            |progress| {
                if progress.file_settled {
                    settled = Some(progress.clone());
                }
            },
            |_| {},
        );
        let settled = settled.expect("file settles");
        assert_eq!(report.skipped, 1);
        assert_eq!(report.bytes, 0);
        assert_eq!(settled.bytes_written, 0);
        assert_eq!(settled.plan_done, 9);
        assert_eq!(settled.plan_total, 9);
        assert_eq!(settled.file_total, 9);
        assert!(settled.file_settled);
        let _ = fs::remove_dir_all(&root);
    }
}
