//! Profiling harness: scan timings, memory footprint and cancellation latency.

use crate::scan::{ScanPhase, ScanSession};
use serde_json::json;
use std::path::Path;
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct MemorySample {
    pub peak_working_set_bytes: u64,
    #[allow(dead_code)] // Part of the sample API; read by callers and tests.
    pub working_set_bytes: u64,
    pub private_bytes: u64,
    pub peak_private_bytes: u64,
}

/// Current/peak memory of this process (`GetProcessMemoryInfo`). A failing
/// query yields zeros instead of panicking.
pub(crate) fn current_memory() -> MemorySample {
    use windows_sys::Win32::System::ProcessStatus::{
        GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS,
    };
    use windows_sys::Win32::System::Threading::GetCurrentProcess;

    let mut counters = PROCESS_MEMORY_COUNTERS {
        cb: std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32,
        ..Default::default()
    };
    // SAFETY: `counters` is a valid, size-tagged PROCESS_MEMORY_COUNTERS and
    // GetCurrentProcess returns a pseudo-handle that needs no closing.
    let ok = unsafe { GetProcessMemoryInfo(GetCurrentProcess(), &mut counters, counters.cb) };
    if ok == 0 {
        return MemorySample::default();
    }
    MemorySample {
        peak_working_set_bytes: counters.PeakWorkingSetSize as u64,
        working_set_bytes: counters.WorkingSetSize as u64,
        private_bytes: counters.PagefileUsage as u64,
        peak_private_bytes: counters.PeakPagefileUsage as u64,
    }
}

pub(crate) struct ProfileReport {
    pub root: String,
    pub repeats: usize,
    pub workers: usize,
    pub files: u64,
    pub directories: u64,
    pub known_bytes: u128,
    pub scan_ms: Vec<f64>,
    pub median_ms: f64,
    pub min_ms: f64,
    pub max_ms: f64,
    pub statuses: Vec<String>,
    pub all_complete: bool,
    pub peak_working_set_bytes: u64,
    pub private_bytes: u64,
    pub peak_private_bytes: u64,
    /// Median apply/accept time per repeat.
    pub apply_ms: f64,
    /// Median incremental and terminal finalize time per repeat.
    pub finalize_ms: f64,
    /// Terminal plus incremental finalize count of the last repeat.
    pub finalize_count: u64,
    /// Median time after the last batch up to terminal acceptance.
    pub drain_ms: f64,
    /// Median worker join time after terminal acceptance.
    pub join_ms: f64,
    /// Change batches applied in the last repeat.
    pub batches: u64,
}

/// Runs `repeats` full scans of `root` (workers clamped to 1..=64), each via
/// `ScanSession::start` + `wait()`. The time is measured from the start of the
/// scan to the return of `wait()` in milliseconds.
pub(crate) fn run_profile(
    root: &Path,
    repeats: usize,
    workers: usize,
    logger: Option<&crate::ram::Logger>,
) -> ProfileReport {
    let workers = workers.clamp(1, 64);
    let mut scan_ms = Vec::with_capacity(repeats);
    let mut statuses = Vec::with_capacity(repeats);
    let mut files = 0_u64;
    let mut directories = 0_u64;
    let mut known_bytes = 0_u128;
    let mut apply_ms = Vec::with_capacity(repeats);
    let mut finalize_ms = Vec::with_capacity(repeats);
    let mut drain_ms = Vec::with_capacity(repeats);
    let mut join_ms = Vec::with_capacity(repeats);
    let mut finalize_count = 0_u64;
    let mut batches = 0_u64;
    let mut memory = MemorySample::default();
    for _ in 0..repeats {
        let started = Instant::now();
        let session = ScanSession::start(root.to_path_buf(), workers);
        if let Some(log) = logger {
            log.attach(&mut session.data().write().unwrap_or_else(|e| e.into_inner()));
        }
        session.wait();
        let elapsed_ms = started.elapsed().as_secs_f64() * 1_000.0;
        // Sample while the session still owns the finished tree, so the
        // numbers describe the live scan rather than the post-drop heap.
        let live = current_memory();
        let shared = session.data();
        let data = shared.read().unwrap_or_else(|error| error.into_inner());
        statuses.push(status_label(data.phase).to_owned());
        files = data.files;
        directories = data.directories;
        known_bytes = data.known_bytes;
        apply_ms.push(data.apply_ms);
        finalize_ms.push(data.finalize_ms);
        drain_ms.push(data.drain_ms);
        join_ms.push(data.join_ms);
        finalize_count = data.finalize_count;
        batches = data.batches;
        scan_ms.push(elapsed_ms);
        memory.peak_working_set_bytes = memory
            .peak_working_set_bytes
            .max(live.peak_working_set_bytes);
        memory.peak_private_bytes = memory.peak_private_bytes.max(live.peak_private_bytes);
        memory.private_bytes = memory.private_bytes.max(live.private_bytes);
    }
    let median_ms = median(&scan_ms);
    let min_ms = scan_ms.iter().copied().reduce(f64::min).unwrap_or(0.0);
    let max_ms = scan_ms.iter().copied().reduce(f64::max).unwrap_or(0.0);
    let all_complete = statuses.iter().all(|status| status == "complete");
    if repeats == 0 {
        memory = current_memory();
    }
    ProfileReport {
        root: root.to_string_lossy().into_owned(),
        repeats,
        workers,
        files,
        directories,
        known_bytes,
        scan_ms,
        median_ms,
        min_ms,
        max_ms,
        statuses,
        all_complete,
        peak_working_set_bytes: memory.peak_working_set_bytes,
        private_bytes: memory.private_bytes,
        peak_private_bytes: memory.peak_private_bytes,
        apply_ms: median(&apply_ms),
        finalize_ms: median(&finalize_ms),
        finalize_count,
        drain_ms: median(&drain_ms),
        join_ms: median(&join_ms),
        batches,
    }
}

pub(crate) fn profile_to_json(report: &ProfileReport) -> String {
    json!({
        "root": report.root,
        "repeats": report.repeats,
        "workers": report.workers,
        "files": report.files,
        "directories": report.directories,
        "known_bytes": report.known_bytes,
        "scan_ms": report.scan_ms,
        "median_ms": report.median_ms,
        "min_ms": report.min_ms,
        "max_ms": report.max_ms,
        "statuses": report.statuses,
        "all_complete": report.all_complete,
        "peak_working_set_bytes": report.peak_working_set_bytes,
        "private_bytes": report.private_bytes,
        "peak_private_bytes": report.peak_private_bytes,
        "apply_ms": report.apply_ms,
        "finalize_ms": report.finalize_ms,
        "finalize_count": report.finalize_count,
        "drain_ms": report.drain_ms,
        "join_ms": report.join_ms,
        "batches": report.batches,
    })
    .to_string()
}

pub(crate) struct CancelReport {
    pub root: String,
    pub workers: usize,
    pub threshold_entries: u64,
    pub entries_before_cancel: u64,
    pub cancel_to_cancelling_ms: f64,
    pub cancel_to_terminal_ms: f64,
    pub cancel_to_worker_done_ms: f64,
    pub terminal_status: String,
    pub files_after: u64,
    pub known_bytes_after: u128,
}

/// Starts a scan, polls every 1 ms until `files + directories >= threshold_entries`,
/// calls `cancel()` and measures the cancellation latencies. If the scan ends
/// before the threshold, the actual state is reported without panicking.
/// `threshold_entries == 0` cancels immediately after the start.
pub(crate) fn run_cancel_profile(
    root: &Path,
    workers: usize,
    threshold_entries: u64,
) -> CancelReport {
    let workers = workers.clamp(1, 64);
    let root_text = root.to_string_lossy().into_owned();
    let session = ScanSession::start(root.to_path_buf(), workers);
    let shared = session.data();

    let (reached, entries_before_cancel) = loop {
        let data = shared.read().unwrap_or_else(|error| error.into_inner());
        let entries = data.files.saturating_add(data.directories);
        if data.phase.is_terminal() {
            break (false, entries);
        }
        if entries >= threshold_entries {
            break (true, entries);
        }
        drop(data);
        std::thread::sleep(Duration::from_millis(1));
    };

    if !reached {
        session.wait();
        let data = shared.read().unwrap_or_else(|error| error.into_inner());
        return CancelReport {
            root: root_text,
            workers,
            threshold_entries,
            entries_before_cancel,
            cancel_to_cancelling_ms: 0.0,
            cancel_to_terminal_ms: 0.0,
            cancel_to_worker_done_ms: 0.0,
            terminal_status: status_label(data.phase).to_owned(),
            files_after: data.files,
            known_bytes_after: data.known_bytes,
        };
    }

    let started = Instant::now();
    session.cancel();
    let elapsed_ms = || started.elapsed().as_secs_f64() * 1_000.0;
    let phase_after_cancel = shared
        .read()
        .unwrap_or_else(|error| error.into_inner())
        .phase;
    let mut cancel_to_terminal_ms = None;
    let cancel_to_cancelling_ms = if phase_after_cancel == ScanPhase::Cancelling {
        elapsed_ms()
    } else if phase_after_cancel.is_terminal() {
        let now = elapsed_ms();
        cancel_to_terminal_ms = Some(now);
        now
    } else {
        elapsed_ms()
    };
    while cancel_to_terminal_ms.is_none() {
        let phase = shared
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .phase;
        if phase.is_terminal() {
            cancel_to_terminal_ms = Some(elapsed_ms());
            break;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    let cancel_to_terminal_ms = cancel_to_terminal_ms.unwrap_or_else(elapsed_ms);
    session.wait();
    let cancel_to_worker_done_ms = elapsed_ms();
    let data = shared.read().unwrap_or_else(|error| error.into_inner());
    CancelReport {
        root: root_text,
        workers,
        threshold_entries,
        entries_before_cancel,
        cancel_to_cancelling_ms,
        cancel_to_terminal_ms,
        cancel_to_worker_done_ms,
        terminal_status: status_label(data.phase).to_owned(),
        files_after: data.files,
        known_bytes_after: data.known_bytes,
    }
}

pub(crate) fn cancel_to_json(report: &CancelReport) -> String {
    json!({
        "root": report.root,
        "workers": report.workers,
        "threshold_entries": report.threshold_entries,
        "entries_before_cancel": report.entries_before_cancel,
        "cancel_to_cancelling_ms": report.cancel_to_cancelling_ms,
        "cancel_to_terminal_ms": report.cancel_to_terminal_ms,
        "cancel_to_worker_done_ms": report.cancel_to_worker_done_ms,
        "terminal_status": report.terminal_status,
        "files_after": report.files_after,
        "known_bytes_after": report.known_bytes_after,
    })
    .to_string()
}

pub(crate) fn status_label(phase: ScanPhase) -> &'static str {
    match phase {
        ScanPhase::Complete => "complete",
        ScanPhase::Partial => "partial",
        ScanPhase::Canceled => "canceled",
        ScanPhase::RootFailed => "failed",
        ScanPhase::Scanning | ScanPhase::Cancelling => "incomplete",
    }
}

fn median(values: &[f64]) -> f64 {
    let mut sorted = values.to_vec();
    sorted.sort_by(|left, right| left.total_cmp(right));
    match sorted.len() {
        0 => 0.0,
        length if length % 2 == 1 => sorted[length / 2],
        length => (sorted[length / 2 - 1] + sorted[length / 2]) / 2.0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixture::{self, ScaleFixture, ScaleSpec};
    use serde_json::Value;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

    struct TempBase {
        path: PathBuf,
    }

    impl TempBase {
        fn new() -> Self {
            let id = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
            let path =
                std::env::temp_dir().join(format!("diskacre-profile-{}-{id}", std::process::id()));
            let _ = fixture::remove_scale(&path);
            Self { path }
        }

        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TempBase {
        fn drop(&mut self) {
            let _ = fixture::remove_scale(&self.path);
        }
    }

    fn scale(temp: &TempBase, entries: u64) -> ScaleFixture {
        fixture::create_scale(temp.path(), &ScaleSpec { seed: 3, entries }).unwrap()
    }

    #[test]
    fn profile_reports_timings_and_counts() {
        let temp = TempBase::new();
        let fixture = scale(&temp, 2000);
        let report = run_profile(&fixture.root, 2, 2, None);
        assert_eq!(report.repeats, 2);
        assert_eq!(report.workers, 2);
        assert_eq!(report.scan_ms.len(), 2);
        assert!(report.scan_ms.iter().all(|ms| *ms > 0.0));
        assert!(report.min_ms <= report.median_ms);
        assert!(report.median_ms <= report.max_ms);
        assert!(report.all_complete);
        assert_eq!(report.statuses, vec!["complete", "complete"]);
        assert_eq!(report.files, fixture.files);
        assert_eq!(report.known_bytes, u128::from(fixture.known_bytes));
        assert_eq!(report.directories, fixture.directories);
        assert!(report.peak_working_set_bytes > 0);
        assert!(report.private_bytes > 0);
        assert!(report.peak_private_bytes >= report.private_bytes);
        assert!(report.apply_ms >= 0.0 && report.apply_ms.is_finite());
        assert!(report.finalize_ms >= 0.0 && report.finalize_ms.is_finite());
        assert!(report.finalize_count >= 1);
        assert!(report.drain_ms >= 0.0 && report.drain_ms.is_finite());
        assert!(report.join_ms >= 0.0 && report.join_ms.is_finite());
        assert!(report.batches > 0);

        let text = profile_to_json(&report);
        let value: Value = serde_json::from_str(&text).unwrap();
        let object = value.as_object().expect("report is a JSON object");
        for key in [
            "root",
            "repeats",
            "workers",
            "files",
            "directories",
            "known_bytes",
            "scan_ms",
            "median_ms",
            "min_ms",
            "max_ms",
            "statuses",
            "all_complete",
            "peak_working_set_bytes",
            "private_bytes",
            "peak_private_bytes",
            "apply_ms",
            "finalize_ms",
            "finalize_count",
            "drain_ms",
            "join_ms",
            "batches",
        ] {
            assert!(object.contains_key(key), "missing key: {key}");
        }
        assert_eq!(object.len(), 21);
        assert!(value["peak_private_bytes"].as_u64().unwrap() > 0);
        assert_eq!(value["repeats"], json!(2));
        assert_eq!(value["workers"], json!(2));
        assert_eq!(value["all_complete"], json!(true));
        assert_eq!(value["statuses"], json!(["complete", "complete"]));
        assert_eq!(value["files"], json!(fixture.files));
        assert_eq!(value["known_bytes"], json!(fixture.known_bytes));
        assert_eq!(value["directories"], json!(fixture.directories));
        assert_eq!(value["batches"], json!(report.batches));
        assert_eq!(value["finalize_count"], json!(report.finalize_count));
        assert!(value["batches"].as_u64().unwrap() > 0);
        fixture::remove_scale(&fixture.root).unwrap();
    }

    #[test]
    fn cancel_profile_reports_immediate_cancelling_and_terminal() {
        let temp = TempBase::new();
        let fixture = scale(&temp, 3000);
        let report = run_cancel_profile(&fixture.root, 2, 0);
        assert_eq!(report.workers, 2);
        assert_eq!(report.threshold_entries, 0);
        assert_eq!(report.root, fixture.root.to_string_lossy());
        assert!(
            report.terminal_status == "canceled" || report.terminal_status == "complete",
            "unexpected status: {}",
            report.terminal_status
        );
        if report.terminal_status == "canceled" {
            assert!(
                report.cancel_to_cancelling_ms <= 100.0,
                "cancelling latency {} ms",
                report.cancel_to_cancelling_ms
            );
            assert!(
                report.cancel_to_terminal_ms <= 500.0,
                "terminal latency {} ms",
                report.cancel_to_terminal_ms
            );
            assert!(
                report.cancel_to_worker_done_ms <= 500.0,
                "worker done latency {} ms",
                report.cancel_to_worker_done_ms
            );
            assert!(
                report.cancel_to_terminal_ms <= report.cancel_to_worker_done_ms + 1.0,
                "terminal {} ms after worker done {} ms",
                report.cancel_to_terminal_ms,
                report.cancel_to_worker_done_ms
            );
        }
        assert!(report.files_after <= fixture.files);
        assert!(report.entries_before_cancel >= 1);

        let text = cancel_to_json(&report);
        let value: Value = serde_json::from_str(&text).unwrap();
        let object = value.as_object().expect("report is a JSON object");
        for key in [
            "root",
            "workers",
            "threshold_entries",
            "entries_before_cancel",
            "cancel_to_cancelling_ms",
            "cancel_to_terminal_ms",
            "cancel_to_worker_done_ms",
            "terminal_status",
            "files_after",
            "known_bytes_after",
        ] {
            assert!(object.contains_key(key), "missing key: {key}");
        }
        assert_eq!(object.len(), 10);
        assert_eq!(value["workers"], json!(2));
        assert_eq!(value["threshold_entries"], json!(0));
        assert_eq!(value["terminal_status"], json!(report.terminal_status));
        assert_eq!(value["files_after"], json!(report.files_after));
        fixture::remove_scale(&fixture.root).unwrap();
    }

    #[test]
    fn current_memory_is_positive() {
        let memory = current_memory();
        assert!(memory.peak_working_set_bytes > 0);
        assert!(memory.working_set_bytes > 0);
        assert!(memory.peak_private_bytes >= memory.private_bytes);
    }
}
