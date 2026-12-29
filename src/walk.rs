//! Parallel directory walk shared by every scan.
//!
//! Each worker reads whole directories and keeps the subfolders it finds in its
//! own queue. A worker without work takes half of another worker's oldest
//! folders, so threads rarely meet and rarely wake each other.

use crate::scan::Issue;
use crate::windows::{Cursor, Directory, Listing, OpenDirectory};
use std::io;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering, fence};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// Opening a folder takes locks inside NTFS and file system filters. With a
/// warm cache more callers than this only wait for each other.
const CROWDED_OPENS: usize = 7;
/// Longest nap of a worker that missed a wake-up.
const NAP: Duration = Duration::from_millis(2);

/// Receives the contents of folders. Every worker has its own sink.
pub(crate) trait Sink {
    /// Identifies a folder found earlier.
    type Dir: Copy + Send;

    /// Records a block of entries of `dir` and names the subfolders to visit.
    /// Everything recorded so far must be published before this returns with
    /// subfolders. Returning `false` ends the whole walk.
    fn list(
        &mut self,
        dir: Self::Dir,
        listing: Listing<'_>,
        folders: &mut Folders<Self::Dir>,
    ) -> bool;

    /// The folder was read to the end.
    fn sealed(&mut self, dir: Self::Dir);

    /// The folder could not be opened, or not read to the end if `opened`.
    fn failed(&mut self, dir: Self::Dir, issue: Issue, opened: bool);
}

/// Only counts entries.
#[derive(Default)]
pub(crate) struct Counter {
    pub files: u64,
    pub bytes: u128,
    pub issues: u64,
    pub reparse: u64,
    pub first_file: Option<Instant>,
    pub first_issue: Option<String>,
}

impl Counter {
    fn issue(&mut self, message: impl FnOnce() -> String) {
        self.issues += 1;
        self.first_issue.get_or_insert_with(message);
    }

    pub(crate) fn merge(&mut self, other: &mut Self) {
        self.files += other.files;
        self.bytes += other.bytes;
        self.issues += other.issues;
        self.reparse += other.reparse;
        self.first_file = self.first_file.into_iter().chain(other.first_file).min();
        if self.first_issue.is_none() {
            self.first_issue = other.first_issue.take();
        }
    }
}

impl Sink for &mut Counter {
    type Dir = ();

    fn list(&mut self, (): (), listing: Listing<'_>, folders: &mut Folders<()>) -> bool {
        for entry in listing {
            if !entry.directory {
                self.first_file.get_or_insert_with(Instant::now);
                self.files += 1;
                match u64::try_from(entry.len) {
                    Ok(len) => self.bytes += u128::from(len),
                    Err(_) => self.issue(|| "negative file length".into()),
                }
            } else if entry.reparse {
                self.reparse += 1;
                self.issue(|| "directory reparse point skipped".into());
            } else {
                folders.push(entry.name, ());
            }
        }
        true
    }

    fn sealed(&mut self, (): ()) {}

    fn failed(&mut self, (): (), issue: Issue, opened: bool) {
        if issue == Issue::REPARSE {
            self.reparse += 1;
        }
        self.issue(|| {
            let action = if opened {
                "directory enumeration"
            } else {
                "opening a child directory"
            };
            let code = issue.os_code.map_or_else(String::new, |code| {
                format!(": {}", io::Error::from_raw_os_error(code))
            });
            format!("{action}{code}")
        });
    }
}

/// Subfolders reported by a [`Sink`].
pub(crate) struct Folders<D> {
    names: Vec<u16>,
    found: Vec<(u32, u32, D)>,
}

impl<D> Folders<D> {
    pub(crate) fn new() -> Self {
        Self {
            names: Vec::new(),
            found: Vec::new(),
        }
    }

    pub(crate) fn push(&mut self, name: &[u16], dir: D) {
        self.found
            .push((self.names.len() as u32, name.len() as u32, dir));
        self.names.extend_from_slice(name);
    }
}

/// What the workers saw, independent of the sink.
#[derive(Default, Debug)]
pub(crate) struct Tally {
    pub queries: u64,
    pub directories: u64,
    /// Folders taken over from another worker.
    pub delegated: u64,
    pub workers_used: usize,
    /// Longest queue of folders waiting at one worker.
    pub max_queued: usize,
}

impl Tally {
    fn merge(&mut self, other: Self) {
        self.queries += other.queries;
        self.directories += other.directories;
        self.delegated += other.delegated;
        self.workers_used += other.workers_used;
        self.max_queued = self.max_queued.max(other.max_queued);
    }
}

/// Folder names of one block and the open folder they belong to.
struct Siblings {
    parent: Arc<Directory>,
    names: Vec<u16>,
}

enum Job<D> {
    /// A folder opened by the caller.
    Root(Directory, D),
    Child(Arc<Siblings>, u32, u32, D),
}

#[repr(align(64))]
struct Queue<D>(Mutex<Vec<Job<D>>>);

struct Pool<'a, D> {
    queues: Box<[Queue<D>]>,
    /// Folders queued or being read.
    pending: AtomicUsize,
    idle: AtomicUsize,
    nap: Mutex<()>,
    wake: Condvar,
    stop: AtomicBool,
    cancelled: &'a AtomicBool,
    opens: Gate,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}

/// Releases a finished folder even if its worker panics.
struct Active<'a, 'b, D>(&'a Pool<'b, D>);

impl<D> Drop for Active<'_, '_, D> {
    fn drop(&mut self) {
        if self.0.pending.fetch_sub(1, Ordering::AcqRel) == 1 {
            drop(lock(&self.0.nap));
            self.0.wake.notify_all();
        }
    }
}

impl<'a, D: Copy + Send> Pool<'a, D> {
    fn new(roots: Vec<(Directory, D)>, workers: usize, cancelled: &'a AtomicBool) -> Self {
        let pending = AtomicUsize::new(roots.len());
        let mut queues: Vec<Vec<Job<D>>> = (0..workers).map(|_| Vec::new()).collect();
        for (index, (directory, dir)) in roots.into_iter().enumerate() {
            queues[index % workers].push(Job::Root(directory, dir));
        }
        Self {
            queues: queues.into_iter().map(|q| Queue(Mutex::new(q))).collect(),
            pending,
            idle: AtomicUsize::new(0),
            nap: Mutex::new(()),
            wake: Condvar::new(),
            stop: AtomicBool::new(false),
            cancelled,
            opens: Gate::new(workers),
        }
    }

    fn stopped(&self) -> bool {
        self.stop.load(Ordering::Relaxed) || self.cancelled.load(Ordering::Relaxed)
    }

    /// Queues folders so that the first one is visited next.
    fn publish(&self, me: usize, jobs: impl ExactSizeIterator<Item = Job<D>>, tally: &mut Tally) {
        self.pending.fetch_add(jobs.len(), Ordering::AcqRel);
        self.keep(me, jobs, tally);
    }

    fn keep(&self, me: usize, jobs: impl Iterator<Item = Job<D>>, tally: &mut Tally) {
        let queued = {
            let mut queue = lock(&self.queues[me].0);
            queue.extend(jobs);
            queue.len()
        };
        tally.max_queued = tally.max_queued.max(queued);
        // Pairs with the increment in `rest`: either this sees the sleeper or
        // the sleeper sees the queued folders.
        fence(Ordering::SeqCst);
        if queued > 0 && self.idle.load(Ordering::Relaxed) > 0 {
            drop(lock(&self.nap));
            self.wake.notify_one();
        }
    }

    fn steal(&self, me: usize, tally: &mut Tally) -> Option<Job<D>> {
        let workers = self.queues.len();
        for step in 1..workers {
            let Ok(mut queue) = self.queues[(me + step) % workers].0.try_lock() else {
                continue;
            };
            let take = queue.len().div_ceil(2);
            if take == 0 {
                continue;
            }
            // The oldest folders are the closest to the root and hold the most.
            let mut taken: Vec<_> = queue.drain(..take).collect();
            drop(queue);
            tally.delegated += take as u64;
            let job = taken.pop();
            if !taken.is_empty() {
                self.keep(me, taken.into_iter(), tally);
            }
            return job;
        }
        None
    }

    /// Next folder for worker `me`, or `None` when the walk is over.
    fn take(&self, me: usize, tally: &mut Tally) -> Option<(Active<'_, 'a, D>, Job<D>)> {
        let mut misses = 0;
        loop {
            if self.stopped() {
                return None;
            }
            let own = lock(&self.queues[me].0).pop();
            if let Some(job) = own.or_else(|| self.steal(me, tally)) {
                return Some((Active(self), job));
            }
            if self.pending.load(Ordering::Acquire) == 0 {
                return None;
            }
            misses += 1;
            match misses {
                0..32 => std::hint::spin_loop(),
                32..64 => std::thread::yield_now(),
                _ => self.rest(),
            }
        }
    }

    fn rest(&self) {
        let guard = lock(&self.nap);
        self.idle.fetch_add(1, Ordering::Relaxed);
        fence(Ordering::SeqCst);
        let work = self.pending.load(Ordering::Acquire) == 0
            || self.queues.iter().any(|queue| !lock(&queue.0).is_empty());
        if !work && !self.stopped() {
            let _ = self.wake.wait_timeout(guard, NAP);
        }
        self.idle.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Limits simultaneous folder opens when that helps.
///
/// On a cached volume a crowd of openers fights over a few kernel locks. On a
/// cold one the same crowd keeps the drive busy. The gate cannot know which
/// case it sees, so now and then it times both settings and keeps the better.
struct Gate {
    workers: usize,
    limit: AtomicUsize,
    inside: Mutex<usize>,
    free: Condvar,
    opened: AtomicU64,
    trial: Mutex<Trial>,
}

struct Trial {
    since: Instant,
    opened: u64,
    /// Folders per second with the narrow gate, once measured.
    narrow: Option<f64>,
    settled: bool,
}

const TRIAL: Duration = Duration::from_millis(15);
const SETTLED: Duration = Duration::from_millis(400);

impl Gate {
    fn new(workers: usize) -> Self {
        Self {
            workers,
            limit: AtomicUsize::new(workers.min(CROWDED_OPENS)),
            inside: Mutex::new(0),
            free: Condvar::new(),
            opened: AtomicU64::new(0),
            trial: Mutex::new(Trial {
                since: Instant::now(),
                opened: 0,
                narrow: None,
                settled: false,
            }),
        }
    }

    fn pass<R>(&self, open: impl FnOnce() -> R) -> R {
        if self.workers <= CROWDED_OPENS {
            return open();
        }
        {
            let mut inside = lock(&self.inside);
            while *inside >= self.limit.load(Ordering::Relaxed) {
                inside = self
                    .free
                    .wait(inside)
                    .unwrap_or_else(|error| error.into_inner());
            }
            *inside += 1;
        }
        let result = open();
        *lock(&self.inside) -= 1;
        self.free.notify_one();
        // A clock read per folder would be wasted, so look every few folders.
        let opened = self.opened.fetch_add(1, Ordering::Relaxed) + 1;
        if opened.is_multiple_of(32)
            && let Ok(mut trial) = self.trial.try_lock()
        {
            self.judge(&mut trial, opened, Instant::now());
        }
        result
    }

    fn judge(&self, trial: &mut Trial, opened: u64, now: Instant) {
        let span = now.saturating_duration_since(trial.since);
        if span < if trial.settled { SETTLED } else { TRIAL } {
            return;
        }
        let rate = (opened - trial.opened) as f64 / span.as_secs_f64();
        let limit = match (trial.settled, trial.narrow.take()) {
            (true, _) => {
                trial.settled = false;
                CROWDED_OPENS
            }
            (false, None) => {
                trial.narrow = Some(rate);
                self.workers
            }
            (false, Some(narrow)) => {
                trial.settled = true;
                if rate > narrow {
                    self.workers
                } else {
                    CROWDED_OPENS
                }
            }
        };
        trial.since = now;
        trial.opened = opened;
        if self.limit.swap(limit, Ordering::Relaxed) < limit {
            drop(lock(&self.inside));
            self.free.notify_all();
        }
    }
}

fn read<S: Sink>(
    pool: &Pool<'_, S::Dir>,
    me: usize,
    directory: Directory,
    dir: S::Dir,
    cursor: &mut Cursor,
    sink: &mut S,
    tally: &mut Tally,
) {
    tally.directories += 1;
    let directory = Arc::new(directory);
    cursor.reset();
    let mut folders = Folders::new();
    loop {
        if pool.stopped() {
            return;
        }
        let listing = match cursor.fill(&directory, &mut tally.queries) {
            Ok(Some(listing)) => listing,
            Ok(None) => return sink.sealed(dir),
            Err(error) => return sink.failed(dir, Issue::from_io(&error), true),
        };
        let damaged = listing.damaged;
        if !sink.list(dir, listing, &mut folders) {
            pool.stop.store(true, Ordering::Relaxed);
            return;
        }
        if !folders.found.is_empty() {
            let block = Arc::new(Siblings {
                parent: Arc::clone(&directory),
                names: std::mem::take(&mut folders.names),
            });
            let jobs = folders.found.drain(..).rev();
            pool.publish(
                me,
                jobs.map(|(at, len, dir)| Job::Child(Arc::clone(&block), at, len, dir)),
                tally,
            );
        }
        if damaged {
            let error = io::Error::new(io::ErrorKind::InvalidData, "invalid directory record");
            return sink.failed(dir, Issue::from_io(&error), true);
        }
    }
}

fn work<S: Sink>(pool: &Pool<'_, S::Dir>, me: usize, sink: &mut S) -> Tally {
    let mut tally = Tally::default();
    let mut cursor = Cursor::new();
    while let Some((_active, job)) = pool.take(me, &mut tally) {
        tally.workers_used = 1;
        let (directory, dir) = match job {
            Job::Root(directory, dir) => (directory, dir),
            Job::Child(block, at, len, dir) => {
                let name = &block.names[at as usize..][..len as usize];
                let opened = pool.opens.pass(|| block.parent.child(name));
                let issue = match opened {
                    Ok(OpenDirectory::Ready(directory)) => Ok(directory),
                    Ok(OpenDirectory::Reparse) => Err(Issue::REPARSE),
                    Err(error) => Err(Issue::from_io(&error)),
                };
                match issue {
                    Ok(directory) => (directory, dir),
                    Err(issue) => {
                        sink.failed(dir, issue, false);
                        continue;
                    }
                }
            }
        };
        read(pool, me, directory, dir, &mut cursor, sink, &mut tally);
    }
    tally
}

/// Visits everything below `roots` with one thread per sink. `meanwhile` runs
/// on the calling thread. It must return once the given flag is set, which
/// happens after the last worker is done.
pub(crate) fn walk<S: Sink + Send>(
    roots: Vec<(Directory, S::Dir)>,
    sinks: Vec<S>,
    cancelled: &AtomicBool,
    meanwhile: impl FnOnce(&Done),
) -> Tally {
    assert!(!sinks.is_empty());
    let pool = Pool::new(roots, sinks.len(), cancelled);
    let done = Done::new(sinks.len());
    let total = Mutex::new(Tally::default());
    std::thread::scope(|scope| {
        for (me, sink) in sinks.into_iter().enumerate() {
            let (pool, total, done) = (&pool, &total, &done);
            let run = move || {
                let _leave = Leave(done);
                // Dropped before the worker is counted out, so a sink can
                // still publish what it holds.
                let mut sink = sink;
                let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    work(pool, me, &mut sink)
                }));
                if let Ok(tally) = outcome {
                    lock(total).merge(tally);
                }
            };
            if std::thread::Builder::new()
                .name(format!("disk-scan-{me}"))
                .spawn_scoped(scope, run)
                .is_err()
            {
                // Its queue is served by the remaining workers. The closure
                // was dropped without running, so count it out here.
                drop(Leave(done));
            }
        }
        meanwhile(&done);
    });
    total
        .into_inner()
        .unwrap_or_else(|error| error.into_inner())
}

/// Counts running workers and lets the caller wait for the last one.
pub(crate) struct Done {
    left: Mutex<usize>,
    changed: Condvar,
}

struct Leave<'a>(&'a Done);

impl Drop for Leave<'_> {
    fn drop(&mut self) {
        let mut left = lock(&self.0.left);
        *left -= 1;
        if *left == 0 {
            self.0.changed.notify_all();
        }
    }
}

impl Done {
    fn new(workers: usize) -> Self {
        Self {
            left: Mutex::new(workers),
            changed: Condvar::new(),
        }
    }

    /// Waits up to `time` and reports whether all workers are done.
    pub(crate) fn wait(&self, time: Duration) -> bool {
        let left = lock(&self.left);
        if *left == 0 {
            return true;
        }
        let (left, _) = self
            .changed
            .wait_timeout(left, time)
            .unwrap_or_else(|error| error.into_inner());
        *left == 0
    }
}
