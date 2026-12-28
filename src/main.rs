#[cfg(not(windows))]
compile_error!("disk-dfs requires Windows");

#[cfg_attr(not(feature = "gui"), allow(dead_code))]
mod app;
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
mod profile;
mod ram;
#[cfg_attr(not(feature = "gui"), allow(dead_code))]
mod scan;
#[cfg(feature = "gui")]
mod smoke;
mod tree;
mod tree_scan;
#[cfg(feature = "gui")]
mod ui;
mod windows;

use std::collections::VecDeque;
use std::io;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use tree_scan::{CapturedTree, Issue, Producer};
use windows::{Cursor, Directory, OpenDirectory};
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

struct Work {
    directory: Directory,
    key: usize,
}

struct Queue {
    ready: VecDeque<Work>,
    active: usize,
}

struct Pool {
    state: Mutex<Queue>,
    changed: Condvar,
    workers: usize,
}

struct ActiveJob<'a>(&'a Pool);

impl Drop for ActiveJob<'_> {
    fn drop(&mut self) {
        let mut state = self.0.state.lock().unwrap();
        state.active -= 1;
        if state.active == 0 {
            self.0.changed.notify_all();
        }
    }
}

impl Pool {
    fn new(root: Directory, workers: usize) -> Self {
        Self {
            state: Mutex::new(Queue {
                ready: VecDeque::from([Work {
                    directory: root,
                    key: 0,
                }]),
                active: 0,
            }),
            changed: Condvar::new(),
            workers,
        }
    }

    fn take(&self) -> Option<(ActiveJob<'_>, Work)> {
        let mut state = self.state.lock().unwrap();
        loop {
            if CANCELLED.load(Ordering::Relaxed) {
                return None;
            }
            if let Some(root) = state.ready.pop_front() {
                state.active += 1;
                return Some((ActiveJob(self), root));
            }
            if state.active == 0 {
                return None;
            }
            state = self.changed.wait(state).unwrap();
        }
    }

    // Return the directory to the local DFS when the pool has no spare slot.
    fn keep_local(&self, work: Work) -> Option<Work> {
        if self.workers == 1 {
            return Some(work);
        }
        let mut state = self.state.lock().unwrap();
        if state.active + state.ready.len() >= self.workers {
            return Some(work);
        }
        state.ready.push_back(work);
        self.changed.notify_one();
        None
    }

    fn has_slot(&self) -> bool {
        if self.workers == 1 {
            return false;
        }
        let state = self.state.lock().unwrap();
        state.active + state.ready.len() < self.workers
    }
}

#[derive(Default)]
struct Stats {
    files: u64,
    directories: u64,
    bytes: u128,
    issues: u64,
    reparse: u64,
    queries: u64,
    delegated: u64,
    workers_used: usize,
    max_stack: usize,
    first_file: Option<Duration>,
    first_issue: Option<String>,
}

impl Stats {
    fn issue(&mut self, message: impl FnOnce() -> String) {
        self.issues += 1;
        if self.first_issue.is_none() {
            self.first_issue = Some(message());
        }
    }

    fn skip_link(&mut self) {
        self.reparse += 1;
        self.issue(|| "directory reparse point skipped".into());
    }

    fn merge(&mut self, other: Self) {
        self.files += other.files;
        self.directories += other.directories;
        self.bytes += other.bytes;
        self.issues += other.issues;
        self.reparse += other.reparse;
        self.queries += other.queries;
        self.delegated += other.delegated;
        self.workers_used += other.workers_used;
        self.max_stack = self.max_stack.max(other.max_stack);
        if let Some(time) = other.first_file {
            self.first_file = Some(self.first_file.map_or(time, |first| first.min(time)));
        }
        if self.first_issue.is_none() {
            self.first_issue = other.first_issue;
        }
    }
}

struct Frame {
    work: Work,
    cursor: Cursor,
}

fn walk(
    pool: &Pool,
    root: Work,
    stats: &mut Stats,
    start: Instant,
    mut capture: Option<&mut Producer<'_>>,
) -> io::Result<()> {
    let mut free: Vec<Cursor> = Vec::new();
    let mut stack = vec![Frame {
        work: root,
        cursor: Cursor::new(),
    }];
    stats.directories += 1;
    stats.max_stack = stats.max_stack.max(1);
    while let Some(frame) = stack.last_mut() {
        if CANCELLED.load(Ordering::Relaxed) {
            break;
        }
        let key = frame.work.key;
        let entry = match frame.cursor.next(&frame.work.directory, &mut stats.queries) {
            Ok(Some(entry)) => entry,
            Ok(None) => {
                if let Some(capture) = capture.as_deref_mut() {
                    capture.seal(key)?;
                }
                if let Some(frame) = stack.pop() {
                    free.push(frame.cursor);
                }
                continue;
            }
            Err(error) => {
                stats.issue(|| format!("directory enumeration: {error}"));
                if let Some(capture) = capture.as_deref_mut() {
                    capture.gap(key, Issue::from_error(&error))?;
                }
                if let Some(frame) = stack.pop() {
                    free.push(frame.cursor);
                }
                continue;
            }
        };
        if matches!(entry.name, [46] | [46, 46]) {
            continue;
        }
        if !entry.directory {
            stats.first_file.get_or_insert_with(|| start.elapsed());
            stats.files += 1;
            let len = u64::try_from(entry.len).ok();
            if let Some(len) = len {
                stats.bytes += u128::from(len);
            } else {
                stats.issue(|| "negative file length".into());
            }
            if let Some(capture) = capture.as_deref_mut() {
                capture.file(key, entry.name, len)?;
            }
            continue;
        }
        if entry.reparse {
            stats.skip_link();
            if let Some(capture) = capture.as_deref_mut() {
                capture.skipped(key, entry.name, Issue::REPARSE)?;
            }
            continue;
        }
        let child = match frame.work.directory.child(entry.name) {
            Ok(OpenDirectory::Ready(child)) => Ok(child),
            Ok(OpenDirectory::Reparse) => {
                stats.skip_link();
                Err(Issue::REPARSE)
            }
            Err(error) => {
                stats.issue(|| format!("opening a child directory: {error}"));
                Err(Issue::from_error(&error))
            }
        };
        match child {
            Ok(child) => {
                let local = if let Some(capture) = capture.as_deref_mut() {
                    let work = Work {
                        directory: child,
                        key: capture.directory(key, entry.name)?,
                    };
                    if pool.has_slot() {
                        // Publish the directory before another worker can emit its children.
                        capture.flush()?;
                        pool.keep_local(work)
                    } else {
                        Some(work)
                    }
                } else {
                    pool.keep_local(Work {
                        directory: child,
                        key: 0,
                    })
                };
                if let Some(local) = local {
                    stats.directories += 1;
                    let mut cursor = free.pop().unwrap_or_else(Cursor::new);
                    cursor.reset();
                    stack.push(Frame {
                        work: local,
                        cursor,
                    });
                    stats.max_stack = stats.max_stack.max(stack.len());
                } else {
                    stats.delegated += 1;
                }
            }
            Err(issue) => {
                if let Some(capture) = capture.as_deref_mut() {
                    capture.skipped(key, entry.name, issue)?;
                }
            }
        }
    }
    Ok(())
}

fn worker(pool: &Pool, start: Instant, mut capture: Option<Producer<'_>>) -> io::Result<Stats> {
    let mut stats = Stats::default();
    while let Some((_job, root)) = pool.take() {
        stats.workers_used = 1;
        if let Err(error) = walk(pool, root, &mut stats, start, capture.as_mut()) {
            if error.kind() == io::ErrorKind::Interrupted && CANCELLED.load(Ordering::Relaxed) {
                return Ok(stats);
            }
            return Err(error);
        }
    }
    if let Some(capture) = capture.as_mut()
        && let Err(error) = capture.flush()
        && !(error.kind() == io::ErrorKind::Interrupted && CANCELLED.load(Ordering::Relaxed))
    {
        return Err(error);
    }
    Ok(stats)
}

fn scan(
    path: &Path,
    workers: usize,
    start: Instant,
    capture_tree: bool,
) -> io::Result<(Stats, Option<CapturedTree>)> {
    let pool = Pool::new(Directory::root(path)?, workers);
    let next_key = AtomicUsize::new(1);
    thread::scope(|scope| {
        let (sender, reducer) = if capture_tree {
            let (sender, receiver) = crossbeam_channel::bounded(workers * 2);
            let reducer = thread::Builder::new()
                .name("disk-tree".into())
                .spawn_scoped(scope, move || tree_scan::reduce(receiver))?;
            (Some(sender), Some(reducer))
        } else {
            (None, None)
        };
        let mut handles = Vec::with_capacity(workers);
        for id in 0..workers {
            let pool = &pool;
            let name = format!("disk-io-{id}");
            let capture = sender
                .as_ref()
                .map(|sender| Producer::new(sender.clone(), &next_key, &CANCELLED));
            handles.push(
                thread::Builder::new()
                    .name(name)
                    .spawn_scoped(scope, move || worker(pool, start, capture))?,
            );
        }
        drop(sender);
        let mut result = Stats::default();
        let mut worker_error = None;
        for handle in handles {
            match handle.join() {
                Ok(Ok(stats)) => result.merge(stats),
                Ok(Err(error)) => {
                    worker_error.get_or_insert(error);
                }
                Err(_) => {
                    worker_error.get_or_insert_with(|| io::Error::other("I/O worker panicked"));
                }
            }
        }
        let tree = reducer
            .map(|handle| {
                handle
                    .join()
                    .map_err(|_| io::Error::other("tree reducer panicked"))
            })
            .transpose()?;
        if let Some(error) = worker_error {
            return Err(error);
        }
        Ok((result, tree))
    })
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Mode {
    Stats,
    Tree,
    Gui,
    Smoke,
}

const USAGE: &str = concat!(
    "disk-dfs [--tree | --gui] [--workers N] [ROOT]\n",
    "       disk-dfs --smoke\n",
    "       disk-dfs --golden BASE [--variant complete|gap|reparse] [--seed N]\n",
    "       disk-dfs --scale BASE ENTRIES [--seed N]\n",
    "       disk-dfs --profile ROOT [--repeats N] [--workers N]\n",
    "       disk-dfs --profile-cancel ROOT [--workers N] [--after-entries N]",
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
    let (stats, mut tree) = match scan(&path, workers, start, mode == Mode::Tree) {
        Ok(result) => result,
        Err(error) => {
            eprintln!("Scan failed: {error}");
            return ExitCode::FAILURE;
        }
    };
    let cancelled = CANCELLED.load(Ordering::Relaxed);
    if let Some(tree) = tree.as_mut() {
        tree.finish(cancelled);
    }
    let elapsed_ms = start.elapsed().as_secs_f64() * 1_000.0;
    let first = stats.first_file.map_or_else(
        || "null".into(),
        |time| format!("{:.3}", time.as_secs_f64() * 1_000.0),
    );
    let tree_json = tree.as_ref().map_or_else(String::new, |tree| {
        format!(",\"tree\":{}", tree_scan::summary(tree, &path))
    });
    println!(
        concat!(
            "{{\"workers\":{},\"files\":{},\"directories\":{},\"bytes\":{},",
            "\"issues\":{},\"reparse_skipped\":{},\"elapsed_ms\":{:.3},",
            "\"first_file_ms\":{},\"queries\":{},\"delegated\":{},\"workers_used\":{},",
            "\"max_local_depth\":{},\"cancelled\":{}{}}}"
        ),
        workers,
        stats.files,
        stats.directories,
        stats.bytes,
        stats.issues,
        stats.reparse,
        elapsed_ms,
        first,
        stats.queries,
        stats.delegated,
        stats.workers_used,
        stats.max_stack,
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
                .ok_or_else(|| "brak wartości dla --variant".to_owned())?;
            let text = value
                .to_str()
                .ok_or_else(|| "nieprawidłowa wartość --variant".to_owned())?;
            variant = match text {
                "complete" => fixture::FixtureVariant::Complete,
                "gap" | "with_gap" => fixture::FixtureVariant::WithGap,
                "reparse" | "reparse_root" => fixture::FixtureVariant::ReparseRoot,
                other => return Err(format!("nieznany wariant: {other}")),
            };
        } else if arg == "--seed" {
            let value = args
                .next()
                .ok_or_else(|| "brak wartości dla --seed".to_owned())?;
            let text = value
                .to_str()
                .ok_or_else(|| "nieprawidłowa wartość --seed".to_owned())?;
            seed = text
                .parse::<u64>()
                .map_err(|_| format!("nieprawidłowy seed: {text}"))?;
        } else if arg.to_str().is_some_and(|text| text.starts_with("--")) {
            return Err(format!("nieznany argument: {}", arg.to_string_lossy()));
        } else if base.is_none() {
            base = Some(PathBuf::from(arg));
        } else {
            return Err(format!("nieoczekiwany argument: {}", arg.to_string_lossy()));
        }
    }
    let base = base.ok_or_else(|| format!("brak katalogu bazowego golden; użycie: {USAGE}"))?;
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
}
