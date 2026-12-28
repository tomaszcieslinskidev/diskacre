//! Scan event protocol, per-generation scan state and a background scan session.

use crate::tree::{NodeId, Tree};
use crate::windows::{Cursor, Directory, OpenDirectory};
use crossbeam_channel::{
    Receiver, RecvTimeoutError, SendTimeoutError, Sender, TryRecvError, bounded,
};
use std::collections::VecDeque;
use std::fmt;
use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const BATCH_EVENTS: usize = 256;
const BATCH_NAME_UNITS: usize = 32_768;
const BACKPRESSURE_WAIT: Duration = Duration::from_millis(2);
const SESSION_POLL: Duration = Duration::from_millis(5);
const FINALIZE_INTERVAL: Duration = Duration::from_millis(50);
const MAX_FINALIZE_INTERVAL: Duration = Duration::from_millis(400);
const SLOW_FINALIZE: Duration = Duration::from_millis(8);
const FAST_FINALIZE: Duration = Duration::from_millis(2);
const BATCH_NAMES_PREALLOCATED: usize = 8192;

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
            Self::Complete => "Zakończono",
            Self::Partial => "Zakończono z pominięciami",
            Self::Canceled => "Anulowano",
            Self::RootFailed => "Nie udało się",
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
    Io,
}

impl IssueKind {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Reparse => "punkt ponownej analizy",
            Self::AccessDenied => "brak dostępu",
            Self::NotFound => "wpis zniknął",
            Self::NodeLimit => "limit liczby wpisów",
            Self::UnknownSize => "nieznany rozmiar",
            Self::Io => "błąd odczytu",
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

/// Batch event produced by a scan worker.
#[derive(Clone, Debug)]
pub(crate) enum Event {
    File {
        parent: usize,
        units: usize,
        attributes: u32,
        bytes: Option<u64>,
    },
    Directory {
        parent: usize,
        units: usize,
        attributes: u32,
        state: DirectoryState,
    },
    Seal(usize),
    Gap(usize, Issue),
}

/// State of a directory announced by the scanner.
#[derive(Clone, Debug)]
pub(crate) enum DirectoryState {
    Scheduled(usize),
    Skipped(Issue),
}

/// A bounded batch of file-system changes.
#[derive(Default, Clone, Debug)]
pub(crate) struct Batch {
    pub(crate) events: Vec<Event>,
    pub(crate) names: Vec<u16>,
}

impl Batch {
    fn empty_preallocated() -> Self {
        Self {
            events: Vec::with_capacity(BATCH_EVENTS),
            names: Vec::with_capacity(BATCH_NAMES_PREALLOCATED),
        }
    }
}

/// A message delivered to the scan state.
#[derive(Clone, Debug)]
pub(crate) enum Message {
    Change { generation: ScanId, batch: Batch },
    Terminal(Terminal),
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
    started: Instant,
    directory_ids: Vec<Option<NodeId>>,
    pub(crate) ram: Option<crate::ram::Probe>,
}

impl ScanData {
    pub(crate) fn new(generation: ScanId) -> Self {
        let tree = Tree::new();
        let directory_ids = vec![Some(tree.root())];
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
            started: Instant::now(),
            directory_ids,
            ram: None,
        }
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
                + self.directory_ids.capacity() * size_of::<Option<NodeId>>()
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
            Message::Change { generation, batch } => {
                let (accepted, _) = self.accept_change(generation, batch);
                accepted
            }
            Message::Terminal(mut terminal) => {
                if terminal.generation != self.generation || self.terminal.is_some() {
                    return false;
                }
                if terminal.status == TerminalStatus::Canceled {
                    self.tree.mark_gap(self.tree.root());
                }
                self.trace_ram(Some("finalize"));
                self.tree.finalize();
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

    /// Applies a change message and returns the emptied batch for recycling
    /// together with whether the message was applied.
    fn accept_change(&mut self, generation: ScanId, batch: Batch) -> (bool, Batch) {
        if generation != self.generation || self.terminal.is_some() {
            let mut batch = batch;
            batch.events.clear();
            batch.names.clear();
            return (false, batch);
        }
        let batch = self.apply_batch(batch);
        self.trace_ram(None);
        self.revision += 1;
        (true, batch)
    }

    /// Applies the events of `batch` and returns the batch with its buffers
    /// emptied but their capacities preserved for recycling.
    fn apply_batch(&mut self, mut batch: Batch) -> Batch {
        let mut events = std::mem::take(&mut batch.events);
        self.apply_events(&mut events, &batch.names);
        batch.events = events;
        batch.names.clear();
        batch
    }

    fn apply_events(&mut self, events: &mut Vec<Event>, name_buffer: &[u16]) {
        let mut names = name_buffer;
        for event in events.drain(..) {
            if self.tree.full() {
                if self
                    .issues
                    .last()
                    .is_some_and(|i| i.kind == IssueKind::NodeLimit)
                {
                    return;
                }
                if matches!(event, Event::Directory { .. } | Event::File { .. }) {
                    let root = self.tree.root();
                    self.tree.mark_gap(root);
                    self.issues.push(CoverageIssue {
                        node: root,
                        kind: IssueKind::NodeLimit,
                        os_code: None,
                    });
                    return;
                }
            }
            match event {
                Event::File {
                    parent,
                    units,
                    attributes,
                    bytes,
                } => {
                    let (name, rest) = names.split_at(units);
                    names = rest;
                    let parent_id = self.directory_id(parent);
                    let id = self.tree.add_file(parent_id, name, bytes);
                    self.tree.set_attributes(id, attributes);
                    self.files += 1;
                    match bytes {
                        Some(bytes) => self.known_bytes += u128::from(bytes),
                        None => self.issues.push(CoverageIssue {
                            node: id,
                            kind: IssueKind::UnknownSize,
                            os_code: None,
                        }),
                    }
                }
                Event::Directory {
                    parent,
                    units,
                    attributes,
                    state,
                } => {
                    let (name, rest) = names.split_at(units);
                    names = rest;
                    let parent_id = self.directory_id(parent);
                    let id = self.tree.add_dir(parent_id, name);
                    self.tree.set_attributes(id, attributes);
                    self.directories += 1;
                    match state {
                        DirectoryState::Scheduled(key) => {
                            if key >= self.directory_ids.len() {
                                self.directory_ids.resize(key + 1, None);
                            }
                            self.directory_ids[key] = Some(id);
                        }
                        DirectoryState::Skipped(issue) => self.issues.push(CoverageIssue {
                            node: id,
                            kind: issue.kind,
                            os_code: issue.os_code,
                        }),
                    }
                }
                Event::Seal(key) => {
                    let id = self.directory_id(key);
                    self.tree.seal_dir(id);
                }
                Event::Gap(key, issue) => {
                    let id = self.directory_id(key);
                    self.tree.mark_gap(id);
                    self.issues.push(CoverageIssue {
                        node: id,
                        kind: issue.kind,
                        os_code: issue.os_code,
                    });
                }
            }
        }
    }

    fn directory_id(&self, key: usize) -> NodeId {
        self.directory_ids
            .get(key)
            .copied()
            .flatten()
            .expect("directory announced before its work was shared")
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

/// Producer side of the bounded change channel plus its terminal slot.
pub(crate) struct ChangeSender {
    generation: ScanId,
    sender: Sender<Batch>,
    terminal: Arc<Mutex<Option<Terminal>>>,
}

impl Clone for ChangeSender {
    fn clone(&self) -> Self {
        Self {
            generation: self.generation,
            sender: self.sender.clone(),
            terminal: Arc::clone(&self.terminal),
        }
    }
}

impl ChangeSender {
    /// Sends a batch, waiting for capacity while checking cancellation.
    pub(crate) fn send(&self, mut batch: Batch, cancelled: &AtomicBool) -> io::Result<()> {
        loop {
            if cancelled.load(Ordering::Relaxed) {
                return Err(io::ErrorKind::Interrupted.into());
            }
            match self.sender.send_timeout(batch, BACKPRESSURE_WAIT) {
                Ok(()) => return Ok(()),
                Err(SendTimeoutError::Timeout(pending)) => batch = pending,
                Err(SendTimeoutError::Disconnected(_)) => {
                    return Err(io::Error::other("scan receiver disconnected"));
                }
            }
        }
    }

    /// Publishes the single terminal and closes the data channel.
    pub(crate) fn finish(self, status: TerminalStatus, reason: Option<String>) {
        let Self {
            generation,
            sender,
            terminal,
        } = self;
        {
            let mut slot = lock_terminal(&terminal);
            if slot.is_none() {
                *slot = Some(Terminal {
                    generation,
                    status,
                    reason,
                });
            }
        }
        drop(sender);
    }
}

/// Consumer side of the bounded change channel and the terminal slot.
pub(crate) struct ChangeReceiver {
    generation: ScanId,
    receiver: Receiver<Batch>,
    terminal: Arc<Mutex<Option<Terminal>>>,
    terminal_delivered: AtomicBool,
}

impl ChangeReceiver {
    /// Returns changes in order, then exactly one terminal, then `None`.
    pub(crate) fn recv(&self) -> Option<Message> {
        match self.receiver.recv() {
            Ok(batch) => Some(Message::Change {
                generation: self.generation,
                batch,
            }),
            Err(_) => {
                if self.terminal_delivered.swap(true, Ordering::SeqCst) {
                    return None;
                }
                let terminal = {
                    let mut slot = lock_terminal(&self.terminal);
                    slot.take()
                };
                Some(Message::Terminal(terminal.unwrap_or_else(|| Terminal {
                    generation: self.generation,
                    status: TerminalStatus::RootFailed,
                    reason: Some("skan zakończył się bez terminala".into()),
                })))
            }
        }
    }
}

fn lock_terminal(slot: &Mutex<Option<Terminal>>) -> MutexGuard<'_, Option<Terminal>> {
    slot.lock().unwrap_or_else(|error| error.into_inner())
}

/// Creates a bounded change channel for one generation.
pub(crate) fn channel(generation: ScanId, capacity: usize) -> (ChangeSender, ChangeReceiver) {
    let (sender, receiver) = bounded::<Batch>(capacity);
    let terminal = Arc::new(Mutex::new(None));
    (
        ChangeSender {
            generation,
            sender,
            terminal: Arc::clone(&terminal),
        },
        ChangeReceiver {
            generation,
            receiver,
            terminal,
            terminal_delivered: AtomicBool::new(false),
        },
    )
}

/// Per-worker batch builder.
pub(crate) struct Producer<'a> {
    sender: ChangeSender,
    next_key: &'a AtomicUsize,
    cancelled: &'a AtomicBool,
    batch: Batch,
    recycle: Option<Receiver<Batch>>,
}

impl<'a> Producer<'a> {
    pub(crate) fn new(
        sender: ChangeSender,
        next_key: &'a AtomicUsize,
        cancelled: &'a AtomicBool,
    ) -> Self {
        Self {
            sender,
            next_key,
            cancelled,
            batch: Batch::empty_preallocated(),
            recycle: None,
        }
    }

    /// Enables reuse of batches returned by the consumer.
    pub(crate) fn with_recycle(mut self, recycle: Receiver<Batch>) -> Self {
        self.recycle = Some(recycle);
        self
    }

    fn take_batch(&self) -> Batch {
        let mut batch = match self.recycle.as_ref() {
            Some(recycle) => recycle
                .try_recv()
                .unwrap_or_else(|_| Batch::empty_preallocated()),
            None => Batch::empty_preallocated(),
        };
        batch.events.clear();
        batch.names.clear();
        batch
    }

    pub(crate) fn file(
        &mut self,
        parent: usize,
        name: &[u16],
        attributes: u32,
        bytes: Option<u64>,
    ) -> io::Result<()> {
        self.push(
            Event::File {
                parent,
                units: name.len(),
                attributes,
                bytes,
            },
            name,
        )
    }

    pub(crate) fn directory(
        &mut self,
        parent: usize,
        name: &[u16],
        attributes: u32,
    ) -> io::Result<usize> {
        let key = self.next_key.fetch_add(1, Ordering::Relaxed);
        self.push(
            Event::Directory {
                parent,
                units: name.len(),
                attributes,
                state: DirectoryState::Scheduled(key),
            },
            name,
        )?;
        Ok(key)
    }

    pub(crate) fn skipped(
        &mut self,
        parent: usize,
        name: &[u16],
        attributes: u32,
        issue: Issue,
    ) -> io::Result<()> {
        self.push(
            Event::Directory {
                parent,
                units: name.len(),
                attributes,
                state: DirectoryState::Skipped(issue),
            },
            name,
        )
    }

    pub(crate) fn seal(&mut self, key: usize) -> io::Result<()> {
        self.push(Event::Seal(key), &[])
    }

    pub(crate) fn gap(&mut self, key: usize, issue: Issue) -> io::Result<()> {
        self.push(Event::Gap(key, issue), &[])
    }

    fn push(&mut self, event: Event, name: &[u16]) -> io::Result<()> {
        if self.batch.events.len() >= BATCH_EVENTS
            || self.batch.names.len() + name.len() > BATCH_NAME_UNITS
        {
            self.flush()?;
        }
        self.batch.events.push(event);
        self.batch.names.extend_from_slice(name);
        Ok(())
    }

    pub(crate) fn flush(&mut self) -> io::Result<()> {
        if self.batch.events.is_empty() {
            return Ok(());
        }
        let next = self.take_batch();
        let batch = std::mem::replace(&mut self.batch, next);
        self.sender.send(batch, self.cancelled)
    }
}

/// Background scan session for the UI.
pub(crate) struct ScanSession {
    generation: ScanId,
    data: Arc<Mutex<ScanData>>,
    cancelled: Arc<AtomicBool>,
    handle: Mutex<Option<JoinHandle<()>>>,
}

impl ScanSession {
    /// Starts a scan in the background and returns immediately.
    pub(crate) fn start(root: PathBuf, workers: usize) -> Self {
        let generation = ScanId::next();
        let data = Arc::new(Mutex::new(ScanData::new(generation)));
        let cancelled = Arc::new(AtomicBool::new(false));
        let thread_data = Arc::clone(&data);
        let thread_cancelled = Arc::clone(&cancelled);
        let error_data = Arc::clone(&data);
        let handle = match thread::Builder::new()
            .name("disk-scan".into())
            .spawn(move || run_session(root, workers, generation, thread_data, thread_cancelled))
        {
            Ok(handle) => Some(handle),
            Err(error) => {
                let mut data = lock_data(&error_data);
                let _ = data.accept(Message::Terminal(Terminal {
                    generation,
                    status: TerminalStatus::RootFailed,
                    reason: Some(error.to_string()),
                }));
                None
            }
        };
        Self {
            generation,
            data,
            cancelled,
            handle: Mutex::new(handle),
        }
    }

    /// Starts one scan generation over several roots (e.g. all local drives).
    /// Each opened root becomes a directory child of the synthetic root, named after
    /// the root path display string (e.g. "C:\\"). Roots that fail to open become
    /// skipped directory children with a coverage issue. If no root opens, the scan
    /// ends with a single RootFailed terminal and an empty tree (only the root).
    pub(crate) fn start_roots(roots: Vec<PathBuf>, workers: usize) -> Self {
        let generation = ScanId::next();
        let data = Arc::new(Mutex::new(ScanData::new(generation)));
        let cancelled = Arc::new(AtomicBool::new(false));
        let thread_data = Arc::clone(&data);
        let thread_cancelled = Arc::clone(&cancelled);
        let error_data = Arc::clone(&data);
        let handle = match thread::Builder::new()
            .name("disk-scan".into())
            .spawn(move || run_roots(roots, workers, generation, thread_data, thread_cancelled))
        {
            Ok(handle) => Some(handle),
            Err(error) => {
                let mut data = lock_data(&error_data);
                let _ = data.accept(Message::Terminal(Terminal {
                    generation,
                    status: TerminalStatus::RootFailed,
                    reason: Some(error.to_string()),
                }));
                None
            }
        };
        Self {
            generation,
            data,
            cancelled,
            handle: Mutex::new(handle),
        }
    }

    pub(crate) fn generation(&self) -> ScanId {
        self.generation
    }

    pub(crate) fn data(&self) -> Arc<Mutex<ScanData>> {
        Arc::clone(&self.data)
    }

    /// Requests cancellation. Idempotent and has no effect after the terminal.
    pub(crate) fn cancel(&self) {
        self.cancelled.store(true, Ordering::Relaxed);
        let mut data = lock_data(&self.data);
        data.request_cancel();
    }

    #[allow(dead_code)] // Part of the scan API used by tests.
    pub(crate) fn is_finished(&self) -> bool {
        lock_data(&self.data).phase.is_terminal()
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

fn lock_data(data: &Mutex<ScanData>) -> MutexGuard<'_, ScanData> {
    data.lock().unwrap_or_else(|error| error.into_inner())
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
        let mut state = self
            .0
            .state
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        state.active -= 1;
        if state.active == 0 {
            self.0.changed.notify_all();
        }
    }
}

impl Pool {
    fn new(root: Directory, workers: usize) -> Self {
        Self::new_many(
            vec![Work {
                directory: root,
                key: 0,
            }],
            workers,
        )
    }

    fn new_many(works: Vec<Work>, workers: usize) -> Self {
        Self {
            state: Mutex::new(Queue {
                ready: VecDeque::from(works),
                active: 0,
            }),
            changed: Condvar::new(),
            workers,
        }
    }

    fn take(&self, cancelled: &AtomicBool) -> Option<(ActiveJob<'_>, Work)> {
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        loop {
            if cancelled.load(Ordering::Relaxed) {
                return None;
            }
            if let Some(work) = state.ready.pop_front() {
                state.active += 1;
                return Some((ActiveJob(self), work));
            }
            if state.active == 0 {
                return None;
            }
            state = self
                .changed
                .wait(state)
                .unwrap_or_else(|error| error.into_inner());
        }
    }

    // Keep the directory in the local DFS when the pool has no spare slot.
    fn keep_local(&self, work: Work) -> Option<Work> {
        if self.workers == 1 {
            return Some(work);
        }
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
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
        let state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        state.active + state.ready.len() < self.workers
    }
}

struct Frame {
    work: Work,
    cursor: Cursor,
}

struct WorkerCount<'a>(&'a AtomicUsize);

impl Drop for WorkerCount<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Release);
    }
}

fn walk(
    pool: &Pool,
    root: Work,
    producer: &mut Producer<'_>,
    cancelled: &AtomicBool,
) -> io::Result<()> {
    let mut free: Vec<Cursor> = Vec::new();
    let mut stack = vec![Frame {
        work: root,
        cursor: Cursor::new(),
    }];
    let mut queries = 0_u64;
    while let Some(frame) = stack.last_mut() {
        if cancelled.load(Ordering::Relaxed) {
            break;
        }
        let key = frame.work.key;
        let entry = match frame.cursor.next(&frame.work.directory, &mut queries) {
            Ok(Some(entry)) => entry,
            Ok(None) => {
                producer.seal(key)?;
                if let Some(frame) = stack.pop() {
                    free.push(frame.cursor);
                }
                continue;
            }
            Err(error) => {
                producer.gap(key, Issue::from_io(&error))?;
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
            let bytes = u64::try_from(entry.len).ok();
            producer.file(key, entry.name, entry.attributes, bytes)?;
            continue;
        }
        if entry.reparse {
            producer.skipped(key, entry.name, entry.attributes, Issue::REPARSE)?;
            continue;
        }
        let child = match frame.work.directory.child(entry.name) {
            Ok(OpenDirectory::Ready(child)) => Ok(child),
            Ok(OpenDirectory::Reparse) => Err(Issue::REPARSE),
            Err(error) => Err(Issue::from_io(&error)),
        };
        match child {
            Ok(child) => {
                let work = Work {
                    directory: child,
                    key: producer.directory(key, entry.name, entry.attributes)?,
                };
                let local = if pool.has_slot() {
                    // Publish the directory before another worker can emit its children.
                    producer.flush()?;
                    pool.keep_local(work)
                } else {
                    Some(work)
                };
                if let Some(local) = local {
                    let mut cursor = free.pop().unwrap_or_else(Cursor::new);
                    cursor.reset();
                    stack.push(Frame {
                        work: local,
                        cursor,
                    });
                }
            }
            Err(issue) => {
                producer.skipped(key, entry.name, entry.attributes, issue)?;
            }
        }
    }
    Ok(())
}

fn worker(pool: &Pool, mut producer: Producer<'_>, cancelled: &AtomicBool) -> io::Result<()> {
    while let Some((_job, root)) = pool.take(cancelled) {
        if let Err(error) = walk(pool, root, &mut producer, cancelled) {
            if error.kind() == io::ErrorKind::Interrupted && cancelled.load(Ordering::Relaxed) {
                return Ok(());
            }
            return Err(error);
        }
    }
    if let Err(error) = producer.flush()
        && !(error.kind() == io::ErrorKind::Interrupted && cancelled.load(Ordering::Relaxed))
    {
        return Err(error);
    }
    Ok(())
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

fn apply_change(
    data: &Mutex<ScanData>,
    generation: ScanId,
    batch: Batch,
    last_finalize: &mut Instant,
    finalize_interval: &mut Duration,
) -> Batch {
    let mut data = lock_data(data);
    let (_, batch) = data.accept_change(generation, batch);
    if last_finalize.elapsed() >= *finalize_interval {
        let started = Instant::now();
        data.tree.finalize();
        *finalize_interval = next_finalize_interval(*finalize_interval, started.elapsed());
        *last_finalize = Instant::now();
    }
    drop(data);
    batch
}

fn utf16(text: &str) -> Vec<u16> {
    text.encode_utf16().collect()
}

struct FailedRoot {
    label: String,
    issue: Issue,
    message: String,
}

fn publish_roots(
    producer: &mut Producer<'_>,
    opened: Vec<(String, Directory)>,
    failed: &[FailedRoot],
    works: &mut Vec<Work>,
) -> io::Result<()> {
    for (label, directory) in opened {
        let key = producer.directory(0, &utf16(&label), 0)?;
        works.push(Work { directory, key });
    }
    for root in failed {
        producer.skipped(0, &utf16(&root.label), 0, root.issue)?;
    }
    producer.seal(0)?;
    producer.flush()
}

fn drain_messages(receiver: &ChangeReceiver, data: &Mutex<ScanData>) {
    while let Some(message) = receiver.recv() {
        let terminal = matches!(message, Message::Terminal(_));
        let mut data = lock_data(data);
        let _ = data.accept(message);
        if terminal {
            break;
        }
    }
}

struct PoolRun {
    generation: ScanId,
    sender: ChangeSender,
    receiver: ChangeReceiver,
    data: Arc<Mutex<ScanData>>,
    cancelled: Arc<AtomicBool>,
}

fn drive_pool(pool: &Pool, workers: usize, next_key: &AtomicUsize, run: PoolRun) {
    let PoolRun {
        generation,
        sender,
        receiver,
        data,
        cancelled,
    } = run;
    let remaining = AtomicUsize::new(workers);
    let (recycle_sender, recycle_receiver) = bounded::<Batch>(workers.saturating_mul(2).max(1));
    thread::scope(|scope| {
        let mut handles = Vec::new();
        for id in 0..workers {
            let sender = sender.clone();
            let recycle = recycle_receiver.clone();
            let remaining_ref = &remaining;
            let cancelled_ref = cancelled.as_ref();
            let pool_ref = pool;
            let next_key_ref = next_key;
            match thread::Builder::new()
                .name(format!("disk-scan-{id}"))
                .spawn_scoped(scope, move || {
                    let _guard = WorkerCount(remaining_ref);
                    let producer =
                        Producer::new(sender, next_key_ref, cancelled_ref).with_recycle(recycle);
                    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        let _ = worker(pool_ref, producer, cancelled_ref);
                    }));
                }) {
                Ok(handle) => handles.push(handle),
                Err(_) => {
                    remaining.fetch_sub(1, Ordering::Release);
                }
            }
        }

        let mut last_finalize = Instant::now();
        let mut finalize_interval = FINALIZE_INTERVAL;
        loop {
            let batch = match receiver.receiver.try_recv() {
                Ok(batch) => Some(batch),
                Err(TryRecvError::Empty) => {
                    if remaining.load(Ordering::Acquire) == 0 {
                        break;
                    }
                    match receiver.receiver.recv_timeout(SESSION_POLL) {
                        Ok(batch) => Some(batch),
                        Err(RecvTimeoutError::Timeout) => None,
                        Err(RecvTimeoutError::Disconnected) => break,
                    }
                }
                Err(TryRecvError::Disconnected) => break,
            };
            if let Some(batch) = batch {
                let recycled = apply_change(
                    &data,
                    generation,
                    batch,
                    &mut last_finalize,
                    &mut finalize_interval,
                );
                let _ = recycle_sender.try_send(recycled);
            }
        }
        while let Ok(batch) = receiver.receiver.try_recv() {
            let recycled = apply_change(
                &data,
                generation,
                batch,
                &mut last_finalize,
                &mut finalize_interval,
            );
            let _ = recycle_sender.try_send(recycled);
        }

        // Terminal acceptance finalizes once and derives Partial from gaps and issues.
        let status = if cancelled.load(Ordering::Relaxed) {
            TerminalStatus::Canceled
        } else {
            TerminalStatus::Complete
        };
        sender.finish(status, None);
        drain_messages(&receiver, &data);
        for handle in handles {
            let _ = handle.join();
        }
    });
}

fn run_roots(
    roots: Vec<PathBuf>,
    workers: usize,
    generation: ScanId,
    data: Arc<Mutex<ScanData>>,
    cancelled: Arc<AtomicBool>,
) {
    let root_count = roots.len();
    let mut opened = Vec::new();
    let mut failed = Vec::new();
    for root in roots {
        let label = root.display().to_string();
        match Directory::root(&root) {
            Ok(directory) => opened.push((label, directory)),
            Err(error) => failed.push(FailedRoot {
                label,
                issue: Issue::from_io(&error),
                message: error.to_string(),
            }),
        }
    }
    if opened.is_empty() {
        let reason = if root_count == 1 && !failed.is_empty() {
            failed[0].message.clone()
        } else {
            let first = failed
                .first()
                .map_or("brak korzeni", |root| root.message.as_str());
            format!("Nie udało się otworzyć żadnego dysku: {first}")
        };
        let mut data = lock_data(&data);
        let _ = data.accept(Message::Terminal(Terminal {
            generation,
            status: TerminalStatus::RootFailed,
            reason: Some(reason),
        }));
        return;
    }
    let workers = workers.clamp(1, 256);
    let (sender, receiver) = channel(generation, workers * 4);
    let next_key = AtomicUsize::new(1);
    let mut works = Vec::with_capacity(opened.len());
    let setup = {
        let mut producer = Producer::new(sender.clone(), &next_key, &cancelled);
        publish_roots(&mut producer, opened, &failed, &mut works)
    };
    if let Err(error) = setup {
        let status = if cancelled.load(Ordering::Relaxed) {
            TerminalStatus::Canceled
        } else {
            TerminalStatus::Partial
        };
        sender.finish(status, Some(error.to_string()));
        drain_messages(&receiver, &data);
        return;
    }
    let pool = Pool::new_many(works, workers);
    let run = PoolRun {
        generation,
        sender,
        receiver,
        data,
        cancelled,
    };
    drive_pool(&pool, workers, &next_key, run);
}

fn run_session(
    root: PathBuf,
    workers: usize,
    generation: ScanId,
    data: Arc<Mutex<ScanData>>,
    cancelled: Arc<AtomicBool>,
) {
    let root_directory = match Directory::root(&root) {
        Ok(directory) => directory,
        Err(error) => {
            let mut data = lock_data(&data);
            let _ = data.accept(Message::Terminal(Terminal {
                generation,
                status: TerminalStatus::RootFailed,
                reason: Some(error.to_string()),
            }));
            return;
        }
    };
    let workers = workers.clamp(1, 256);
    let (sender, receiver) = channel(generation, workers * 4);
    let pool = Pool::new(root_directory, workers);
    let next_key = AtomicUsize::new(1);
    let run = PoolRun {
        generation,
        sender,
        receiver,
        data,
        cancelled,
    };
    drive_pool(&pool, workers, &next_key, run);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tree::{Aggregate, NodeId};
    use crossbeam_channel::bounded;
    use std::fs;
    use std::path::Path;
    use std::process::Command;
    use std::time::Instant;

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

    fn file_batch(name: u16, bytes: u64) -> Batch {
        Batch {
            events: vec![Event::File {
                parent: 0,
                units: 1,
                attributes: 0,
                bytes: Some(bytes),
            }],
            names: vec![name],
        }
    }

    #[test]
    fn channel_preserves_order_and_applies_backpressure() {
        let generation = ScanId::next();
        let (sender, receiver) = channel(generation, 2);
        let cancelled = AtomicBool::new(false);
        sender
            .send(file_batch(u16::from(b'a'), 1), &cancelled)
            .unwrap();
        sender
            .send(file_batch(u16::from(b'b'), 2), &cancelled)
            .unwrap();
        let (started_tx, started_rx) = bounded(1);
        let (done_tx, done_rx) = bounded(1);
        let handle = thread::spawn(move || {
            let cancelled = AtomicBool::new(false);
            started_tx.send(()).unwrap();
            for (name, bytes) in [(b'c', 3_u64), (b'd', 4), (b'e', 5)] {
                sender
                    .send(file_batch(u16::from(name), bytes), &cancelled)
                    .unwrap();
            }
            sender.finish(TerminalStatus::Complete, None);
            done_tx.send(()).unwrap();
        });
        started_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(
            done_rx.recv_timeout(Duration::from_millis(50)).is_err(),
            "producer finished while the channel was full"
        );

        let mut messages = Vec::new();
        while let Some(message) = receiver.recv() {
            messages.push(message);
        }
        handle.join().unwrap();

        assert_eq!(messages.len(), 6);
        let mut names = Vec::new();
        let mut bytes = Vec::new();
        for message in &messages[..5] {
            match message {
                Message::Change {
                    generation: actual,
                    batch,
                } => {
                    assert_eq!(*actual, generation);
                    assert_eq!(batch.events.len(), 1);
                    names.push(batch.names[0]);
                    match &batch.events[0] {
                        Event::File {
                            bytes: Some(value), ..
                        } => bytes.push(*value),
                        _ => panic!("expected a file event"),
                    }
                }
                _ => panic!("expected a change"),
            }
        }
        let expected: Vec<u16> = "abcde".encode_utf16().collect();
        assert_eq!(names, expected);
        assert_eq!(bytes, [1, 2, 3, 4, 5]);
        match &messages[5] {
            Message::Terminal(terminal) => {
                assert_eq!(terminal.generation, generation);
                assert_eq!(terminal.status, TerminalStatus::Complete);
                assert_eq!(terminal.reason, None);
            }
            _ => panic!("expected a terminal"),
        }
        assert!(receiver.recv().is_none());
    }

    #[test]
    fn cancellation_unblocks_full_channel_and_keeps_accepted_data() {
        let generation = ScanId::next();
        let (sender, receiver) = channel(generation, 2);
        let cancelled = AtomicBool::new(false);
        sender
            .send(file_batch(u16::from(b'a'), 11), &cancelled)
            .unwrap();
        sender
            .send(file_batch(u16::from(b'b'), 6), &cancelled)
            .unwrap();
        let (started_tx, started_rx) = bounded(1);
        let (finished_tx, finished_rx) = bounded(1);
        let (outcome, delay) = thread::scope(|scope| {
            let sender = sender.clone();
            let cancelled = &cancelled;
            scope.spawn(move || {
                started_tx.send(()).unwrap();
                let result = sender.send(file_batch(u16::from(b'c'), 200), cancelled);
                finished_tx
                    .send(result.map_err(|error| error.kind()))
                    .unwrap();
            });
            started_rx.recv_timeout(Duration::from_secs(2)).unwrap();
            assert!(
                finished_rx.recv_timeout(Duration::from_millis(50)).is_err(),
                "producer did not wait on the full channel"
            );
            let start = Instant::now();
            cancelled.store(true, Ordering::Relaxed);
            let outcome = finished_rx.recv_timeout(Duration::from_millis(500));
            let delay = start.elapsed();
            if outcome.is_err() {
                let _ = receiver.receiver.try_recv();
            }
            (outcome.unwrap(), delay)
        });
        assert_eq!(outcome, Err(io::ErrorKind::Interrupted));
        assert!(delay <= Duration::from_millis(500));

        sender.finish(TerminalStatus::Canceled, None);
        let mut data = ScanData::new(generation);
        let mut sequence = Vec::new();
        while let Some(message) = receiver.recv() {
            match &message {
                Message::Change { batch, .. } => sequence.push(batch.names[0]),
                Message::Terminal(terminal) => {
                    assert_eq!(terminal.generation, generation);
                    assert_eq!(terminal.status, TerminalStatus::Canceled);
                    sequence.push(u16::MAX);
                }
            }
            assert!(data.accept(message));
        }
        assert_eq!(sequence, vec![u16::from(b'a'), u16::from(b'b'), u16::MAX]);
        assert_eq!(data.phase, ScanPhase::Canceled);
        assert_eq!(
            data.terminal.as_ref().unwrap().status,
            TerminalStatus::Canceled
        );
        let root_total = data.tree.total(data.tree.root());
        assert_eq!(root_total.known_bytes, Some(17));
        assert!(root_total.incomplete);
        let names: Vec<u16> = data
            .tree
            .children(data.tree.root())
            .map(|id| data.tree.name(id)[0])
            .collect();
        assert_eq!(names, vec![u16::from(b'a'), u16::from(b'b')]);
    }

    #[test]
    fn controller_ignores_foreign_generations_and_freezes_after_terminal() {
        let old = ScanId::next();
        let current = ScanId::next();
        let mut controller = ScanController::new(current);

        assert!(!controller.accept(Message::Change {
            generation: old,
            batch: file_batch(u16::from(b'x'), 5),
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

        let gap_batch = Batch {
            events: vec![
                Event::Directory {
                    parent: 0,
                    units: 1,
                    attributes: 0,
                    state: DirectoryState::Skipped(Issue::REPARSE),
                },
                Event::Seal(0),
            ],
            names: vec![u16::from(b'r')],
        };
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
            batch: file_batch(u16::from(b'y'), 9),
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
        let unknown = Batch {
            events: vec![
                Event::File {
                    parent: 0,
                    units: 1,
                    attributes: 0,
                    bytes: None,
                },
                Event::Seal(0),
            ],
            names: vec![u16::from(b'u')],
        };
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
        let clean = Batch {
            events: vec![
                Event::File {
                    parent: 0,
                    units: 1,
                    attributes: 0,
                    bytes: Some(4),
                },
                Event::Seal(0),
            ],
            names: vec![u16::from(b'f')],
        };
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
        let batch = Batch {
            events: vec![
                Event::File {
                    parent: 0,
                    units: 1,
                    attributes: 0,
                    bytes: Some(10),
                },
                Event::Seal(0),
            ],
            names: vec![u16::from(b'f')],
        };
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
        let batch = Batch {
            events: vec![
                Event::File {
                    parent: 0,
                    units: 1,
                    attributes: 0,
                    bytes: Some(4),
                },
                Event::Seal(0),
            ],
            names: vec![u16::from(b'f')],
        };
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
    fn closed_channel_without_terminal_reports_protocol_failure() {
        let generation = ScanId::next();
        let (sender, receiver) = channel(generation, 2);
        let cancelled = AtomicBool::new(false);
        sender
            .send(file_batch(u16::from(b'a'), 1), &cancelled)
            .unwrap();
        drop(sender);
        match receiver.recv() {
            Some(Message::Change {
                generation: actual, ..
            }) => assert_eq!(actual, generation),
            other => panic!("expected a change, got {other:?}"),
        }
        match receiver.recv() {
            Some(Message::Terminal(terminal)) => {
                assert_eq!(terminal.generation, generation);
                assert_eq!(terminal.status, TerminalStatus::RootFailed);
                assert_eq!(
                    terminal.reason.as_deref(),
                    Some("skan zakończył się bez terminala")
                );
            }
            other => panic!("expected a terminal, got {other:?}"),
        }
        assert!(receiver.recv().is_none());

        let generation = ScanId::next();
        let (sender, receiver) = channel(generation, 1);
        drop(sender);
        let terminal = match receiver.recv() {
            Some(Message::Terminal(terminal)) => terminal,
            other => panic!("expected a terminal, got {other:?}"),
        };
        assert_eq!(terminal.generation, generation);
        assert_eq!(terminal.status, TerminalStatus::RootFailed);
        assert!(receiver.recv().is_none());
    }

    #[test]
    fn session_reports_missing_root_as_root_failed() {
        let temp = TempDir::new("missing-root");
        let missing = temp.path().join("missing-dir");
        let session = ScanSession::start(missing, 2);
        session.wait();
        let arc = session.data();
        let data = lock_data(&arc);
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
        let data = lock_data(&arc);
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
        let data = lock_data(&arc);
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
            let d = lock_data(&data);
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
        assert_eq!(folder.summary, "Pliki 2 · foldery 0");
        assert!(folder.lines.iter().any(|s| s == "Puste pliki 1"));
        let info = inspect(file);
        for prefix in [
            "Zapis ",
            "Przydzielono ",
            "ID ",
            "Dowiązania twarde 2",
            "Utworzono ",
            "Dostęp ",
            "Zmiana ",
        ] {
            assert!(
                info.lines.iter().any(|line| line.starts_with(prefix)),
                "{prefix}"
            );
        }
        fs::remove_file(root.join("sub/a.bin")).unwrap();
        assert_eq!(inspect(file).summary, "Metadane niedostępne");
        cancel.store(true, Ordering::Relaxed);
        assert!(crate::metadata::inspect(&data, root, sub, &cancel).is_none());
    }

    #[test]
    fn session_scans_empty_directory_completely() {
        let temp = TempDir::new("empty");
        let session = ScanSession::start(temp.path().to_path_buf(), 1);
        session.wait();
        let arc = session.data();
        let data = lock_data(&arc);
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
        let data = lock_data(&arc);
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
            let data = lock_data(&arc);
            (data.phase, data.revision)
        };
        assert_eq!(phase, ScanPhase::Complete);

        session.cancel();
        session.cancel();
        let data = lock_data(&arc);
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
        let data = lock_data(&arc);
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
    fn start_roots_reports_failed_root_as_gap() {
        let existing = TempDir::new("roots-ok");
        fs::write(existing.path().join("data.bin"), vec![0_u8; 512]).unwrap();
        let missing = existing.path().join("missing-root");
        let session =
            ScanSession::start_roots(vec![existing.path().to_path_buf(), missing.clone()], 2);
        session.wait();
        let arc = session.data();
        let data = lock_data(&arc);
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
        let data = lock_data(&arc);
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
        let data = lock_data(&arc);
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
            let data = lock_data(&arc);
            (data.phase, data.revision)
        };
        assert_eq!(phase, ScanPhase::Complete);

        session.cancel();
        session.cancel();
        let data = lock_data(&arc);
        assert_eq!(data.phase, phase);
        assert_eq!(data.revision, revision);
        assert_eq!(
            data.terminal.as_ref().unwrap().status,
            TerminalStatus::Complete
        );
    }

    #[test]
    fn producer_flush_preallocates_the_next_batch() {
        let generation = ScanId::next();
        let (sender, receiver) = channel(generation, 2);
        let next_key = AtomicUsize::new(1);
        let cancelled = AtomicBool::new(false);
        let mut producer = Producer::new(sender, &next_key, &cancelled);
        producer
            .file(0, &[u16::from(b'a')], 0, Some(4))
            .expect("file event enqueued");
        producer.flush().expect("batch sent");
        let batch = match receiver.recv() {
            Some(Message::Change { batch, .. }) => batch,
            other => panic!("expected a change, got {other:?}"),
        };
        assert_eq!(batch.events.len(), 1);
        assert!(producer.batch.events.capacity() >= BATCH_EVENTS);
        assert!(producer.batch.names.capacity() >= 2048);
    }

    #[test]
    fn apply_change_finalizes_only_after_interval() {
        let generation = ScanId::next();
        let data = Mutex::new(ScanData::new(generation));
        let sealed_file = |name: u16, bytes: u64| Batch {
            events: vec![
                Event::File {
                    parent: 0,
                    units: 1,
                    attributes: 0,
                    bytes: Some(bytes),
                },
                Event::Seal(0),
            ],
            names: vec![name],
        };
        let mut last_finalize = Instant::now();
        let mut finalize_interval = FINALIZE_INTERVAL;
        apply_change(
            &data,
            generation,
            sealed_file(u16::from(b'a'), 10),
            &mut last_finalize,
            &mut finalize_interval,
        );
        {
            let guard = lock_data(&data);
            assert_eq!(guard.files, 1);
            assert_eq!(guard.known_bytes, 10);
            // The aggregate was not recomputed on a change inside the interval.
            let total = guard.tree.total(guard.tree.root());
            assert_eq!(total.known_bytes, Some(0));
            assert!(total.incomplete);
        }
        thread::sleep(FINALIZE_INTERVAL + Duration::from_millis(5));
        apply_change(
            &data,
            generation,
            sealed_file(u16::from(b'b'), 5),
            &mut last_finalize,
            &mut finalize_interval,
        );
        let guard = lock_data(&data);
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
    fn apply_change_returns_the_batch_for_recycling() {
        let generation = ScanId::next();
        let data = Mutex::new(ScanData::new(generation));
        let mut last_finalize = Instant::now();
        let mut finalize_interval = FINALIZE_INTERVAL;
        let batch = Batch {
            events: vec![
                Event::File {
                    parent: 0,
                    units: 1,
                    attributes: 0,
                    bytes: Some(7),
                },
                Event::Seal(0),
            ],
            names: vec![u16::from(b'f')],
        };
        let events_capacity = batch.events.capacity();
        let names_capacity = batch.names.capacity();
        let returned = apply_change(
            &data,
            generation,
            batch,
            &mut last_finalize,
            &mut finalize_interval,
        );
        let guard = lock_data(&data);
        assert_eq!(guard.files, 1);
        assert_eq!(guard.known_bytes, 7);
        assert_eq!(guard.revision, 1);
        drop(guard);
        assert!(returned.events.is_empty());
        assert!(returned.names.is_empty());
        assert_eq!(returned.events.capacity(), events_capacity);
        assert_eq!(returned.names.capacity(), names_capacity);
    }

    #[test]
    fn foreign_change_returns_its_batch_cleared() {
        let current = ScanId::next();
        let per_generation = ScanId::next();
        let mut data = ScanData::new(current);
        let batch = file_batch(u16::from(b'x'), 5);
        let names_capacity = batch.names.capacity();
        let (accepted, returned) = data.accept_change(per_generation, batch);
        assert!(!accepted);
        assert_eq!(data.revision, 0);
        assert_eq!(data.files, 0);
        assert!(returned.events.is_empty());
        assert!(returned.names.is_empty());
        assert_eq!(returned.names.capacity(), names_capacity);
    }

    #[test]
    fn producer_reuses_batches_returned_to_the_recycle_channel() {
        let generation = ScanId::next();
        let (sender, receiver) = channel(generation, 4);
        let (recycle_sender, recycle_receiver) = bounded::<Batch>(1);
        let next_key = AtomicUsize::new(1);
        let cancelled = AtomicBool::new(false);
        let data = Mutex::new(ScanData::new(generation));
        let mut last_finalize = Instant::now();
        let mut finalize_interval = FINALIZE_INTERVAL;
        let mut producer =
            Producer::new(sender, &next_key, &cancelled).with_recycle(recycle_receiver);
        assert!(producer.batch.events.capacity() >= BATCH_EVENTS);
        assert!(producer.batch.names.capacity() >= BATCH_NAMES_PREALLOCATED);

        // Grow the first batch's name buffer so reuse is observable.
        let long_name: Vec<u16> = vec![u16::from(b'x'); BATCH_NAMES_PREALLOCATED + 1];
        producer
            .file(0, &long_name, 0, Some(1))
            .expect("file event enqueued");
        producer.flush().expect("first batch sent");
        let first = receiver.receiver.try_recv().expect("first batch received");
        let first_names_capacity = first.names.capacity();
        assert!(first_names_capacity > BATCH_NAMES_PREALLOCATED);
        let fresh_names_capacity = producer.batch.names.capacity();
        assert!(fresh_names_capacity >= BATCH_NAMES_PREALLOCATED);

        let returned = apply_change(
            &data,
            generation,
            first,
            &mut last_finalize,
            &mut finalize_interval,
        );
        assert!(returned.events.is_empty());
        assert!(returned.names.is_empty());
        recycle_sender
            .send(returned)
            .expect("recycled batch returned");

        // The next flush sends the fresh batch and reuses the recycled buffers
        // instead of allocating another pair.
        producer
            .file(0, &[u16::from(b'a')], 0, Some(2))
            .expect("second file event enqueued");
        producer.flush().expect("second batch sent");
        assert_eq!(producer.batch.events.len(), 0);
        assert_eq!(producer.batch.names.len(), 0);
        assert_eq!(producer.batch.names.capacity(), first_names_capacity);
        assert_ne!(producer.batch.names.capacity(), fresh_names_capacity);
        let second = receiver.receiver.try_recv().expect("second batch received");
        assert_eq!(second.events.len(), 1);
        assert_eq!(second.names, vec![u16::from(b'a')]);

        producer
            .file(0, &[u16::from(b'b')], 0, Some(3))
            .expect("third file event enqueued");
        producer.flush().expect("third batch sent");
        let third = receiver.receiver.try_recv().expect("third batch received");
        assert_eq!(third.events.len(), 1);
        assert_eq!(third.names, vec![u16::from(b'b')]);
        assert_eq!(third.names.capacity(), first_names_capacity);
    }
}
