use crate::tree::{NodeId, Tree};
use crossbeam_channel::{Receiver, SendTimeoutError, Sender};
use serde_json::{Value, json};
use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

const BATCH_EVENTS: usize = 256;
const BATCH_NAME_UNITS: usize = 32_768;
const LARGEST_CHILDREN: usize = 10;
const BACKPRESSURE_WAIT: Duration = Duration::from_millis(2);

#[derive(Clone, Copy)]
pub(crate) struct Issue {
    kind: &'static str,
    os_code: Option<i32>,
}

impl Issue {
    pub(crate) const REPARSE: Self = Self {
        kind: "reparse",
        os_code: None,
    };

    pub(crate) fn from_error(error: &io::Error) -> Self {
        let kind = match error.kind() {
            io::ErrorKind::PermissionDenied => "access_denied",
            io::ErrorKind::NotFound => "not_found",
            _ => "directory_io",
        };
        Self {
            kind,
            os_code: error.raw_os_error(),
        }
    }
}

enum Event {
    File {
        parent: usize,
        units: usize,
        bytes: Option<u64>,
    },
    Directory {
        parent: usize,
        units: usize,
        state: DirectoryState,
    },
    Seal(usize),
    Gap(usize, Issue),
}

enum DirectoryState {
    Scheduled(usize),
    Skipped(Issue),
}

#[derive(Default)]
pub(crate) struct Batch {
    events: Vec<Event>,
    names: Vec<u16>,
}

impl Batch {
    fn empty_preallocated() -> Self {
        Self {
            events: Vec::with_capacity(BATCH_EVENTS),
            names: Vec::with_capacity(2048),
        }
    }
}

pub(crate) struct Producer<'a> {
    sender: Sender<Batch>,
    next_key: &'a AtomicUsize,
    cancelled: &'a AtomicBool,
    batch: Batch,
}

impl<'a> Producer<'a> {
    pub(crate) fn new(
        sender: Sender<Batch>,
        next_key: &'a AtomicUsize,
        cancelled: &'a AtomicBool,
    ) -> Self {
        Self {
            sender,
            next_key,
            cancelled,
            batch: Batch::empty_preallocated(),
        }
    }

    pub(crate) fn file(
        &mut self,
        parent: usize,
        name: &[u16],
        bytes: Option<u64>,
    ) -> io::Result<()> {
        self.push(
            Event::File {
                parent,
                units: name.len(),
                bytes,
            },
            name,
        )
    }

    pub(crate) fn directory(&mut self, parent: usize, name: &[u16]) -> io::Result<usize> {
        let key = self.next_key.fetch_add(1, Ordering::Relaxed);
        self.push(
            Event::Directory {
                parent,
                units: name.len(),
                state: DirectoryState::Scheduled(key),
            },
            name,
        )?;
        Ok(key)
    }

    pub(crate) fn skipped(&mut self, parent: usize, name: &[u16], issue: Issue) -> io::Result<()> {
        self.push(
            Event::Directory {
                parent,
                units: name.len(),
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
        let batch = std::mem::take(&mut self.batch);
        self.batch = Batch::empty_preallocated();
        send_batch(&self.sender, batch, self.cancelled, || {})
    }
}

fn send_batch(
    sender: &Sender<Batch>,
    mut batch: Batch,
    cancelled: &AtomicBool,
    mut on_timeout: impl FnMut(),
) -> io::Result<()> {
    while !cancelled.load(Ordering::Relaxed) {
        match sender.send_timeout(batch, BACKPRESSURE_WAIT) {
            Ok(()) => return Ok(()),
            Err(SendTimeoutError::Disconnected(_)) => {
                return Err(io::Error::other("tree reducer disconnected"));
            }
            Err(SendTimeoutError::Timeout(pending)) => {
                batch = pending;
                on_timeout();
            }
        }
    }
    Err(io::ErrorKind::Interrupted.into())
}

pub(crate) struct CapturedTree {
    pub(crate) tree: Tree,
    issues: Vec<(NodeId, Issue)>,
}

impl CapturedTree {
    pub(crate) fn finish(&mut self, cancelled: bool) {
        if cancelled {
            self.tree.mark_gap(self.tree.root());
        }
        self.tree.finalize();
    }
}

pub(crate) fn reduce(receiver: Receiver<Batch>) -> CapturedTree {
    let mut tree = Tree::new();
    let mut issues = Vec::new();
    let mut directories = vec![Some(tree.root())];
    let mut limited = false;
    for batch in receiver {
        if limited {
            continue;
        }
        let mut names = batch.names.as_slice();
        for event in batch.events {
            if tree.full() && matches!(event, Event::File { .. } | Event::Directory { .. }) {
                limited = true;
                tree.mark_gap(tree.root());
                issues.push((
                    tree.root(),
                    Issue {
                        kind: "node_limit",
                        os_code: None,
                    },
                ));
                break;
            }
            match event {
                Event::File {
                    parent,
                    units,
                    bytes,
                } => {
                    let (name, rest) = names.split_at(units);
                    names = rest;
                    let id = tree.add_file(directory_id(&directories, parent), name, bytes);
                    if bytes.is_none() {
                        issues.push((
                            id,
                            Issue {
                                kind: "unknown_size",
                                os_code: None,
                            },
                        ));
                    }
                }
                Event::Directory {
                    parent,
                    units,
                    state,
                } => {
                    let (name, rest) = names.split_at(units);
                    names = rest;
                    let id = tree.add_dir(directory_id(&directories, parent), name);
                    match state {
                        DirectoryState::Scheduled(key) => {
                            if key >= directories.len() {
                                directories.resize(key + 1, None);
                            }
                            directories[key] = Some(id);
                        }
                        DirectoryState::Skipped(issue) => issues.push((id, issue)),
                    }
                }
                Event::Seal(key) => tree.seal_dir(directory_id(&directories, key)),
                Event::Gap(key, issue) => {
                    let id = directory_id(&directories, key);
                    tree.mark_gap(id);
                    issues.push((id, issue));
                }
            }
        }
    }
    CapturedTree { tree, issues }
}

fn directory_id(directories: &[Option<NodeId>], key: usize) -> NodeId {
    directories[key].expect("directory announced before its work was shared")
}

pub(crate) fn summary(capture: &CapturedTree, path: &Path) -> Value {
    let tree = &capture.tree;
    let total = tree.total(tree.root());
    let mut largest = Vec::with_capacity(LARGEST_CHILDREN + 1);
    for child in tree.children(tree.root()) {
        let bytes = tree.total(child).known_bytes;
        let position = largest.partition_point(|&(previous, previous_bytes)| {
            previous_bytes > bytes
                || (previous_bytes == bytes && tree.name(previous) <= tree.name(child))
        });
        if position < LARGEST_CHILDREN {
            largest.insert(position, (child, bytes));
            largest.truncate(LARGEST_CHILDREN);
        }
    }
    let children: Vec<_> = largest
        .into_iter()
        .map(|(id, _)| {
            let total = tree.total(id);
            let known_bytes = total
                .known_bytes
                .filter(|bytes| !total.incomplete || *bytes != 0);
            json!({
                "name": String::from_utf16_lossy(tree.name(id)),
                "path": tree.path(id, path).to_string_lossy(),
                "directory": tree.is_dir(id),
                "known_bytes": known_bytes,
                "incomplete": total.incomplete,
                "overflow": total.overflow,
            })
        })
        .collect();
    let coverage_issues: Vec<_> = capture
        .issues
        .iter()
        .map(|(id, issue)| {
            json!({
                "path": tree.path(*id, path).to_string_lossy(),
                "kind": issue.kind,
                "os_code": issue.os_code,
            })
        })
        .collect();
    json!({
        "entries_including_root": tree.len(),
        "known_bytes": total.known_bytes,
        "incomplete": total.incomplete,
        "overflow": total.overflow,
        "largest_children": children,
        "coverage_issues": coverage_issues,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossbeam_channel::bounded;
    use std::thread;
    use std::time::Instant;

    fn file_batch(name: u16, bytes: u64) -> Batch {
        Batch {
            events: vec![Event::File {
                parent: 0,
                units: 1,
                bytes: Some(bytes),
            }],
            names: vec![name],
        }
    }

    #[test]
    fn producer_keeps_preallocated_batches_across_flushes() {
        let (sender, receiver) = bounded(2);
        let next_key = AtomicUsize::new(1);
        let cancelled = AtomicBool::new(false);
        let mut producer = Producer::new(sender, &next_key, &cancelled);
        let assert_preallocated = |batch: &Batch| {
            assert!(batch.events.capacity() >= BATCH_EVENTS);
            assert!(batch.names.capacity() >= 2048);
        };
        assert_preallocated(&producer.batch);
        producer.file(0, &[u16::from(b'a')], Some(7)).unwrap();
        producer.flush().unwrap();
        assert_preallocated(&producer.batch);
        let sent = receiver.try_recv().expect("flushed batch");
        assert_eq!(sent.events.len(), 1);
        assert_eq!(sent.names, [u16::from(b'a')]);
        producer.flush().unwrap();
        assert!(receiver.try_recv().is_err());
        assert_preallocated(&producer.batch);
    }

    #[test]
    fn cancellation_unblocks_a_full_channel_and_keeps_accepted_data() {
        let cancelled = AtomicBool::new(false);
        let (sender, receiver) = bounded(2);
        assert!(sender.send(file_batch(b'a'.into(), 11)).is_ok());
        let mut accepted = file_batch(b'b'.into(), 6);
        accepted.events.push(Event::Seal(0));
        assert!(sender.send(accepted).is_ok());
        let (full, saw_full) = bounded(1);
        let (finished, worker_done) = bounded(1);
        let (start, producer_delay) = thread::scope(|scope| {
            let cancelled = &cancelled;
            scope.spawn(move || {
                let result = send_batch(&sender, file_batch(b'c'.into(), 200), cancelled, || {
                    let _ = full.try_send(());
                });
                drop(sender);
                finished.send(result.map_err(|error| error.kind())).unwrap();
            });
            let waiting = saw_full.recv_timeout(Duration::from_secs(2));
            let start = Instant::now();
            cancelled.store(true, Ordering::Relaxed);
            let deadline = Duration::from_millis(500);
            let outcome = worker_done.recv_timeout(deadline);
            if outcome.is_err() {
                let _ = receiver.try_recv();
            }
            assert!(waiting.is_ok(), "producer did not observe a full channel");
            assert_eq!(outcome.unwrap(), Err(io::ErrorKind::Interrupted));
            (start, start.elapsed())
        });
        let mut snapshot = reduce(receiver);
        snapshot.finish(true);
        assert_eq!(snapshot.tree.len(), 3);
        let names: Vec<_> = snapshot
            .tree
            .children(snapshot.tree.root())
            .map(|id| snapshot.tree.name(id)[0])
            .collect();
        assert_eq!(names, [u16::from(b'a'), u16::from(b'b')]);
        let total = snapshot.tree.total(snapshot.tree.root());
        assert_eq!(total.known_bytes, Some(17));
        assert!(total.incomplete);
        assert!(!total.overflow);
        let delay = start.elapsed();
        assert!(delay <= Duration::from_millis(500));
        println!(
            "producer cancelled after {:.3} ms; reduced and finalised after {:.3} ms; accepted bytes: 17",
            producer_delay.as_secs_f64() * 1000.0,
            delay.as_secs_f64() * 1000.0
        );
    }
}
