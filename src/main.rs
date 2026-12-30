#[cfg(not(windows))]
compile_error!("diskacre requires Windows");

// First, so that its macros are known in every other module.
#[macro_use]
#[cfg_attr(not(feature = "gui"), allow(dead_code, unused_macros))]
mod lang;

#[cfg(feature = "gui")]
mod analysis;
#[cfg_attr(not(feature = "gui"), allow(dead_code))]
mod app;
#[cfg(feature = "gui")]
mod archive;
#[cfg(feature = "gui")]
mod branches;
#[cfg(feature = "gui")]
mod changes;
#[cfg(feature = "gui")]
mod dedup;
#[cfg(feature = "gui")]
mod export;
#[cfg_attr(not(feature = "gui"), allow(dead_code))]
mod filter;
// TODO: wire the golden fixture generator into a CLI harness; until then its
// helpers are only exercised by unit tests.
#[allow(dead_code)]
mod fixture;
mod golden;
#[cfg_attr(not(feature = "gui"), allow(dead_code))]
mod layout;
#[cfg(feature = "gui")]
mod metadata;
mod mft;
mod profile;
mod ram;
#[cfg_attr(not(feature = "gui"), allow(dead_code))]
mod scan;
#[cfg(feature = "gui")]
mod settings;
mod slab;
#[cfg(feature = "gui")]
mod smoke;
mod tree;
mod tree_scan;
#[cfg(feature = "gui")]
mod ui;
#[cfg_attr(not(feature = "gui"), allow(dead_code))]
mod view;
mod wake;
mod walk;
mod windows;

use std::io;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Instant;

use scan::ScanData;
use walk::{Counter, Tally};
use windows::Directory;
use windows_sys::Win32::System::Console::{CTRL_BREAK_EVENT, CTRL_C_EVENT, SetConsoleCtrlHandler};

static CANCELLED: AtomicBool = AtomicBool::new(false);

unsafe extern "system" fn console_stop(event: u32) -> i32 {
    if matches!(event, CTRL_C_EVENT | CTRL_BREAK_EVENT) {
        CANCELLED.store(true, Ordering::Relaxed);
        1
    } else {
        0
    }
}

/// Counts entries below `path`, or stores them in a tree when `keep` is set.
fn scan(path: &Path, workers: usize, keep: bool) -> io::Result<(Tally, Counter, Option<ScanData>)> {
    let root = Directory::root(path)?;
    if !keep {
        let mut counters: Vec<Counter> = (0..workers).map(|_| Counter::default()).collect();
        let tally = walk::walk(
            vec![(root, ())],
            counters.iter_mut().collect(),
            &CANCELLED,
            |_| {},
        );
        let mut total = Counter::default();
        for counter in &mut counters {
            total.merge(counter);
        }
        return Ok((tally, total, None));
    }
    let (tally, data) = scan::capture(root, workers, &CANCELLED);
    let of_kind = |kind| data.issues.iter().filter(|i| i.kind == kind).count() as u64;
    let counter = Counter {
        files: data.files,
        bytes: data.known_bytes,
        issues: data.issues.len() as u64,
        reparse: of_kind(scan::IssueKind::Reparse),
        ..Counter::default()
    };
    Ok((tally, counter, Some(data)))
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Mode {
    Stats,
    Tree,
    Gui,
    Smoke,
}

const USAGE: &str = concat!(
    "diskacre [--tree | --gui] [--workers N] [ROOT]\n",
    "       diskacre --smoke\n",
    "       diskacre --mft <DRIVE>\n",
    "       diskacre --mft-read <DRIVE>\n",
    "       diskacre --mft-ram <DRIVE>\n",
    "       diskacre --golden BASE [--variant complete|gap|reparse] [--seed N]\n",
    "       diskacre --scale BASE ENTRIES [--seed N]\n",
    "       diskacre --profile ROOT [--repeats N] [--workers N]\n",
    "       diskacre --profile-cancel ROOT [--workers N] [--after-entries N]",
);

fn effective_workers(available: usize) -> usize {
    let budget = (available.saturating_mul(4) / 5).max(1);
    let mut workers: usize = 1;
    while workers.saturating_mul(2) <= budget {
        workers *= 2;
    }
    workers
}

fn default_workers() -> usize {
    let available = thread::available_parallelism()
        .map(|count| count.get())
        .unwrap_or(4);
    effective_workers(available).clamp(1, 256)
}

fn parameters() -> Result<Option<(usize, PathBuf, Mode)>, &'static str> {
    parse_parameters(std::env::args_os().skip(1))
}

fn parse_parameters(
    mut args: impl Iterator<Item = std::ffi::OsString>,
) -> Result<Option<(usize, PathBuf, Mode)>, &'static str> {
    let mut mode = Mode::Stats;
    let mut pending = None;
    if let Some(first) = args.next() {
        match first.to_str() {
            Some("-h") | Some("--help") => return Ok(None),
            Some("--smoke") => {
                if args.next().is_some() {
                    return Err("expected no arguments after --smoke");
                }
                return Ok(Some((1, PathBuf::new(), Mode::Smoke)));
            }
            Some("--tree") => mode = Mode::Tree,
            Some("--gui") => mode = Mode::Gui,
            _ => pending = Some(first),
        }
    } else if cfg!(feature = "gui") {
        mode = Mode::Gui;
    }
    let mut workers = default_workers();
    let mut root: Option<PathBuf> = None;
    let mut iter = pending.into_iter().chain(args);
    while let Some(arg) = iter.next() {
        if arg == "--workers" {
            let value = iter.next().ok_or("missing worker count")?;
            workers = value
                .to_str()
                .and_then(|text| text.parse::<usize>().ok())
                .filter(|count| (1..=256).contains(count))
                .ok_or("worker count must be between 1 and 256")?;
        } else if arg.to_str().is_some_and(|text| text.starts_with('-')) {
            return Err(USAGE);
        } else if root.is_some() {
            return Err("expected a single scan root");
        } else {
            root = Some(PathBuf::from(arg));
        }
    }
    let path = match root {
        Some(root) => root,
        None if mode == Mode::Gui => PathBuf::new(),
        None => return Err("missing scan root"),
    };
    Ok(Some((workers, path, mode)))
}

fn no_arguments(args: &[std::ffi::OsString]) -> bool {
    args.is_empty()
}

#[cfg(feature = "gui")]
fn hide_own_console() {
    use windows_sys::Win32::System::Console::{GetConsoleProcessList, GetConsoleWindow};
    use windows_sys::Win32::UI::WindowsAndMessaging::{SW_HIDE, ShowWindow};

    // Hide the console only when this process is its sole owner (double-click
    // from Explorer). A shared console belongs to the user's terminal.
    let mut processes = [0u32; 2];
    let count = unsafe { GetConsoleProcessList(processes.as_mut_ptr(), processes.len() as u32) };
    if count == 1 {
        let hwnd = unsafe { GetConsoleWindow() };
        if !hwnd.is_null() {
            unsafe {
                ShowWindow(hwnd, SW_HIDE);
            }
        }
    }
}

fn main() -> ExitCode {
    let args: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
    if no_arguments(&args) {
        #[cfg(feature = "gui")]
        {
            hide_own_console();
            return ui::run(PathBuf::new(), default_workers());
        }
    }
    let mut args = args.into_iter();
    if let Some(arg) = args.next() {
        match arg.to_str() {
            Some("--golden") => return golden_mode(args),
            Some("--scale") => return scale_mode(args),
            Some("--profile") => return profile_mode(args),
            Some("--profile-cancel") => return profile_cancel_mode(args),
            Some("--mft") => return mft_mode(args, None),
            Some("--mft-read") => return mft_mode(args, Some(mft::benchmark_read)),
            Some("--mft-ram") => return mft_mode(args, Some(mft::benchmark_ram)),
            _ => {}
        }
    }
    let (workers, path, mode) = match parameters() {
        Ok(Some(params)) => params,
        Ok(None) => {
            println!("Usage: {USAGE}");
            return ExitCode::SUCCESS;
        }
        Err(message) => {
            eprintln!("{message}");
            return ExitCode::from(2);
        }
    };
    let start = Instant::now();
    let path = if !path.as_os_str().is_empty() && !matches!(mode, Mode::Stats | Mode::Smoke) {
        match std::path::absolute(&path) {
            Ok(path) => path,
            Err(error) => {
                eprintln!("Scan failed: {error}");
                return ExitCode::FAILURE;
            }
        }
    } else {
        path
    };
    if mode == Mode::Smoke {
        #[cfg(feature = "gui")]
        return smoke::run();
        #[cfg(not(feature = "gui"))]
        {
            eprintln!("--smoke requires a build with --features gui");
            return ExitCode::from(2);
        }
    }
    if mode == Mode::Gui {
        #[cfg(feature = "gui")]
        return ui::run(path, workers);
        #[cfg(not(feature = "gui"))]
        {
            eprintln!("--gui requires a build with --features gui");
            return ExitCode::from(2);
        }
    }
    // The handler only sets an atomic value and stays registered until exit.
    if unsafe { SetConsoleCtrlHandler(Some(console_stop), 1) } == 0 {
        eprintln!("Control handler: {}", io::Error::last_os_error());
        return ExitCode::FAILURE;
    }
    let (tally, stats, data) = match scan(&path, workers, mode == Mode::Tree) {
        Ok(result) => result,
        Err(error) => {
            eprintln!("Scan failed: {error}");
            return ExitCode::FAILURE;
        }
    };
    let cancelled = CANCELLED.load(Ordering::Relaxed);
    let elapsed_ms = start.elapsed().as_secs_f64() * 1_000.0;
    let first = stats.first_file.map_or_else(
        || "null".into(),
        |time| format!("{:.3}", (time - start).as_secs_f64() * 1_000.0),
    );
    let tree_json = data.as_ref().map_or_else(String::new, |data| {
        let summary = tree_scan::summary(&data.tree, &data.issues, &path);
        format!(",\"tree\":{summary}")
    });
    println!(
        concat!(
            "{{\"workers\":{},\"files\":{},\"directories\":{},\"bytes\":{},",
            "\"issues\":{},\"reparse_skipped\":{},\"elapsed_ms\":{:.3},",
            "\"first_file_ms\":{},\"queries\":{},\"delegated\":{},\"workers_used\":{},",
            "\"max_queued\":{},\"cancelled\":{}{}}}"
        ),
        workers,
        stats.files,
        tally.directories,
        stats.bytes,
        stats.issues,
        stats.reparse,
        elapsed_ms,
        first,
        tally.queries,
        tally.delegated,
        tally.workers_used,
        tally.max_queued,
        cancelled,
        tree_json,
    );
    if let Some(message) = stats.first_issue {
        eprintln!("Sample coverage issue: {message}");
    }
    if cancelled {
        ExitCode::from(130)
    } else {
        ExitCode::SUCCESS
    }
}

type MftBench = fn(mft::DriveLetter, &dyn Fn() -> bool) -> Result<serde_json::Value, mft::MftError>;
fn mft_mode(
    mut args: impl Iterator<Item = std::ffi::OsString>,
    bench: Option<MftBench>,
) -> ExitCode {
    let argument = match (args.next(), args.next()) {
        (Some(argument), None) => argument,
        (None, _) => {
            eprintln!("missing drive for --mft; usage: {USAGE}");
            return ExitCode::from(2);
        }
        (Some(_), Some(_)) => {
            eprintln!("unexpected argument after --mft <DRIVE>; usage: {USAGE}");
            return ExitCode::from(2);
        }
    };
    let drive = match mft::parse_drive_argument(&argument) {
        Ok(drive) => drive,
        Err(message) => {
            eprintln!("{message}; usage: {USAGE}");
            return ExitCode::from(2);
        }
    };
    // The handler only sets an atomic value and stays registered until exit.
    if unsafe { SetConsoleCtrlHandler(Some(console_stop), 1) } == 0 {
        eprintln!("Control handler: {}", io::Error::last_os_error());
        return ExitCode::FAILURE;
    }
    if let Some(run) = bench {
        return match run(drive, &|| CANCELLED.load(Ordering::Relaxed)) {
            Ok(result) => {
                println!("{result}");
                ExitCode::SUCCESS
            }
            Err(_) if CANCELLED.load(Ordering::Relaxed) => ExitCode::from(130),
            Err(error) => {
                eprintln!("{}", error.message());
                ExitCode::from(error.exit_code())
            }
        };
    }
    let start = Instant::now();
    let report = match mft::scan(drive, &|| CANCELLED.load(Ordering::Relaxed)) {
        Ok(report) => report,
        Err(_) if CANCELLED.load(Ordering::Relaxed) => return ExitCode::from(130),
        Err(error) => {
            eprintln!("{}", error.message());
            return ExitCode::from(error.exit_code());
        }
    };
    let elapsed_ms = start.elapsed().as_secs_f64() * 1_000.0;
    let stats = report.stats;
    let root = report.tree.root();
    let dir_stats = report.tree.dir_stats(root);
    let files = dir_stats.map_or(0, |stats| stats.files);
    let directories = dir_stats.map_or(1, |stats| stats.folders.saturating_add(1));
    let bytes = dir_stats.map_or(0, |stats| stats.bytes);
    let complete = mft::is_complete(&report.tree, &stats);
    let memory = profile::current_memory();
    let tree_json = tree_scan::summary(&report.tree, &[], Path::new(&report.volume));
    let volume_json = serde_json::to_string(&report.volume).unwrap_or_else(|_| "\"\"".into());
    println!(
        concat!(
            "{{\"mode\":\"mft\",\"volume\":{},\"elapsed_ms\":{:.3},",
            "\"files\":{},\"directories\":{},\"bytes\":{},\"issues\":{},",
            "\"reparse_skipped\":{},\"records_total\":{},\"in_use\":{},\"free\":{},",
            "\"extensions\":{},\"attr_list\":{},\"orphans\":{},\"invalid\":{},",
            "\"workers\":{},\"worker_read_ms\":{:.3},\"worker_parse_ms\":{:.3},",
            "\"worker_resolve_ms\":0.0,\"extension_hits\":{},\"extension_reads\":{},\"resolve_ms\":{:.3},\"wait_ms\":{:.3},\"build_ms\":{:.3},",
            "\"peak_working_set_bytes\":{},\"working_set_bytes\":{},",
            "\"complete\":{},\"tree\":{}}}"
        ),
        volume_json,
        elapsed_ms,
        files,
        directories,
        bytes,
        stats.issues,
        stats.reparse_skipped,
        stats.records_total,
        stats.in_use,
        stats.free,
        stats.extensions,
        stats.attr_list,
        stats.orphans,
        stats.invalid,
        report.timings.workers,
        report.timings.read.as_secs_f64() * 1000.0,
        report.timings.parse.as_secs_f64() * 1000.0,
        report.timings.extension_hits,
        report.timings.extension_reads,
        report.timings.resolve.as_secs_f64() * 1000.0,
        report.timings.wait.as_secs_f64() * 1000.0,
        report.timings.build.as_secs_f64() * 1000.0,
        memory.peak_working_set_bytes,
        memory.working_set_bytes,
        complete,
        tree_json,
    );
    if stats.cancelled {
        ExitCode::from(130)
    } else {
        ExitCode::SUCCESS
    }
}

fn golden_mode(args: impl Iterator<Item = std::ffi::OsString>) -> ExitCode {
    let (base, spec) = match parse_golden_arguments(args) {
        Ok(parsed) => parsed,
        Err(message) => {
            eprintln!("{message}");
            return ExitCode::from(2);
        }
    };
    match golden::run_golden(Path::new(&base), &spec, 2) {
        Ok(report) => {
            println!("{}", golden::report_to_json(&report));
            if report.matched {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            }
        }
        Err(error) => {
            eprintln!("Golden failed: {error}");
            ExitCode::FAILURE
        }
    }
}

fn parse_golden_arguments(
    mut args: impl Iterator<Item = std::ffi::OsString>,
) -> Result<(PathBuf, fixture::FixtureSpec), String> {
    let mut base: Option<PathBuf> = None;
    let mut variant = fixture::FixtureVariant::Complete;
    let mut seed = 7_u64;
    while let Some(arg) = args.next() {
        if arg == "--variant" {
            let value = args
                .next()
                .ok_or_else(|| "missing value for --variant".to_owned())?;
            let text = value
                .to_str()
                .ok_or_else(|| "invalid value for --variant".to_owned())?;
            variant = match text {
                "complete" => fixture::FixtureVariant::Complete,
                "gap" | "with_gap" => fixture::FixtureVariant::WithGap,
                "reparse" | "reparse_root" => fixture::FixtureVariant::ReparseRoot,
                other => return Err(format!("unknown variant: {other}")),
            };
        } else if arg == "--seed" {
            let value = args
                .next()
                .ok_or_else(|| "missing value for --seed".to_owned())?;
            let text = value
                .to_str()
                .ok_or_else(|| "invalid value for --seed".to_owned())?;
            seed = text
                .parse::<u64>()
                .map_err(|_| format!("invalid seed: {text}"))?;
        } else if arg.to_str().is_some_and(|text| text.starts_with("--")) {
            return Err(format!("unknown argument: {}", arg.to_string_lossy()));
        } else if base.is_none() {
            base = Some(PathBuf::from(arg));
        } else {
            return Err(format!("unexpected argument: {}", arg.to_string_lossy()));
        }
    }
    let base =
        base.ok_or_else(|| format!("missing base directory for --golden; usage: {USAGE}"))?;
    Ok((base, fixture::FixtureSpec { seed, variant }))
}

fn scale_mode(args: impl Iterator<Item = std::ffi::OsString>) -> ExitCode {
    let (base, spec) = match parse_scale_arguments(args) {
        Ok(parsed) => parsed,
        Err(message) => {
            eprintln!("{message}");
            return ExitCode::from(2);
        }
    };
    match fixture::create_scale(Path::new(&base), &spec) {
        Ok(scale) => {
            println!(
                "{}",
                serde_json::json!({
                    "root": scale.root.to_string_lossy(),
                    "entries": scale.entries,
                    "files": scale.files,
                    "directories": scale.directories,
                    "known_bytes": scale.known_bytes,
                })
            );
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("Scale failed: {error}");
            ExitCode::FAILURE
        }
    }
}

fn parse_scale_arguments(
    mut args: impl Iterator<Item = std::ffi::OsString>,
) -> Result<(PathBuf, fixture::ScaleSpec), String> {
    let mut base: Option<PathBuf> = None;
    let mut entries: Option<u64> = None;
    let mut seed = 7_u64;
    while let Some(arg) = args.next() {
        if arg == "--seed" {
            let value = args
                .next()
                .ok_or_else(|| "missing value for --seed".to_owned())?;
            let text = value
                .to_str()
                .ok_or_else(|| "invalid value for --seed".to_owned())?;
            seed = text
                .parse::<u64>()
                .map_err(|_| format!("invalid seed: {text}"))?;
        } else if arg.to_str().is_some_and(|text| text.starts_with("--")) {
            return Err(format!("unknown argument: {}", arg.to_string_lossy()));
        } else if base.is_none() {
            base = Some(PathBuf::from(arg));
        } else if entries.is_none() {
            entries = Some(parse_u64_argument(&arg, "entries")?);
        } else {
            return Err(format!("unexpected argument: {}", arg.to_string_lossy()));
        }
    }
    let base = base.ok_or_else(|| format!("missing base directory; usage: {USAGE}"))?;
    let entries = entries.ok_or_else(|| format!("missing entry count; usage: {USAGE}"))?;
    Ok((base, fixture::ScaleSpec { seed, entries }))
}

fn profile_mode(args: impl Iterator<Item = std::ffi::OsString>) -> ExitCode {
    let (root, repeats, workers) = match parse_profile_arguments(args) {
        Ok(parsed) => parsed,
        Err(message) => {
            eprintln!("{message}");
            return ExitCode::from(2);
        }
    };
    let logger = match std::env::var_os("DISK_RAM_LOG")
        .map(|path| ram::Logger::start(Path::new(&path)))
        .transpose()
    {
        Ok(l) => l,
        Err(e) => {
            eprintln!("RAM log: {e}");
            return ExitCode::FAILURE;
        }
    };
    let report = profile::run_profile(&root, repeats, workers, logger.as_ref());
    if let Some(log) = logger
        && let Err(e) = log.finish()
    {
        eprintln!("RAM log: {e}");
        return ExitCode::FAILURE;
    }
    println!("{}", profile::profile_to_json(&report));
    if report.all_complete {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

fn parse_profile_arguments(
    mut args: impl Iterator<Item = std::ffi::OsString>,
) -> Result<(PathBuf, usize, usize), String> {
    let mut root: Option<PathBuf> = None;
    let mut repeats = 5_usize;
    let mut workers = 4_usize;
    while let Some(arg) = args.next() {
        if arg == "--repeats" {
            let value = args
                .next()
                .ok_or_else(|| "missing value for --repeats".to_owned())?;
            repeats = parse_usize_argument(&value, "repeats")?;
            if repeats == 0 {
                return Err("repeats must be at least 1".to_owned());
            }
        } else if arg == "--workers" {
            let value = args
                .next()
                .ok_or_else(|| "missing value for --workers".to_owned())?;
            workers = parse_workers_argument(&value)?;
        } else if arg.to_str().is_some_and(|text| text.starts_with("--")) {
            return Err(format!("unknown argument: {}", arg.to_string_lossy()));
        } else if root.is_none() {
            root = Some(PathBuf::from(arg));
        } else {
            return Err(format!("unexpected argument: {}", arg.to_string_lossy()));
        }
    }
    let root = root.ok_or_else(|| format!("missing scan root; usage: {USAGE}"))?;
    Ok((root, repeats, workers))
}

fn profile_cancel_mode(args: impl Iterator<Item = std::ffi::OsString>) -> ExitCode {
    let (root, workers, after_entries) = match parse_profile_cancel_arguments(args) {
        Ok(parsed) => parsed,
        Err(message) => {
            eprintln!("{message}");
            return ExitCode::from(2);
        }
    };
    let report = profile::run_cancel_profile(&root, workers, after_entries);
    println!("{}", profile::cancel_to_json(&report));
    if report.terminal_status == "canceled" {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

fn parse_profile_cancel_arguments(
    mut args: impl Iterator<Item = std::ffi::OsString>,
) -> Result<(PathBuf, usize, u64), String> {
    let mut root: Option<PathBuf> = None;
    let mut workers = 4_usize;
    let mut after_entries = 500_u64;
    while let Some(arg) = args.next() {
        if arg == "--workers" {
            let value = args
                .next()
                .ok_or_else(|| "missing value for --workers".to_owned())?;
            workers = parse_workers_argument(&value)?;
        } else if arg == "--after-entries" {
            let value = args
                .next()
                .ok_or_else(|| "missing value for --after-entries".to_owned())?;
            after_entries = parse_u64_argument(&value, "after-entries")?;
        } else if arg.to_str().is_some_and(|text| text.starts_with("--")) {
            return Err(format!("unknown argument: {}", arg.to_string_lossy()));
        } else if root.is_none() {
            root = Some(PathBuf::from(arg));
        } else {
            return Err(format!("unexpected argument: {}", arg.to_string_lossy()));
        }
    }
    let root = root.ok_or_else(|| format!("missing scan root; usage: {USAGE}"))?;
    Ok((root, workers, after_entries))
}

fn parse_u64_argument(value: &std::ffi::OsString, flag: &str) -> Result<u64, String> {
    let text = value
        .to_str()
        .ok_or_else(|| format!("invalid value for {flag}: {}", value.to_string_lossy()))?;
    text.parse::<u64>()
        .map_err(|_| format!("invalid value for {flag}: {text}"))
}

fn parse_usize_argument(value: &std::ffi::OsString, flag: &str) -> Result<usize, String> {
    let text = value
        .to_str()
        .ok_or_else(|| format!("invalid value for {flag}: {}", value.to_string_lossy()))?;
    text.parse::<usize>()
        .map_err(|_| format!("invalid value for {flag}: {text}"))
}

fn parse_workers_argument(value: &std::ffi::OsString) -> Result<usize, String> {
    let text = value
        .to_str()
        .ok_or_else(|| "invalid value for --workers".to_owned())?;
    text.parse::<usize>()
        .ok()
        .filter(|workers| (1..=64).contains(workers))
        .ok_or_else(|| "worker count must be between 1 and 64".to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;

    fn parse(args: &[&str]) -> Result<Option<(usize, PathBuf, Mode)>, &'static str> {
        parse_parameters(args.iter().map(|arg| OsString::from(*arg)))
    }

    fn parsed(args: &[&str]) -> (usize, PathBuf, Mode) {
        parse(args).unwrap().expect("parameters")
    }

    #[test]
    fn effective_workers_picks_largest_power_of_two_within_eighty_percent() {
        let cases = [
            (1, 1),
            (2, 1),
            (3, 2),
            (4, 2),
            (5, 4),
            (8, 4),
            (16, 8),
            (20, 16),
            (24, 16),
            (32, 16),
            (48, 32),
            (64, 32),
            (100, 64),
        ];
        for (available, expected) in cases {
            assert_eq!(
                effective_workers(available),
                expected,
                "available_parallelism = {available}"
            );
        }
    }

    #[test]
    fn default_workers_uses_effective_workers_for_available_parallelism() {
        let available = thread::available_parallelism()
            .map(|count| count.get())
            .unwrap_or(4);
        assert_eq!(default_workers(), effective_workers(available));
    }

    #[test]
    fn default_workers_is_within_supported_range() {
        let workers = default_workers();
        assert!((1..=256).contains(&workers));
    }

    #[test]
    fn parses_worker_count_and_root_in_any_order() {
        assert_eq!(
            parsed(&["--tree", "--workers", "4", "D:\\x"]),
            (4, PathBuf::from("D:\\x"), Mode::Tree)
        );
        assert_eq!(
            parsed(&["--workers", "2", "D:\\x"]),
            (2, PathBuf::from("D:\\x"), Mode::Stats)
        );
        assert_eq!(
            parsed(&["--workers", "4", "D:\\x"]),
            (4, PathBuf::from("D:\\x"), Mode::Stats)
        );
        let default = default_workers();
        assert_eq!(
            parsed(&["D:\\x"]),
            (default, PathBuf::from("D:\\x"), Mode::Stats)
        );
        assert_eq!(
            parsed(&["--tree", "D:\\x"]),
            (default, PathBuf::from("D:\\x"), Mode::Tree)
        );
    }

    #[test]
    fn parses_gui_with_optional_root() {
        let default = default_workers();
        assert_eq!(parsed(&["--gui"]), (default, PathBuf::new(), Mode::Gui));
        assert_eq!(
            parsed(&["--gui", "--workers", "8", "D:\\x"]),
            (8, PathBuf::from("D:\\x"), Mode::Gui)
        );
    }

    #[test]
    fn rejects_invalid_worker_counts_and_arguments() {
        assert_eq!(
            parse(&["--workers", "0", "X"]).unwrap_err(),
            "worker count must be between 1 and 256"
        );
        assert_eq!(
            parsed(&["--workers", "65", "X"]),
            (65, PathBuf::from("X"), Mode::Stats)
        );
        assert_eq!(
            parse(&["--workers", "257", "X"]).unwrap_err(),
            "worker count must be between 1 and 256"
        );
        assert!(parse(&["--workers"]).is_err());
        assert_eq!(
            parse(&["A", "B"]).unwrap_err(),
            "expected a single scan root"
        );
        assert!(parse(&["--bogus"]).is_err());
        assert!(parse(&["--workers", "4"]).is_err());
    }

    #[test]
    fn no_arguments_is_true_only_for_empty_argument_list() {
        assert!(no_arguments(&[]));
        assert!(!no_arguments(&[OsString::from("--gui")]));
        assert!(!no_arguments(&[OsString::from("D:\\x")]));
    }

    #[test]
    fn no_arguments_open_window_only_in_gui_build() {
        if cfg!(feature = "gui") {
            assert_eq!(parsed(&[]), parsed(&["--gui"]));
        } else {
            assert_eq!(parse(&[]).unwrap_err(), "missing scan root");
        }
    }

    #[test]
    fn parses_help_and_smoke() {
        assert!(parse(&["-h"]).unwrap().is_none());
        assert!(parse(&["--help"]).unwrap().is_none());
        assert_eq!(parsed(&["--smoke"]), (1, PathBuf::new(), Mode::Smoke));
        assert!(parse(&["--smoke", "extra"]).is_err());
    }

    #[test]
    fn usage_lists_mft_mode() {
        assert!(USAGE.contains("diskacre --mft <DRIVE>"));
    }
}
