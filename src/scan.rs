//! Per-generation scan state and a background scan session.
//!
//! Scan workers store entries in the tree's arena themselves and post finished
//! groups of siblings to an inbox. The session thread links those groups under
//! the data lock, so the lock is held for a moment per folder, not per file.

use crate::tree::{Arena, FileMeta, Found, NodeId, Siblings, Space, Tree, unix_seconds};
use crate::walk::{Done, Folders, Sink, Tally, walk};
use crate::windows::{Directory, Listing};
use std::fmt;
use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// How often finished groups are linked into the shared tree.
const SESSION_POLL: Duration = Duration::from_millis(5);
const FINALIZE_INTERVAL: Duration = Duration::from_millis(50);
const MAX_FINALIZE_INTERVAL: Duration = Duration::from_millis(400);
const SLOW_FINALIZE: Duration = Duration::from_millis(8);
const FAST_FINALIZE: Duration = Duration::from_millis(2);
/// Groups linked in one go. The interface may take the lock in between.
const APPLY_CHUNK: usize = 4096;

static NEXT_SCAN_ID: AtomicU64 = AtomicU64::new(1);

/// Identifier of one scan generation.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Debug)]
pub(crate) struct ScanId(u64);

impl ScanId {
    /// Allocates a new global generation identifier starting at 1.
    pub(crate) fn next() -> Self {
        Self(NEXT_SCAN_ID.fetch_add(1, Ordering::Relaxed))
    }

    #[allow(dead_code)] // Part of the scan API used by tests.
    pub(crate) fn value(self) -> u64 {
        self.0
    }
}

impl fmt::Display for ScanId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "scan-{}", self.0)
    }
}

/// Final status carried by the single terminal record of a scan.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum TerminalStatus {
    Complete,
    Partial,
    Canceled,
    RootFailed,
}

impl TerminalStatus {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Complete => tr!("Finished"),
            Self::Partial => tr!("Finished with skipped items"),
            Self::Canceled => tr!("Canceled"),
            Self::RootFailed => tr!("Failed"),
        }
    }
}

/// The record that closes a scan stream.
#[derive(Clone, PartialEq, Eq, Debug)]
pub(crate) struct Terminal {
    pub(crate) generation: ScanId,
    pub(crate) status: TerminalStatus,
    pub(crate) reason: Option<String>,
}

/// Classification of a coverage gap.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum IssueKind {
    Reparse,
    AccessDenied,
    NotFound,
    UnknownSize,
    NodeLimit,
    Mft,
    Io,
}

impl IssueKind {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Reparse => tr!("reparse point"),
            Self::AccessDenied => tr!("access denied"),
            Self::NotFound => tr!("the entry disappeared"),
            Self::NodeLimit => tr!("entry limit"),
            Self::UnknownSize => tr!("size unknown"),
            Self::Mft => tr!("incomplete MFT read"),
            Self::Io => tr!("read error"),
        }
    }
}

/// A coverage issue produced by the scanner.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct Issue {
    pub(crate) kind: IssueKind,
    pub(crate) os_code: Option<i32>,
}

impl Issue {
    pub(crate) const REPARSE: Self = Self {
        kind: IssueKind::Reparse,
        os_code: None,
    };

    pub(crate) fn from_io(error: &io::Error) -> Self {
        let kind = match error.kind() {
            io::ErrorKind::PermissionDenied => IssueKind::AccessDenied,
            io::ErrorKind::NotFound => IssueKind::NotFound,
            _ => IssueKind::Io,
        };
        Self {
            kind,
            os_code: error.raw_os_error(),
        }
    }
}

/// A coverage issue attached to a tree node.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct CoverageIssue {
    pub(crate) node: NodeId,
    pub(crate) kind: IssueKind,
    pub(crate) os_code: Option<i32>,
}

/// Lifecycle phase of one scan generation.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum ScanPhase {
    Scanning,
    Cancelling,
    Complete,
    Partial,
    Canceled,
    RootFailed,
}

impl ScanPhase {
    pub(crate) fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Complete | Self::Partial | Self::Canceled | Self::RootFailed
        )
    }
}

impl From<TerminalStatus> for ScanPhase {
    fn from(status: TerminalStatus) -> Self {
        match status {
            TerminalStatus::Complete => Self::Complete,
            TerminalStatus::Partial => Self::Partial,
            TerminalStatus::Canceled => Self::Canceled,
            TerminalStatus::RootFailed => Self::RootFailed,
        }
    }
}

/// Changes prepared by scan workers. Groups keep the order in which they were
/// posted, so a folder is always linked before its contents.
#[derive(Default, Debug)]
pub(crate) struct Batch {
    pub(crate) groups: Vec<Siblings>,
    pub(crate) special: Vec<(NodeId, u64)>,
    pub(crate) issues: Vec<CoverageIssue>,
}

/// A message delivered to the scan state.
#[derive(Debug)]
pub(crate) enum Message {
    /// Scans link finished groups directly instead.
    #[cfg(test)]
    Change {
        generation: ScanId,
        batch: Batch,
    },
    Terminal(Terminal),
}

/// Stages of an MFT scan in milliseconds. The builder either waits for data
/// from the disk or adds records to the tree.
#[derive(Clone, Copy)]
pub(crate) struct MftStages {
    pub(crate) open: f64,
    pub(crate) first: f64,
    pub(crate) wait: f64,
    pub(crate) build: f64,
}

/// Complete observable state of one scan generation.
pub(crate) struct ScanData {
    pub(crate) generation: ScanId,
    pub(crate) tree: Tree,
    pub(crate) issues: Vec<CoverageIssue>,
    pub(crate) phase: ScanPhase,
    pub(crate) reason: Option<String>,
    pub(crate) files: u64,
    pub(crate) directories: u64,
    pub(crate) known_bytes: u128,
    pub(crate) revision: u64,
    pub(crate) terminal: Option<Terminal>,
    pub(crate) elapsed_ms: Option<f64>,
    pub(crate) apply_ms: f64,
    /// Time the scanner waited for readers, such as the window, to let go.
    pub(crate) blocked_ms: f64,
    pub(crate) finalize_ms: f64,
    pub(crate) finalize_count: u64,
    pub(crate) drain_ms: f64,
    pub(crate) join_ms: f64,
    pub(crate) batches: u64,
    pub(crate) started: Instant,
    pub(crate) mft: bool,
    pub(crate) mft_progress: u8,
    /// Time of the scan when it was opened from a file.
    pub(crate) saved: Option<u32>,
    /// Windows is still preparing the volume for reading the MFT.
    pub(crate) mft_opening: bool,
    /// Where the time of a finished MFT scan went.
    pub(crate) mft_stages: Option<MftStages>,
    pub(crate) fallback: Option<String>,
    pub(crate) ram: Option<crate::ram::Probe>,
}

impl ScanData {
    pub(crate) fn new(generation: ScanId) -> Self {
        Self::with_tree(generation, Tree::new())
    }

    fn with_tree(generation: ScanId, tree: Tree) -> Self {
        Self {
            generation,
            tree,
            issues: Vec::new(),
            phase: ScanPhase::Scanning,
            reason: None,
            files: 0,
            directories: 1,
            known_bytes: 0,
            revision: 0,
            terminal: None,
            elapsed_ms: None,
            apply_ms: 0.0,
            blocked_ms: 0.0,
            finalize_ms: 0.0,
            finalize_count: 0,
            drain_ms: 0.0,
            join_ms: 0.0,
            batches: 0,
            started: Instant::now(),
            mft: false,
            mft_progress: 0,
            saved: None,
            mft_opening: false,
            mft_stages: None,
            fallback: None,
            ram: None,
        }
    }

    pub(crate) fn publish_mft(&mut self) {
        self.mft = true;
        let stats = self.tree.dir_stats(self.tree.root()).unwrap_or_default();
        self.files = stats.files;
        self.directories = stats.folders + 1;
        self.known_bytes = stats.bytes;
        self.revision += 1;
        self.trace_ram(None);
    }

    pub(crate) fn memory(&self) -> crate::ram::Scan {
        let (nodes, nodes_cap, names, names_cap) = self.tree.buffer_bytes();
        crate::ram::Scan {
            id: self.generation.value(),
            phase: match self.phase {
                ScanPhase::Scanning => "scanning",
                ScanPhase::Cancelling => "cancelling",
                other => crate::profile::status_label(other),
            },
            files: self.files,
            dirs: self.directories,
            nodes,
            nodes_cap,
            names,
            names_cap,
            auxiliary: self.tree.pending_bytes()
                + self.issues.capacity() * size_of::<CoverageIssue>(),
        }
    }

    fn trace_ram(&mut self, event: Option<&'static str>) {
        if self.ram.is_some() {
            let snapshot = self.memory();
            if let Some(probe) = &mut self.ram {
                probe.record(snapshot, event);
            }
        }
    }

    /// Elapsed time since this scan data was created, in milliseconds.
    pub(crate) fn elapsed_ms_now(&self) -> f64 {
        self.started.elapsed().as_secs_f64() * 1000.0
    }

    /// Applies a message only when it belongs to this generation and arrives
    /// before the terminal. Returns whether the message was applied.
    ///
    /// Change messages update the tree without recomputing aggregates; callers
    /// refresh them with [`Tree::finalize`] when needed. The terminal always
    /// finalizes the tree before resolving the final status.
    pub(crate) fn accept(&mut self, message: Message) -> bool {
        match message {
            #[cfg(test)]
            Message::Change { generation, batch } => {
                if generation != self.generation || self.terminal.is_some() {
                    return false;
                }
                self.apply(batch);
                true
            }
            Message::Terminal(mut terminal) => {
                if terminal.generation != self.generation || self.terminal.is_some() {
                    return false;
                }
                if terminal.status == TerminalStatus::Canceled {
                    self.tree.mark_gap(self.tree.root());
                }
                self.trace_ram(Some("finalize"));
                let finalized = Instant::now();
                self.tree.finalize();
                self.record_finalize(finalized.elapsed());
                let status = match terminal.status {
                    TerminalStatus::RootFailed => TerminalStatus::RootFailed,
                    TerminalStatus::Canceled => TerminalStatus::Canceled,
                    TerminalStatus::Partial => TerminalStatus::Partial,
                    TerminalStatus::Complete => {
                        let root_incomplete = self.tree.total(self.tree.root()).incomplete;
                        if self.issues.is_empty() && !root_incomplete {
                            TerminalStatus::Complete
                        } else {
                            TerminalStatus::Partial
                        }
                    }
                };
                terminal.status = status;
                self.phase = ScanPhase::from(status);
                self.reason = terminal.reason.clone();
                self.terminal = Some(terminal);
                self.elapsed_ms = Some(self.elapsed_ms_now());
                self.trace_ram(Some("terminal"));
                self.revision += 1;
                true
            }
        }
    }

    /// Replaces one folder with a newer scan of the same folder, made in a
    /// [`Tree::fork`] of this tree.
    #[cfg_attr(not(feature = "gui"), allow(dead_code))]
    fn apply_branch(&mut self, node: NodeId, fresh: &mut ScanData) -> bool {
        let root = fresh.tree.root();
        let tree = std::mem::replace(&mut fresh.tree, Tree::new());
        if !self.tree.graft(node, tree) {
            return false;
        }
        self.issues.retain(|issue| issue.node != node);
        self.drop_detached_issues();
        self.issues
            .extend(fresh.issues.iter().map(|issue| CoverageIssue {
                node: if issue.node == root { node } else { issue.node },
                ..*issue
            }));
        self.recount();
        true
    }

    /// Follows a rename made on the disk.
    #[cfg(feature = "gui")]
    pub(crate) fn rename_entry(&mut self, id: NodeId, name: &[u16]) -> bool {
        let done = self.tree.rename(id, name);
        self.revision += u64::from(done);
        done
    }

    /// Forgets entries that were removed from the disk.
    #[cfg_attr(not(feature = "gui"), allow(dead_code))]
    pub(crate) fn remove_entries(&mut self, ids: &[NodeId]) {
        self.tree.detach(ids);
        self.drop_detached_issues();
        self.recount();
    }

    fn drop_detached_issues(&mut self) {
        let tree = &self.tree;
        self.issues.retain(|issue| tree.attached(issue.node));
    }

    pub(crate) fn recount(&mut self) {
        let root = self.tree.root();
        let stats = self.tree.dir_stats(root).unwrap_or_default();
        self.files = stats.files;
        self.directories = stats.folders + 1;
        self.known_bytes = stats.bytes;
        if matches!(self.phase, ScanPhase::Complete | ScanPhase::Partial) {
            self.phase = if self.issues.is_empty() && !self.tree.total(root).incomplete {
                ScanPhase::Complete
            } else {
                ScanPhase::Partial
            };
        }
        self.revision += 1;
    }

    /// Requests cancellation. Only `Scanning` transitions to `Cancelling`.
    pub(crate) fn request_cancel(&mut self) {
        if self.terminal.is_some() {
            return;
        }
        if self.phase == ScanPhase::Scanning {
            self.phase = ScanPhase::Cancelling;
            self.revision += 1;
        }
    }

    fn record_finalize(&mut self, took: Duration) {
        self.finalize_ms += took.as_secs_f64() * 1000.0;
        self.finalize_count += 1;
    }

    /// Links prepared groups into the tree.
    fn apply(&mut self, mut batch: Batch) {
        let started = Instant::now();
        self.link(&batch.groups);
        self.tree.commit_special(std::mem::take(&mut batch.special));
        self.issues.append(&mut batch.issues);
        self.batches += 1;
        self.apply_ms += started.elapsed().as_secs_f64() * 1000.0;
        self.trace_ram(None);
        self.revision += 1;
    }

    fn link(&mut self, groups: &[Siblings]) {
        for group in groups {
            let (files, folders, bytes) = group.counts();
            self.files += u64::from(files);
            self.directories += u64::from(folders);
            self.known_bytes += bytes;
            self.tree.commit(*group);
        }
    }
}

/// Accepts messages for one current scan generation.
#[allow(dead_code)] // Part of the scan API used by tests.
pub(crate) struct ScanController {
    data: ScanData,
}

#[allow(dead_code)] // Part of the scan API used by tests.
impl ScanController {
    pub(crate) fn new(generation: ScanId) -> Self {
        Self {
            data: ScanData::new(generation),
        }
    }

    pub(crate) fn accept(&mut self, message: Message) -> bool {
        self.data.accept(message)
    }

    pub(crate) fn cancel(&mut self) {
        self.data.request_cancel();
    }

    pub(crate) fn data(&self) -> &ScanData {
        &self.data
    }
}

/// Per-worker writer of tree records.
struct TreeSink<'a> {
    arena: Arc<Arena>,
    inbox: &'a Mutex<Batch>,
    /// Newest group of the folder being read, not posted yet.
    held: Option<Siblings>,
    /// Last child stored for the folder being read.
    tail: Option<NodeId>,
    special: Vec<(NodeId, u64)>,
    issues: Vec<CoverageIssue>,
}

impl<'a> TreeSink<'a> {
    fn new(arena: Arc<Arena>, inbox: &'a Mutex<Batch>) -> Self {
        Self {
            arena,
            inbox,
            held: None,
            tail: None,
            special: Vec::new(),
            issues: Vec::new(),
        }
    }

    /// Hands everything prepared so far to the session thread.
    fn post(&mut self) {
        let mut inbox = lock_inbox(self.inbox);
        inbox.groups.extend(self.held.take());
        inbox.special.append(&mut self.special);
        inbox.issues.append(&mut self.issues);
    }

    fn close(&mut self, dir: NodeId, change: impl FnOnce(&mut Siblings)) {
        change(self.held.get_or_insert_with(|| Siblings::none(dir)));
        self.tail = None;
        self.post();
    }

    fn issue(&mut self, node: NodeId, issue: Issue) {
        self.issues.push(CoverageIssue {
            node,
            kind: issue.kind,
            os_code: issue.os_code,
        });
    }
}

impl Sink for TreeSink<'_> {
    type Dir = NodeId;

    fn list(&mut self, dir: NodeId, listing: Listing<'_>, folders: &mut Folders<NodeId>) -> bool {
        if listing.len() == 0 {
            return true;
        }
        let Some(claim) = self.arena.claim(listing.len(), listing.units) else {
            self.issue(
                dir,
                Issue {
                    kind: IssueKind::NodeLimit,
                    os_code: None,
                },
            );
            self.close(dir, |group| group.gap = true);
            return false;
        };
        let first = claim.id(0).index();
        let issues = &mut self.issues;
        let entries = listing.enumerate().map(|(index, entry)| {
            let id = || NodeId::at(first + index);
            let mut skip = |kind| {
                issues.push(CoverageIssue {
                    node: id(),
                    kind,
                    os_code: None,
                });
            };
            if entry.directory {
                if entry.reparse {
                    skip(IssueKind::Reparse);
                } else {
                    folders.push(entry.name, id());
                }
                return Found {
                    name: entry.name,
                    folder: true,
                    bytes: None,
                    meta: FileMeta {
                        attributes: entry.attributes,
                        ..FileMeta::default()
                    },
                };
            }
            let bytes = u64::try_from(entry.len).ok();
            if bytes.is_none() {
                skip(IssueKind::UnknownSize);
            }
            Found {
                name: entry.name,
                folder: false,
                bytes,
                meta: FileMeta {
                    attributes: entry.attributes,
                    modified: unix_seconds(entry.written),
                    space: Space::new(u64::try_from(entry.allocated).ok()),
                },
            }
        });
        let mut group = claim.fill(dir, entries, &mut self.special);
        group.previous = self.tail;
        self.tail = group.last();
        if let Some(earlier) = self.held.replace(group) {
            lock_inbox(self.inbox).groups.push(earlier);
        }
        // Another worker may visit a subfolder at once, so its record has to
        // be posted first.
        if group.counts().1 > 0 {
            self.post();
        }
        true
    }

    fn sealed(&mut self, dir: NodeId) {
        self.close(dir, |group| group.sealed = true);
    }

    fn failed(&mut self, dir: NodeId, issue: Issue, opened: bool) {
        self.issue(dir, issue);
        // A folder that never opened stays unsealed, which already marks it.
        self.close(dir, |group| group.gap = opened);
    }
}

impl Drop for TreeSink<'_> {
    /// Keeps entries read before a cancellation.
    fn drop(&mut self) {
        self.post();
    }
}

fn lock_inbox(inbox: &Mutex<Batch>) -> MutexGuard<'_, Batch> {
    inbox.lock().unwrap_or_else(|error| error.into_inner())
}

/// Background scan session for the UI.
pub(crate) struct ScanSession {
    generation: ScanId,
    data: Arc<SharedData>,
    cancelled: Arc<AtomicBool>,
    handle: Mutex<Option<JoinHandle<()>>>,
}

impl ScanSession {
    /// Starts a scan in the background and returns immediately.
    pub(crate) fn start(root: PathBuf, workers: usize) -> Self {
        Self::start_one(root, workers, false)
    }

    pub(crate) fn start_one(root: PathBuf, workers: usize, prefer_mft: bool) -> Self {
        Self::spawn(Tree::new(), move |data, cancelled| {
            if !(prefer_mft && try_mft(&root, data, cancelled)) {
                run_session(root, workers, data, cancelled);
            }
        })
    }

    /// Reads a stored scan in the background instead of a disk.
    #[cfg(feature = "gui")]
    pub(crate) fn open_saved(path: PathBuf) -> Self {
        Self::spawn(Tree::new(), move |data, cancelled| {
            match crate::archive::load(&path, data, cancelled) {
                Ok(header) => {
                    {
                        // Known before the result counts as finished.
                        let mut data = write_data(data);
                        data.mft = header.mft;
                        data.saved = Some(header.when);
                    }
                    finish(data, TerminalStatus::Complete, None);
                    let mut data = write_data(data);
                    data.elapsed_ms = Some(header.elapsed_ms);
                    data.revision += 1;
                }
                Err(_) if cancelled.load(Ordering::Relaxed) => {
                    finish(data, TerminalStatus::Canceled, None);
                }
                Err(error) => finish(
                    data,
                    TerminalStatus::RootFailed,
                    Some(tr!("Could not open the scan: {0}", error)),
                ),
            }
        })
    }

    fn spawn(tree: Tree, run: impl FnOnce(&SharedData, &AtomicBool) + Send + 'static) -> Self {
        let generation = ScanId::next();
        let data = Arc::new(RwLock::new(ScanData::with_tree(generation, tree)));
        let cancelled = Arc::new(AtomicBool::new(false));
        let thread_data = Arc::clone(&data);
        let thread_cancelled = Arc::clone(&cancelled);
        let handle = thread::Builder::new()
            .name("disk-scan".into())
            .spawn(move || {
                crate::windows::hurry_this_thread();
                run(&thread_data, &thread_cancelled);
                crate::wake::notify();
            });
        if let Err(error) = &handle {
            finish(&data, TerminalStatus::RootFailed, Some(error.to_string()));
        }
        Self {
            generation,
            data,
            cancelled,
            handle: Mutex::new(handle.ok()),
        }
    }

    /// Starts one scan generation over several roots (e.g. all local drives).
    /// Each opened root becomes a directory child of the synthetic root, named after
    /// the root path display string (e.g. "C:\\"). Roots that fail to open become
    /// skipped directory children with a coverage issue. If no root opens, the scan
    /// ends with a single RootFailed terminal and an empty tree (only the root).
    pub(crate) fn start_roots(roots: Vec<PathBuf>, workers: usize) -> Self {
        Self::spawn(Tree::new(), move |data, cancelled| {
            run_roots(roots, workers, data, cancelled);
        })
    }

    pub(crate) fn generation(&self) -> ScanId {
        self.generation
    }

    pub(crate) fn data(&self) -> Arc<SharedData> {
        Arc::clone(&self.data)
    }

    /// Requests cancellation. Idempotent and has no effect after the terminal.
    pub(crate) fn cancel(&self) {
        self.cancelled.store(true, Ordering::Relaxed);
        let mut data = write_data(&self.data);
        data.request_cancel();
    }

    #[allow(dead_code)] // Part of the scan API used by tests.
    pub(crate) fn is_finished(&self) -> bool {
        read_data(&self.data).phase.is_terminal()
    }

    /// Blocks until the background scan has completed; safe to call repeatedly.
    pub(crate) fn wait(&self) {
        let mut guard = self
            .handle
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if let Some(handle) = guard.take() {
            let _ = handle.join();
        }
    }
}

/// Background rescan of one folder inside a finished result.
#[cfg_attr(not(feature = "gui"), allow(dead_code))]
pub(crate) struct BranchRefresh {
    session: Arc<ScanSession>,
    result: Arc<Mutex<Option<Result<(), String>>>>,
}

#[cfg_attr(not(feature = "gui"), allow(dead_code))]
impl BranchRefresh {
    pub(crate) fn start(
        target: Arc<SharedData>,
        node: NodeId,
        path: PathBuf,
        workers: usize,
    ) -> Self {
        // The new records go next to the old ones, so adopting them later only
        // relinks one folder.
        let tree = read_data(&target).tree.fork();
        let root = path.clone();
        let session = Arc::new(match tree {
            Some(tree) => ScanSession::spawn(tree, move |data, cancelled| {
                run_session(root, workers, data, cancelled);
            }),
            None => ScanSession::start(root, workers),
        });
        let result = Arc::new(Mutex::new(None));
        let (job, slot) = (Arc::clone(&session), Arc::clone(&result));
        let run = move || {
            job.wait();
            crate::windows::hurry_this_thread();
            let fresh = job.data();
            let mut fresh = write_data(&fresh);
            let phase = fresh.phase;
            let outcome = match phase {
                ScanPhase::Canceled => Err(tr!("Refreshing the folder was canceled.").to_owned()),
                ScanPhase::RootFailed => match std::fs::symlink_metadata(&path) {
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {
                        write_data(&target).remove_entries(&[node]);
                        Ok(())
                    }
                    _ => Err(tr!(
                        "Could not refresh the folder: {0}",
                        fresh.reason.as_deref().unwrap_or(tr!("read error"))
                    )),
                },
                _ if write_data(&target).apply_branch(node, &mut fresh) => Ok(()),
                _ => Err(tr!("The folder is no longer part of the scan.").to_owned()),
            };
            *slot.lock().unwrap_or_else(|error| error.into_inner()) = Some(outcome);
            crate::wake::notify();
        };
        if thread::Builder::new()
            .name("disk-refresh".into())
            .spawn(run)
            .is_err()
        {
            session.cancel();
            *result.lock().unwrap_or_else(|error| error.into_inner()) =
                Some(Err(tr!("Could not start refreshing.").to_owned()));
        }
        Self { session, result }
    }

    pub(crate) fn cancel(&self) {
        self.session.cancel();
    }

    /// Number of files found so far.
    pub(crate) fn files(&self) -> u64 {
        read_data(&self.session.data).files
    }

    /// Outcome, delivered once after the tree was updated.
    pub(crate) fn take(&self) -> Option<Result<(), String>> {
        self.result
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take()
    }
}

/// Scan result shared by the scanner, the interface and background reports.
/// Readers do not disturb each other, so a report cannot stall the window.
pub(crate) type SharedData = RwLock<ScanData>;

pub(crate) fn read_data(data: &SharedData) -> RwLockReadGuard<'_, ScanData> {
    data.read().unwrap_or_else(|error| error.into_inner())
}

pub(crate) fn write_data(data: &SharedData) -> RwLockWriteGuard<'_, ScanData> {
    data.write().unwrap_or_else(|error| error.into_inner())
}

fn next_finalize_interval(current: Duration, took: Duration) -> Duration {
    if took > SLOW_FINALIZE {
        current.saturating_mul(2).min(MAX_FINALIZE_INTERVAL)
    } else if took < FAST_FINALIZE {
        (current / 2).max(FINALIZE_INTERVAL)
    } else {
        current
    }
}

fn finish(data: &SharedData, status: TerminalStatus, reason: Option<String>) {
    {
        let mut data = write_data(data);
        let generation = data.generation;
        let _ = data.accept(Message::Terminal(Terminal {
            generation,
            status,
            reason,
        }));
    }
    // The scan thread still has to stop its workers. The result is complete.
    crate::wake::notify();
}

/// Links posted groups while the workers run and keeps the totals fresh.
struct Linker<'a> {
    data: &'a SharedData,
    inbox: &'a Mutex<Batch>,
    last_finalize: Instant,
    interval: Duration,
}

impl<'a> Linker<'a> {
    fn new(data: &'a SharedData, inbox: &'a Mutex<Batch>) -> Self {
        Self {
            data,
            inbox,
            last_finalize: Instant::now(),
            interval: FINALIZE_INTERVAL,
        }
    }

    /// Takes the data for writing and counts how long readers held it back.
    fn write(&self) -> std::sync::RwLockWriteGuard<'a, ScanData> {
        let asked = Instant::now();
        let mut data = write_data(self.data);
        data.blocked_ms += asked.elapsed().as_secs_f64() * 1000.0;
        data
    }

    fn run(&mut self, done: &Done) {
        while !done.wait(SESSION_POLL) {
            self.link();
        }
        self.link();
    }

    fn link(&mut self) {
        let mut batch = std::mem::take(&mut *lock_inbox(self.inbox));
        if batch.groups.is_empty() {
            return;
        }
        // Everything but the last chunk is linked in short steps. Issues refer
        // to linked records, so they come with the last one.
        while batch.groups.len() > APPLY_CHUNK {
            let rest = batch.groups.split_off(APPLY_CHUNK);
            let groups = std::mem::replace(&mut batch.groups, rest);
            self.write().apply(Batch {
                groups,
                ..Batch::default()
            });
        }
        let mut data = self.write();
        data.apply(batch);
        if self.last_finalize.elapsed() >= self.interval {
            let started = Instant::now();
            data.tree.finalize();
            let took = started.elapsed();
            data.record_finalize(took);
            self.interval = next_finalize_interval(self.interval, took);
            self.last_finalize = Instant::now();
        }
    }
}

/// Scans opened folders into the shared tree and publishes the terminal.
fn scan_folders(
    folders: Vec<(Directory, NodeId)>,
    workers: usize,
    data: &SharedData,
    cancelled: &AtomicBool,
) -> Tally {
    let workers = workers.clamp(1, 256);
    let arena = read_data(data).tree.arena();
    let inbox = Mutex::new(Batch::default());
    let sinks = (0..workers)
        .map(|_| TreeSink::new(Arc::clone(&arena), &inbox))
        .collect();
    let mut drained = Instant::now();
    let tally = walk(folders, sinks, cancelled, |done| {
        let mut linker = Linker::new(data, &inbox);
        linker.run(done);
        drained = Instant::now();
        // The terminal finalizes once and derives Partial from gaps and issues.
        let status = if cancelled.load(Ordering::Relaxed) {
            TerminalStatus::Canceled
        } else {
            TerminalStatus::Complete
        };
        finish(data, status, None);
        write_data(data).drain_ms = drained.elapsed().as_secs_f64() * 1000.0;
        drained = Instant::now();
    });
    write_data(data).join_ms = drained.elapsed().as_secs_f64() * 1000.0;
    tally
}

/// Scans one folder on the calling thread, for the command line.
pub(crate) fn capture(
    root: Directory,
    workers: usize,
    cancelled: &AtomicBool,
) -> (Tally, ScanData) {
    let data = RwLock::new(ScanData::new(ScanId::next()));
    let node = read_data(&data).tree.root();
    let tally = scan_folders(vec![(root, node)], workers, &data, cancelled);
    let data = data.into_inner();
    (tally, data.unwrap_or_else(|error| error.into_inner()))
}

/// Opens every drive at once, so a slow one does not add its time to the others.
/// Waking a sleeping disk takes seconds: never call this under the data lock,
/// because the window reads the same data to draw itself.
fn open_roots<T: Send>(
    roots: &[PathBuf],
    open: impl Fn(&std::path::Path) -> io::Result<T> + Sync,
) -> Vec<io::Result<T>> {
    thread::scope(|scope| {
        let open = &open;
        let jobs: Vec<_> = roots
            .iter()
            .map(|root| scope.spawn(move || open(root)))
            .collect();
        jobs.into_iter()
            .map(|job| {
                job.join()
                    .unwrap_or_else(|_| Err(io::Error::other("opening the drive failed")))
            })
            .collect()
    })
}

fn run_roots(roots: Vec<PathBuf>, workers: usize, data: &SharedData, cancelled: &AtomicBool) {
    let opened = open_roots(&roots, Directory::root);
    let single = roots.len() == 1;
    let mut folders = Vec::new();
    let mut failures = Vec::new();
    {
        let mut state = write_data(data);
        let top = state.tree.root();
        if opened.iter().any(Result::is_ok) {
            for (root, opened) in roots.iter().zip(opened) {
                let label: Vec<u16> = root.display().to_string().encode_utf16().collect();
                let node = state.tree.add_dir(top, &label);
                state.directories += 1;
                match opened {
                    Ok(directory) => folders.push((directory, node)),
                    Err(error) => {
                        let issue = Issue::from_io(&error);
                        state.issues.push(CoverageIssue {
                            node,
                            kind: issue.kind,
                            os_code: issue.os_code,
                        });
                    }
                }
            }
            state.tree.seal_dir(top);
            state.revision += 1;
        } else {
            failures.extend(opened.into_iter().filter_map(Result::err));
        }
    }
    if folders.is_empty() {
        let reason = match failures.first() {
            Some(error) if single => error.to_string(),
            Some(error) => tr!("Could not open any drive: {0}", error),
            None => tr!("Could not open any drive: no roots").to_owned(),
        };
        finish(data, TerminalStatus::RootFailed, Some(reason));
        return;
    }
    scan_folders(folders, workers, data, cancelled);
}

pub(crate) fn volume_root(root: &std::path::Path) -> Option<crate::mft::DriveLetter> {
    let s = root.to_str()?;
    if s.len() != 3 || !s.ends_with(['\\', '/']) {
        return None;
    }
    crate::mft::parse_drive_argument(root.as_os_str()).ok()
}

fn try_mft(root: &std::path::Path, shared: &SharedData, cancelled: &AtomicBool) -> bool {
    let Some(drive) = volume_root(root) else {
        return false;
    };
    if !crate::mft::is_elevated() {
        return false;
    }
    // A substituted drive can point at just one directory. Never widen its scope.
    let name = [drive.volume_name().as_bytes()[0] as u16, 58, 0];
    let mut target = [0u16; 512];
    // SAFETY: NUL-terminated drive name and writable UTF-16 destination.
    let n = unsafe {
        windows_sys::Win32::Storage::FileSystem::QueryDosDeviceW(
            name.as_ptr(),
            target.as_mut_ptr(),
            target.len() as u32,
        )
    };
    let device = String::from_utf16_lossy(&target[..n as usize]);
    let suffix = device
        .split('\0')
        .next()
        .unwrap_or_default()
        .strip_prefix("\\Device\\HarddiskVolume");
    if !suffix.is_some_and(|s| !s.is_empty() && s.bytes().all(|c| c.is_ascii_digit())) {
        write_data(shared).fallback = Some(tr!("MFT needs a plain NTFS drive letter.").into());
        return false;
    }
    let stop = || cancelled.load(Ordering::Relaxed);
    {
        // The status text depends on this, so it counts as a change.
        let mut data = write_data(shared);
        data.mft_opening = true;
        data.revision += 1;
    }
    let (result, stages) = match crate::mft::scan_live(drive, &stop, shared) {
        Ok((stats, timings)) => (Ok(stats), Some(timings)),
        Err(error) => (Err(error), None),
    };
    let mut data = write_data(shared);
    data.mft_opening = false;
    data.revision += 1;
    let ms = |time: Duration| time.as_secs_f64() * 1000.0;
    data.mft_stages = stages.map(|t| MftStages {
        open: ms(t.open),
        first: ms(t.first),
        wait: ms(t.wait),
        build: ms(t.build),
    });
    // Fallback is safe only before publishing any IDs for this generation.
    if let Err(err) = &result
        && !data.mft
        && !stop()
    {
        data.fallback = Some(err.message());
        return false;
    }
    data.tree.finalize();
    data.publish_mft();
    let (status, reason) = match result {
        _ if stop() => (TerminalStatus::Canceled, None),
        Ok(s) if s.cancelled => (TerminalStatus::Canceled, None),
        Ok(s) if crate::mft::is_complete(&data.tree, &s) => (TerminalStatus::Complete, None),
        Ok(s) => (
            TerminalStatus::Partial,
            Some(tr!(
                "MFT: orphaned entries {0}, bad records {1}, skipped reparse points {2}.",
                s.orphans,
                s.invalid,
                s.reparse_skipped
            )),
        ),
        Err(e) => (TerminalStatus::Partial, Some(e.message())),
    };
    if status == TerminalStatus::Partial {
        let node = data.tree.root();
        data.tree.mark_gap(node);
        data.issues.push(CoverageIssue {
            node,
            kind: IssueKind::Mft,
            os_code: None,
        });
    }
    let generation = data.generation;
    data.accept(Message::Terminal(Terminal {
        generation,
        status,
        reason,
    }));
    true
}

fn run_session(root: PathBuf, workers: usize, data: &SharedData, cancelled: &AtomicBool) {
    match Directory::root(&root) {
        Ok(directory) => {
            let node = read_data(data).tree.root();
            scan_folders(vec![(directory, node)], workers, data, cancelled);
        }
        Err(error) => finish(data, TerminalStatus::RootFailed, Some(error.to_string())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tree::{Aggregate, NodeId};
    use std::fs;
    use std::path::Path;
    use std::process::Command;

    fn finish(refresh: &BranchRefresh) -> Result<(), String> {
        loop {
            if let Some(result) = refresh.take() {
                return result;
            }
            thread::sleep(Duration::from_millis(2));
        }
    }

    #[test]
    fn branch_refresh_updates_removes_and_reports_folders() {
        let temp = TempDir::new("branch-refresh");
        let sub = temp.path().join("sub");
        fs::create_dir_all(sub.join("deep")).unwrap();
        fs::write(temp.path().join("top"), [0; 10]).unwrap();
        fs::write(sub.join("old"), [0; 20]).unwrap();
        let session = ScanSession::start(temp.path().to_path_buf(), 2);
        session.wait();
        let data = session.data();
        let (node, deep, revision) = {
            let d = read_data(&data);
            let node = d.tree.children(d.tree.root()).find(|&n| d.tree.is_dir(n));
            let node = node.unwrap();
            let deep = d.tree.children(node).find(|&n| d.tree.is_dir(n)).unwrap();
            (node, deep, d.revision)
        };
        fs::remove_file(sub.join("old")).unwrap();
        fs::write(sub.join("deep").join("new"), [0; 300]).unwrap();
        let refresh = BranchRefresh::start(Arc::clone(&data), node, sub.clone(), 2);
        finish(&refresh).unwrap();
        assert_eq!(refresh.files(), 1);
        {
            let d = read_data(&data);
            assert_eq!((d.files, d.directories, d.known_bytes), (2, 3, 310));
            assert_eq!(d.phase, ScanPhase::Complete);
            assert!(d.revision > revision && !d.tree.attached(deep));
        }
        // A folder replaced by nothing disappears from the result.
        fs::remove_dir_all(&sub).unwrap();
        finish(&BranchRefresh::start(
            Arc::clone(&data),
            node,
            sub.clone(),
            2,
        ))
        .unwrap();
        assert_eq!(read_data(&data).known_bytes, 10);
        fs::create_dir(&sub).unwrap();
        let stale = finish(&BranchRefresh::start(Arc::clone(&data), node, sub, 2));
        assert!(stale.is_err());
    }

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(label: &str) -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(1);
            let serial = NEXT.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "disk-scan-test-{}-{}-{}",
                std::process::id(),
                label,
                serial
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).unwrap();
            Self { path }
        }

        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn file(name: &[u16], bytes: Option<u64>) -> Found<'_> {
        Found {
            name,
            folder: false,
            bytes,
            meta: FileMeta::default(),
        }
    }

    /// One posted group with a single entry of the root folder.
    fn batch(tree: &Tree, entry: Found<'_>, sealed: bool) -> Batch {
        let mut batch = Batch::default();
        let arena = tree.arena();
        let claim = arena.claim(1, entry.name.len()).unwrap();
        if entry.bytes.is_none() {
            batch.issues.push(CoverageIssue {
                node: claim.id(0),
                kind: if entry.folder {
                    IssueKind::Reparse
                } else {
                    IssueKind::UnknownSize
                },
                os_code: None,
            });
        }
        let mut group = claim.fill(tree.root(), std::iter::once(entry), &mut batch.special);
        group.previous = tree.children(tree.root()).last();
        group.sealed = sealed;
        batch.groups.push(group);
        batch
    }

    #[test]
    fn cancelled_scan_keeps_linked_entries_and_reports_a_gap() {
        let generation = ScanId::next();
        let mut data = ScanData::new(generation);
        for (name, bytes) in [(b'a', 11), (b'b', 6)] {
            let batch = batch(&data.tree, file(&[u16::from(name)], Some(bytes)), false);
            assert!(data.accept(Message::Change { generation, batch }));
        }
        assert!(data.accept(Message::Terminal(Terminal {
            generation,
            status: TerminalStatus::Canceled,
            reason: None,
        })));
        assert_eq!(data.phase, ScanPhase::Canceled);
        let root = data.tree.root();
        assert_eq!(data.tree.total(root).known_bytes, Some(17));
        assert!(data.tree.total(root).incomplete);
        let tree = &data.tree;
        let names: Vec<u16> = tree.children(root).map(|id| tree.name(id)[0]).collect();
        assert_eq!(names, [u16::from(b'a'), u16::from(b'b')]);
    }

    /// Reads a real folder block by block through a sink.
    fn list_folder(sink: &mut TreeSink<'_>, root: &Path, node: NodeId) -> usize {
        let directory = Directory::root(root).unwrap();
        let mut cursor = crate::windows::Cursor::new();
        let mut folders = Folders::new();
        let mut queries = 0;
        let mut blocks = 0;
        while let Some(listing) = cursor.fill(&directory, &mut queries).unwrap() {
            assert!(sink.list(node, listing, &mut folders));
            blocks += 1;
        }
        blocks
    }

    #[test]
    fn sink_links_blocks_of_one_folder_and_posts_on_drop() {
        let temp = TempDir::new("sink");
        let long = "x".repeat(90);
        for index in 0..500 {
            fs::write(temp.path().join(format!("{index:03}{long}")), [1; 3]).unwrap();
        }
        let mut data = ScanData::new(ScanId::next());
        let root = data.tree.root();
        let inbox = Mutex::new(Batch::default());
        let mut sink = TreeSink::new(data.tree.arena(), &inbox);
        let blocks = list_folder(&mut sink, temp.path(), root);
        assert!(blocks > 1, "the folder must span several blocks");
        // The newest block waits for the end of the folder, but a cancelled
        // worker still hands it over.
        assert_eq!(lock_inbox(&inbox).groups.len(), blocks - 1);
        drop(sink);
        let batch = std::mem::take(&mut *lock_inbox(&inbox));
        assert_eq!(batch.groups.len(), blocks);
        data.apply(batch);
        data.tree.finalize();
        assert_eq!((data.files, data.known_bytes), (500, 1500));
        assert_eq!(data.tree.children(root).count(), 500);
        assert_eq!(data.tree.dir_stats(root).unwrap().files, 500);
        assert!(data.tree.total(root).incomplete, "never sealed");
    }

    #[test]
    fn sink_reports_folders_only_after_posting_them() {
        let temp = TempDir::new("sink-order");
        fs::create_dir(temp.path().join("sub")).unwrap();
        let data = ScanData::new(ScanId::next());
        let inbox = Mutex::new(Batch::default());
        let mut sink = TreeSink::new(data.tree.arena(), &inbox);
        list_folder(&mut sink, temp.path(), data.tree.root());
        assert_eq!(lock_inbox(&inbox).groups.len(), 1);
        sink.sealed(data.tree.root());
        assert_eq!(lock_inbox(&inbox).groups.len(), 2);
    }

    #[test]
    fn workers_agree_with_a_single_threaded_walk() {
        let temp = TempDir::new("agree");
        let mut expected = 0_u64;
        for a in 0..12 {
            for b in 0..a {
                let folder = temp.path().join(format!("a{a}")).join(format!("b{b}"));
                fs::create_dir_all(&folder).unwrap();
                for c in 0..(a + b) % 5 {
                    fs::write(folder.join(format!("c{c}")), vec![0; a * 10 + b]).unwrap();
                    expected += (a * 10 + b) as u64;
                }
            }
        }
        let describe = |workers| {
            let session = ScanSession::start(temp.path().to_path_buf(), workers);
            session.wait();
            let data = session.data();
            let data = read_data(&data);
            assert_eq!(data.phase, ScanPhase::Complete);
            assert_eq!(data.known_bytes, u128::from(expected));
            let tree = &data.tree;
            let mut rows: Vec<_> = (0..tree.len())
                .map(NodeId::at)
                .map(|id| {
                    assert!(tree.attached(id));
                    assert!(tree.parent(id).is_none_or(|parent| parent < id));
                    let path = tree.path(id, Path::new("")).display().to_string();
                    (path, tree.total(id), tree.dir_stats(id))
                })
                .collect();
            rows.sort_by(|a, b| a.0.cmp(&b.0));
            assert_eq!(rows.len() as u64, data.files + data.directories);
            rows
        };
        let single = describe(1);
        for workers in [2, 9, 32] {
            assert_eq!(describe(workers), single);
        }
    }

    #[test]
    fn controller_ignores_foreign_generations_and_freezes_after_terminal() {
        let old = ScanId::next();
        let current = ScanId::next();
        let mut controller = ScanController::new(current);

        assert!(!controller.accept(Message::Change {
            generation: old,
            batch: Batch::default(),
        }));
        assert_eq!(controller.data().revision, 0);
        assert_eq!(controller.data().tree.len(), 1);
        assert_eq!(controller.data().files, 0);
        assert_eq!(controller.data().known_bytes, 0);
        assert!(!controller.accept(Message::Terminal(Terminal {
            generation: old,
            status: TerminalStatus::Complete,
            reason: None,
        })));
        assert_eq!(controller.data().revision, 0);
        assert_eq!(controller.data().phase, ScanPhase::Scanning);
        assert!(controller.data().terminal.is_none());

        let name = [u16::from(b'r')];
        let junction = Found {
            folder: true,
            ..file(&name, None)
        };
        let gap_batch = batch(&controller.data().tree, junction, true);
        assert!(controller.accept(Message::Change {
            generation: current,
            batch: gap_batch,
        }));
        assert_eq!(controller.data().revision, 1);
        assert_eq!(controller.data().issues.len(), 1);
        assert_eq!(controller.data().issues[0].kind, IssueKind::Reparse);
        assert_eq!(controller.data().directories, 2);
        assert!(controller.accept(Message::Terminal(Terminal {
            generation: current,
            status: TerminalStatus::Partial,
            reason: None,
        })));
        assert_eq!(controller.data().revision, 2);
        assert_eq!(controller.data().phase, ScanPhase::Partial);
        assert_eq!(
            controller.data().terminal.as_ref().unwrap().status,
            TerminalStatus::Partial
        );
        assert!(
            controller
                .data()
                .tree
                .total(controller.data().tree.root())
                .incomplete
        );

        assert!(!controller.accept(Message::Change {
            generation: current,
            batch: Batch::default(),
        }));
        assert!(!controller.accept(Message::Terminal(Terminal {
            generation: current,
            status: TerminalStatus::Complete,
            reason: None,
        })));
        assert_eq!(controller.data().revision, 2);
        assert_eq!(controller.data().phase, ScanPhase::Partial);
        assert_eq!(controller.data().files, 0);
        assert_eq!(controller.data().tree.len(), 2);
    }

    #[test]
    fn complete_terminal_is_degraded_when_coverage_has_a_gap() {
        let generation = ScanId::next();
        let mut controller = ScanController::new(generation);
        let unknown = batch(
            &controller.data().tree,
            file(&[u16::from(b'u')], None),
            true,
        );
        assert!(controller.accept(Message::Change {
            generation,
            batch: unknown,
        }));
        assert!(controller.accept(Message::Terminal(Terminal {
            generation,
            status: TerminalStatus::Complete,
            reason: None,
        })));
        assert_eq!(controller.data().phase, ScanPhase::Partial);
        assert_eq!(
            controller.data().terminal.as_ref().unwrap().status,
            TerminalStatus::Partial
        );
        assert_eq!(controller.data().issues.len(), 1);
        assert_eq!(controller.data().issues[0].kind, IssueKind::UnknownSize);
        assert!(
            controller
                .data()
                .tree
                .total(controller.data().tree.root())
                .incomplete
        );

        let generation = ScanId::next();
        let mut complete = ScanController::new(generation);
        let clean = batch(
            &complete.data().tree,
            file(&[u16::from(b'f')], Some(4)),
            true,
        );
        assert!(complete.accept(Message::Change {
            generation,
            batch: clean,
        }));
        assert!(complete.accept(Message::Terminal(Terminal {
            generation,
            status: TerminalStatus::Complete,
            reason: None,
        })));
        assert_eq!(complete.data().phase, ScanPhase::Complete);
        assert_eq!(
            complete.data().terminal.as_ref().unwrap().status,
            TerminalStatus::Complete
        );
        assert!(
            !complete
                .data()
                .tree
                .total(complete.data().tree.root())
                .incomplete
        );
    }

    #[test]
    fn controller_defers_finalize_until_terminal() {
        let generation = ScanId::next();
        let mut controller = ScanController::new(generation);
        let name = [u16::from(b'f')];
        let entry = file(&name, Some(10));
        let batch = batch(&controller.data().tree, entry, true);
        assert!(controller.accept(Message::Change { generation, batch }));
        assert_eq!(controller.data().revision, 1);
        assert!(controller.accept(Message::Terminal(Terminal {
            generation,
            status: TerminalStatus::Complete,
            reason: None,
        })));
        assert_eq!(controller.data().revision, 2);
        assert_eq!(controller.data().phase, ScanPhase::Complete);
        assert_eq!(
            controller.data().tree.total(controller.data().tree.root()),
            Aggregate {
                known_bytes: Some(10),
                incomplete: false,
                overflow: false,
            }
        );
    }

    #[test]
    fn elapsed_ms_now_is_live_before_terminal() {
        let generation = ScanId::next();
        let controller = ScanController::new(generation);
        let first = controller.data().elapsed_ms_now();
        assert!(first.is_finite());
        assert!(first >= 0.0);
        thread::sleep(Duration::from_millis(2));
        let second = controller.data().elapsed_ms_now();
        assert!(second >= first);
    }

    #[test]
    fn terminal_records_elapsed_ms() {
        let generation = ScanId::next();
        let mut controller = ScanController::new(generation);
        let name = [u16::from(b'f')];
        let entry = file(&name, Some(4));
        let batch = batch(&controller.data().tree, entry, true);
        assert!(controller.accept(Message::Change { generation, batch }));
        assert_eq!(controller.data().elapsed_ms, None);

        assert!(controller.accept(Message::Terminal(Terminal {
            generation,
            status: TerminalStatus::Complete,
            reason: None,
        })));
        assert_eq!(controller.data().phase, ScanPhase::Complete);
        let elapsed = controller.data().elapsed_ms.expect("elapsed recorded");
        assert!(elapsed.is_finite());
        assert!(elapsed >= 0.0);

        assert!(!controller.accept(Message::Terminal(Terminal {
            generation,
            status: TerminalStatus::Complete,
            reason: None,
        })));
        assert_eq!(controller.data().elapsed_ms, Some(elapsed));
    }

    #[test]
    fn session_reports_missing_root_as_root_failed() {
        let temp = TempDir::new("missing-root");
        let missing = temp.path().join("missing-dir");
        let session = ScanSession::start(missing, 2);
        session.wait();
        let arc = session.data();
        let data = read_data(&arc);
        assert_eq!(data.generation, session.generation());
        assert_eq!(data.phase, ScanPhase::RootFailed);
        assert!(data.reason.is_some());
        let terminal = data.terminal.as_ref().expect("terminal");
        assert_eq!(terminal.generation, session.generation());
        assert_eq!(terminal.status, TerminalStatus::RootFailed);
        assert!(terminal.reason.is_some());
        assert_eq!(data.tree.len(), 1);
        assert!(data.issues.is_empty());
        assert_eq!(data.revision, 1);
        drop(data);

        assert!(session.is_finished());
        session.cancel();
        let data = read_data(&arc);
        assert_eq!(data.phase, ScanPhase::RootFailed);
        assert_eq!(data.revision, 1);
    }

    #[test]
    fn session_scans_golden_tree_with_hardlink() {
        let temp = TempDir::new("golden");
        let root = temp.path().to_path_buf();
        fs::write(root.join("a.bin"), vec![0_u8; 4096]).unwrap();
        fs::hard_link(root.join("a.bin"), root.join("a-link.bin")).unwrap();
        fs::write(root.join("b.bin"), vec![0_u8; 1024]).unwrap();
        fs::create_dir_all(root.join("sub")).unwrap();
        fs::write(root.join("sub").join("c.bin"), vec![0_u8; 7]).unwrap();

        let session = ScanSession::start(root, 2);
        session.wait();
        assert!(session.is_finished());
        let arc = session.data();
        let data = read_data(&arc);
        assert_eq!(data.phase, ScanPhase::Complete);
        let terminal = data.terminal.as_ref().expect("terminal");
        assert_eq!(terminal.generation, session.generation());
        assert_eq!(terminal.status, TerminalStatus::Complete);
        assert_eq!(terminal.reason, None);
        assert!(data.issues.is_empty());
        let total = data.tree.total(data.tree.root());
        assert_eq!(total.known_bytes, Some(9223));
        assert!(!total.incomplete);
        assert!(!total.overflow);
        assert_eq!(data.known_bytes, 9223);
        assert_eq!(data.files, 4);
        assert!(data.directories >= 2);
        assert!(data.revision >= 2);
        let elapsed = data.elapsed_ms.expect("elapsed recorded");
        assert!(elapsed > 0.0);
    }

    #[cfg(feature = "gui")]
    #[test]
    fn lazy_metadata_is_scoped_cancellable_and_handles_missing_files() {
        let temp = TempDir::new("lazy");
        let root = temp.path();
        fs::create_dir(root.join("sub")).unwrap();
        fs::write(root.join("sub/a.bin"), [1; 128]).unwrap();
        fs::hard_link(root.join("sub/a.bin"), root.join("other.bin")).unwrap();
        fs::write(root.join("sub/empty"), []).unwrap();
        let session = ScanSession::start(root.to_path_buf(), 2);
        session.wait();
        let data = session.data();
        let (sub, file) = {
            let d = read_data(&data);
            let tree = &d.tree;
            let sub = tree
                .children(tree.root())
                .find(|id| tree.is_dir(*id))
                .unwrap();
            let file = tree
                .children(sub)
                .find(|id| tree.file_bytes(*id) == Some(128))
                .unwrap();
            assert_ne!(tree.attributes(sub) & 16, 0);
            assert_ne!(tree.attributes(file), 0);
            (sub, file)
        };
        let cancel = AtomicBool::new(false);
        let inspect = |id| crate::metadata::inspect(&data, root, id, &cancel).unwrap();
        let folder = inspect(sub);
        use crate::metadata::Fact;
        assert_eq!(folder.summary, "2 pliki, 0 folderów");
        assert_eq!(folder.fact(Fact::EmptyFiles), Some("1"));
        let info = inspect(file);
        assert_eq!(info.fact(Fact::HardLinks), Some("2"));
        for fact in [
            Fact::Allocated,
            Fact::FileId,
            Fact::Created,
            Fact::Modified,
            Fact::Accessed,
            Fact::Changed,
            Fact::Attributes,
        ] {
            assert!(info.fact(fact).is_some(), "{fact:?}");
        }
        fs::remove_file(root.join("sub/a.bin")).unwrap();
        assert!(inspect(file).unavailable);
        cancel.store(true, Ordering::Relaxed);
        assert!(crate::metadata::inspect(&data, root, sub, &cancel).is_none());
    }

    #[test]
    fn session_scans_empty_directory_completely() {
        let temp = TempDir::new("empty");
        let session = ScanSession::start(temp.path().to_path_buf(), 1);
        session.wait();
        let arc = session.data();
        let data = read_data(&arc);
        assert_eq!(data.phase, ScanPhase::Complete);
        assert_eq!(
            data.terminal.as_ref().unwrap().status,
            TerminalStatus::Complete
        );
        assert!(data.issues.is_empty());
        assert_eq!(data.files, 0);
        assert_eq!(data.directories, 1);
        assert_eq!(data.known_bytes, 0);
        assert_eq!(
            data.tree.total(data.tree.root()),
            Aggregate {
                known_bytes: Some(0),
                incomplete: false,
                overflow: false,
            }
        );
    }

    #[test]
    fn session_skips_directory_junction_and_reports_partial() {
        let temp = TempDir::new("junction");
        let root = temp.path().join("root");
        let outside = temp.path().join("outside");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("placeholder.bin"), vec![0_u8; 137]).unwrap();
        fs::write(root.join("note.bin"), vec![0_u8; 10]).unwrap();
        let junction = root.join("outside");
        let created = matches!(
            Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(&junction)
                .arg(&outside)
                .status(),
            Ok(status) if status.success()
        );
        if !created {
            eprintln!("mklink /J unavailable; skipping junction scan test");
            return;
        }

        let session = ScanSession::start(root, 2);
        session.wait();
        let arc = session.data();
        let data = read_data(&arc);
        assert_eq!(data.phase, ScanPhase::Partial);
        assert_eq!(
            data.terminal.as_ref().unwrap().status,
            TerminalStatus::Partial
        );
        assert!(
            data.issues
                .iter()
                .any(|issue| issue.kind == IssueKind::Reparse)
        );
        assert_eq!(data.known_bytes, 10);
        assert_eq!(data.files, 1);
        let total = data.tree.total(data.tree.root());
        assert_eq!(total.known_bytes, Some(10));
        assert!(total.incomplete);
        drop(data);
        drop(arc);
        let _ = fs::remove_dir(&junction);
    }

    #[test]
    fn cancelling_after_terminal_changes_nothing() {
        let temp = TempDir::new("cancel-after");
        fs::write(temp.path().join("a.bin"), vec![0_u8; 3]).unwrap();
        let session = ScanSession::start(temp.path().to_path_buf(), 2);
        session.wait();
        let arc = session.data();
        let (phase, revision) = {
            let data = read_data(&arc);
            (data.phase, data.revision)
        };
        assert_eq!(phase, ScanPhase::Complete);

        session.cancel();
        session.cancel();
        let data = read_data(&arc);
        assert_eq!(data.phase, phase);
        assert_eq!(data.revision, revision);
        assert_eq!(
            data.terminal.as_ref().unwrap().status,
            TerminalStatus::Complete
        );
    }

    #[test]
    fn labels_display_and_cancel_phase_transitions() {
        assert_eq!(TerminalStatus::Complete.label(), "Zakończono");
        assert_eq!(TerminalStatus::Partial.label(), "Zakończono z pominięciami");
        assert_eq!(TerminalStatus::Canceled.label(), "Anulowano");
        assert_eq!(TerminalStatus::RootFailed.label(), "Nie udało się");
        assert_eq!(IssueKind::Reparse.label(), "punkt ponownej analizy");
        assert_eq!(IssueKind::AccessDenied.label(), "brak dostępu");
        assert_eq!(IssueKind::NotFound.label(), "wpis zniknął");
        assert_eq!(IssueKind::UnknownSize.label(), "nieznany rozmiar");
        assert_eq!(IssueKind::Io.label(), "błąd odczytu");

        let id = ScanId::next();
        assert!(id.value() >= 1);
        assert_eq!(id.to_string(), format!("scan-{}", id.value()));
        assert!(ScanId::next() > id);

        assert_eq!(
            ScanPhase::from(TerminalStatus::Complete),
            ScanPhase::Complete
        );
        assert_eq!(ScanPhase::from(TerminalStatus::Partial), ScanPhase::Partial);
        assert_eq!(
            ScanPhase::from(TerminalStatus::Canceled),
            ScanPhase::Canceled
        );
        assert_eq!(
            ScanPhase::from(TerminalStatus::RootFailed),
            ScanPhase::RootFailed
        );
        assert!(!ScanPhase::Scanning.is_terminal());
        assert!(!ScanPhase::Cancelling.is_terminal());
        assert!(ScanPhase::Complete.is_terminal());
        assert!(ScanPhase::Partial.is_terminal());
        assert!(ScanPhase::Canceled.is_terminal());
        assert!(ScanPhase::RootFailed.is_terminal());

        let denied = io::Error::from_raw_os_error(5);
        assert_eq!(
            Issue::from_io(&denied),
            Issue {
                kind: IssueKind::AccessDenied,
                os_code: Some(5),
            }
        );
        let missing = io::Error::from_raw_os_error(2);
        assert_eq!(
            Issue::from_io(&missing),
            Issue {
                kind: IssueKind::NotFound,
                os_code: Some(2),
            }
        );
        assert_eq!(
            Issue::from_io(&io::Error::other("other")),
            Issue {
                kind: IssueKind::Io,
                os_code: None,
            }
        );

        let generation = ScanId::next();
        let mut data = ScanData::new(generation);
        assert_eq!(data.phase, ScanPhase::Scanning);
        assert_eq!(data.revision, 0);
        assert_eq!(data.directories, 1);
        data.request_cancel();
        assert_eq!(data.phase, ScanPhase::Cancelling);
        assert_eq!(data.revision, 1);
        data.request_cancel();
        assert_eq!(data.phase, ScanPhase::Cancelling);
        assert_eq!(data.revision, 1);
        assert!(data.accept(Message::Terminal(Terminal {
            generation,
            status: TerminalStatus::Canceled,
            reason: None,
        })));
        assert_eq!(data.phase, ScanPhase::Canceled);
        assert_eq!(data.revision, 2);
        data.request_cancel();
        assert_eq!(data.phase, ScanPhase::Canceled);
        assert_eq!(data.revision, 2);
    }

    fn node_name(tree: &Tree, id: NodeId) -> String {
        String::from_utf16_lossy(tree.name(id))
    }

    #[test]
    fn start_roots_scans_two_directories_in_one_generation() {
        let first = TempDir::new("roots-a");
        let second = TempDir::new("roots-b");
        fs::write(first.path().join("a.bin"), vec![0_u8; 100]).unwrap();
        fs::write(first.path().join("b.bin"), vec![0_u8; 200]).unwrap();
        fs::write(second.path().join("c.bin"), vec![0_u8; 4096]).unwrap();

        let roots = vec![first.path().to_path_buf(), second.path().to_path_buf()];
        let session = ScanSession::start_roots(roots, 2);
        session.wait();
        let arc = session.data();
        let data = read_data(&arc);
        assert_eq!(data.generation, session.generation());
        assert_eq!(data.phase, ScanPhase::Complete);
        let terminal = data.terminal.as_ref().expect("terminal");
        assert_eq!(terminal.generation, session.generation());
        assert_eq!(terminal.status, TerminalStatus::Complete);
        assert!(data.issues.is_empty());
        let root = data.tree.root();
        let children: Vec<NodeId> = data.tree.children(root).collect();
        assert_eq!(children.len(), 2);
        let names: Vec<String> = children
            .iter()
            .map(|id| node_name(&data.tree, *id))
            .collect();
        assert_eq!(
            names,
            vec![
                first.path().to_string_lossy().into_owned(),
                second.path().to_string_lossy().into_owned(),
            ]
        );
        assert_eq!(data.known_bytes, 4396);
        assert_eq!(data.files, 3);
        assert_eq!(data.directories, 3);
        assert!(!data.tree.total(root).incomplete);
        assert!(data.revision > 0);

        let first_root = children[0];
        let file = data
            .tree
            .children(first_root)
            .find(|id| node_name(&data.tree, *id) == "a.bin")
            .expect("a.bin node");
        assert_eq!(
            data.tree.path(file, Path::new("")),
            first.path().join("a.bin")
        );
    }

    #[test]
    fn slow_drives_open_together_and_in_order() {
        use std::sync::Barrier;
        // Every open waits for the other ones, so opening one by one would hang.
        let roots: Vec<PathBuf> = ["A", "B", "C"].iter().map(PathBuf::from).collect();
        let (barrier, (done, all)) = (Arc::new(Barrier::new(3)), std::sync::mpsc::channel());
        thread::spawn(move || {
            let opened = open_roots(&roots, |root| {
                barrier.wait();
                if root == Path::new("B") {
                    return Err(io::Error::other("asleep"));
                }
                Ok(root.to_path_buf())
            });
            let _ = done.send(opened);
        });
        let opened = all.recv_timeout(Duration::from_secs(10)).expect("opened");
        assert_eq!(opened[0].as_ref().unwrap(), Path::new("A"));
        assert!(opened[1].is_err());
        assert_eq!(opened[2].as_ref().unwrap(), Path::new("C"));
    }

    #[test]
    fn start_roots_reports_failed_root_as_gap() {
        let existing = TempDir::new("roots-ok");
        fs::write(existing.path().join("data.bin"), vec![0_u8; 512]).unwrap();
        let missing = existing.path().join("missing-root");
        let session =
            ScanSession::start_roots(vec![existing.path().to_path_buf(), missing.clone()], 2);
        session.wait();
        let arc = session.data();
        let data = read_data(&arc);
        assert_eq!(data.phase, ScanPhase::Partial);
        assert_eq!(
            data.terminal.as_ref().unwrap().status,
            TerminalStatus::Partial
        );
        assert_eq!(data.issues.len(), 1);
        let issue = data.issues[0];
        let missing_label = missing.to_string_lossy().into_owned();
        let node = data
            .tree
            .children(data.tree.root())
            .find(|id| node_name(&data.tree, *id) == missing_label)
            .expect("missing root node");
        assert_eq!(issue.node, node);
        assert_ne!(issue.kind, IssueKind::UnknownSize);
        assert!(data.tree.is_dir(node));
        assert_eq!(data.files, 1);
        assert_eq!(data.known_bytes, 512);
        assert!(data.tree.total(data.tree.root()).incomplete);
    }

    #[test]
    fn start_roots_all_failed_is_root_failed() {
        let temp = TempDir::new("roots-fail");
        let first = temp.path().join("missing-a");
        let second = temp.path().join("missing-b");
        let session = ScanSession::start_roots(vec![first, second], 2);
        session.wait();
        let arc = session.data();
        let data = read_data(&arc);
        assert_eq!(data.phase, ScanPhase::RootFailed);
        assert!(data.reason.is_some());
        assert_eq!(data.tree.len(), 1);
        assert!(data.issues.is_empty());
        let terminal = data.terminal.as_ref().expect("terminal");
        assert_eq!(terminal.generation, session.generation());
        assert_eq!(terminal.status, TerminalStatus::RootFailed);
        assert!(terminal.reason.is_some());
    }

    #[test]
    fn start_roots_handles_empty_list() {
        let session = ScanSession::start_roots(Vec::new(), 2);
        session.wait();
        let arc = session.data();
        let data = read_data(&arc);
        assert_eq!(data.phase, ScanPhase::RootFailed);
        assert!(data.reason.is_some());
        assert_eq!(data.tree.len(), 1);
        assert!(data.issues.is_empty());
        assert_eq!(
            data.terminal.as_ref().unwrap().status,
            TerminalStatus::RootFailed
        );
    }

    #[test]
    fn start_roots_cancel_after_terminal_changes_nothing() {
        let temp = TempDir::new("roots-cancel-after");
        fs::write(temp.path().join("a.bin"), vec![0_u8; 3]).unwrap();
        let session = ScanSession::start_roots(vec![temp.path().to_path_buf()], 2);
        session.wait();
        let arc = session.data();
        let (phase, revision) = {
            let data = read_data(&arc);
            (data.phase, data.revision)
        };
        assert_eq!(phase, ScanPhase::Complete);

        session.cancel();
        session.cancel();
        let data = read_data(&arc);
        assert_eq!(data.phase, phase);
        assert_eq!(data.revision, revision);
        assert_eq!(
            data.terminal.as_ref().unwrap().status,
            TerminalStatus::Complete
        );
    }

    #[test]
    fn linker_finalizes_only_after_interval() {
        let data = RwLock::new(ScanData::new(ScanId::next()));
        let inbox = Mutex::new(Batch::default());
        let mut linker = Linker::new(&data, &inbox);
        linker.link();
        assert_eq!(read_data(&data).batches, 0);
        let post = |letter: u8, bytes| {
            let name = [u16::from(letter)];
            let entry = file(&name, Some(bytes));
            *lock_inbox(&inbox) = batch(&read_data(&data).tree, entry, true);
        };
        post(b'a', 10);
        linker.link();
        {
            let guard = read_data(&data);
            assert_eq!((guard.files, guard.known_bytes), (1, 10));
            assert_eq!((guard.batches, guard.finalize_count), (1, 0));
            assert!(guard.apply_ms >= 0.0 && guard.apply_ms.is_finite());
            // The aggregate was not recomputed inside the interval.
            let total = guard.tree.total(guard.tree.root());
            assert_eq!(total.known_bytes, Some(0));
            assert!(total.incomplete);
        }
        thread::sleep(FINALIZE_INTERVAL + Duration::from_millis(5));
        post(b'b', 5);
        linker.link();
        let guard = read_data(&data);
        assert_eq!((guard.batches, guard.finalize_count), (2, 1));
        assert!(guard.finalize_ms >= 0.0 && guard.finalize_ms.is_finite());
        let total = guard.tree.total(guard.tree.root());
        assert_eq!(total.known_bytes, Some(15));
        assert!(!total.incomplete);
    }

    #[test]
    fn next_finalize_interval_adapts_to_finalize_duration() {
        assert_eq!(
            next_finalize_interval(FINALIZE_INTERVAL, Duration::from_millis(1)),
            FINALIZE_INTERVAL
        );
        assert_eq!(
            next_finalize_interval(FINALIZE_INTERVAL, Duration::from_millis(5)),
            FINALIZE_INTERVAL
        );
        assert_eq!(
            next_finalize_interval(FINALIZE_INTERVAL, Duration::from_millis(9)),
            Duration::from_millis(100)
        );
        assert_eq!(
            next_finalize_interval(Duration::from_millis(300), Duration::from_millis(9)),
            MAX_FINALIZE_INTERVAL
        );
        assert_eq!(
            next_finalize_interval(MAX_FINALIZE_INTERVAL, Duration::from_millis(9)),
            MAX_FINALIZE_INTERVAL
        );
        assert_eq!(
            next_finalize_interval(Duration::from_millis(200), Duration::from_millis(1)),
            Duration::from_millis(100)
        );
        assert_eq!(
            next_finalize_interval(Duration::from_millis(75), Duration::from_millis(1)),
            FINALIZE_INTERVAL
        );
        // Boundaries keep the current interval.
        assert_eq!(
            next_finalize_interval(FINALIZE_INTERVAL, SLOW_FINALIZE),
            FINALIZE_INTERVAL
        );
        assert_eq!(
            next_finalize_interval(FINALIZE_INTERVAL, FAST_FINALIZE),
            FINALIZE_INTERVAL
        );
    }

    #[test]
    fn session_records_phase_metrics() {
        let temp = TempDir::new("phase-metrics");
        let root = temp.path();
        fs::create_dir_all(root.join("one").join("two")).unwrap();
        fs::write(root.join("a.bin"), vec![0_u8; 64]).unwrap();
        fs::write(root.join("one").join("b.bin"), vec![0_u8; 128]).unwrap();
        fs::write(root.join("one").join("two").join("c.bin"), vec![0_u8; 256]).unwrap();

        let session = ScanSession::start(root.to_path_buf(), 2);
        session.wait();
        let arc = session.data();
        let data = read_data(&arc);
        assert_eq!(data.phase, ScanPhase::Complete);
        assert!(data.batches > 0);
        assert!(data.finalize_count >= 1);
        assert!(data.apply_ms >= 0.0 && data.apply_ms.is_finite());
        assert!(data.finalize_ms >= 0.0 && data.finalize_ms.is_finite());
        assert!(data.drain_ms >= 0.0 && data.drain_ms.is_finite());
        assert!(data.join_ms >= 0.0 && data.join_ms.is_finite());
        let elapsed = data.elapsed_ms.expect("elapsed recorded");
        assert!(data.apply_ms <= elapsed);
        assert!(data.finalize_ms <= elapsed);
    }
}
