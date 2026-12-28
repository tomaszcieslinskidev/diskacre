//! Opt-in per-session diagnostics. The scan only submits numeric snapshots.
//! File I/O is isolated from the scan lock and the UI thread.
use crate::{
    profile::{MemorySample, current_memory},
    scan::ScanData,
};
use crossbeam_channel::{Sender, bounded};
use std::{
    fs::File,
    io::{self, Write},
    path::Path,
    sync::{Arc, Weak},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

#[derive(Default, Copy, Clone)]
pub struct Scan {
    pub id: u64,
    pub phase: &'static str,
    pub files: u64,
    pub dirs: u64,
    pub nodes: usize,
    pub nodes_cap: usize,
    pub names: usize,
    pub names_cap: usize,
    pub auxiliary: usize,
}
#[derive(Default, Copy, Clone)]
pub struct View {
    pub rows: usize,
    pub rows_bytes: usize,
    pub index: usize,
    pub filters: usize,
    pub map: usize,
    pub metadata: usize,
    pub cached: usize,
}

const HEADER: &str = "ms;event;scan;phase;files;dirs;working_set_B;peak_working_set_B;private_B;nodes_used_B;nodes_capacity_B;names_used_B;names_capacity_B;scan_aux_B;rows;rows_est_B;row_index_est_B;filters_B;map_est_B;metadata_entries;metadata_est_B;dropped";
struct Sample {
    ms: u128,
    event: &'static str,
    scan: Scan,
    view: Option<View>,
    mem: MemorySample,
    dropped: u64,
}
impl Sample {
    fn write(&self, out: &mut impl Write) -> io::Result<()> {
        let s = self.scan;
        let m = self.mem;
        write!(
            out,
            "{};{};{};{};{};{};{};{};{};{};{};{};{};{};",
            self.ms,
            self.event,
            s.id,
            s.phase,
            s.files,
            s.dirs,
            m.working_set_bytes,
            m.peak_working_set_bytes,
            m.private_bytes,
            s.nodes,
            s.nodes_cap,
            s.names,
            s.names_cap,
            s.auxiliary
        )?;
        if let Some(v) = self.view {
            write!(
                out,
                "{};{};{};{};{};{};{};",
                v.rows, v.rows_bytes, v.index, v.filters, v.map, v.cached, v.metadata
            )?;
        } else {
            write!(out, ";;;;;;;")?;
        }
        writeln!(out, "{}", self.dropped)
    }
}

struct Sink {
    tx: Sender<Sample>,
    start: Instant,
    dropped: std::sync::atomic::AtomicU64,
}
impl Sink {
    fn sample(&self, event: &'static str, scan: Scan, view: Option<View>) -> MemorySample {
        use std::sync::atomic::Ordering::Relaxed;
        let mem = current_memory();
        let sample = Sample {
            ms: self.start.elapsed().as_millis(),
            event,
            scan,
            view,
            mem,
            dropped: self.dropped.load(Relaxed),
        };
        if self.tx.try_send(sample).is_err() {
            self.dropped.fetch_add(1, Relaxed);
        }
        mem
    }
}

pub struct Probe {
    dest: Weak<Sink>,
    last: Instant,
    capacity: (usize, usize),
}
impl Probe {
    pub fn record(&mut self, scan: Scan, event: Option<&'static str>) {
        let cap = (scan.nodes_cap, scan.names_cap);
        let event = match event {
            Some(e) => e,
            None if cap != self.capacity => "grow",
            None if self.last.elapsed() >= Duration::from_millis(100) => "scan",
            _ => return,
        };
        self.last = Instant::now();
        self.capacity = cap;
        if let Some(s) = self.dest.upgrade() {
            s.sample(event, scan, None);
        }
    }
}

pub struct Logger {
    sink: Option<Arc<Sink>>,
    writer: Option<JoinHandle<io::Result<()>>>,
}
impl Logger {
    pub fn start(path: &Path) -> io::Result<Self> {
        let mut file = File::create_new(path)?;
        writeln!(file, "{HEADER}")?;
        let (tx, rx) = bounded::<Sample>(128);
        let writer = thread::Builder::new()
            .name("ram-csv".into())
            .spawn(move || {
                let mut out = io::BufWriter::new(file);
                for sample in rx {
                    sample.write(&mut out)?;
                    out.flush()?;
                }
                Ok(())
            })?;
        let sink = Arc::new(Sink {
            tx,
            start: Instant::now(),
            dropped: Default::default(),
        });
        sink.sample("start", Scan::default(), None);
        Ok(Self {
            sink: Some(sink),
            writer: Some(writer),
        })
    }
    pub fn attach(&self, data: &mut ScanData) {
        let mut probe = Probe {
            dest: Arc::downgrade(self.sink.as_ref().unwrap()),
            last: Instant::now(),
            capacity: (0, 0),
        };
        probe.record(
            data.memory(),
            Some(if data.phase.is_terminal() {
                "terminal"
            } else {
                "attach"
            }),
        );
        data.ram = Some(probe);
    }
    #[cfg(feature = "gui")]
    pub fn view(&self, event: &'static str, scan: Scan, view: View) -> MemorySample {
        self.sink.as_ref().unwrap().sample(event, scan, Some(view))
    }
    #[cfg(feature = "gui")]
    pub fn failed(&self) -> bool {
        self.writer.as_ref().is_some_and(|w| w.is_finished())
    }
    pub fn finish(mut self) -> io::Result<()> {
        self.close()
    }
    fn close(&mut self) -> io::Result<()> {
        if let Some(sink) = self.sink.take() {
            sink.sample("stop", Scan::default(), None);
        }
        if let Some(w) = self.writer.take() {
            w.join()
                .map_err(|_| io::Error::other("RAM writer failed"))??;
        }
        Ok(())
    }
}
impl Drop for Logger {
    fn drop(&mut self) {
        let _ = self.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scan::ScanId;
    #[test]
    fn ram_csv_preserves_existing_files_and_excludes_names() {
        let path = std::env::temp_dir().join(format!(
            "ram-test-{}-{}.csv",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let log = Logger::start(&path).unwrap();
        assert!(Logger::start(&path).is_err());
        let mut data = ScanData::new(ScanId::next());
        log.attach(&mut data);
        let private_name: Vec<_> = "hidden.txt".encode_utf16().collect();
        data.tree
            .add_file(data.tree.root(), &private_name, Some(91));
        let m = data.memory();
        assert!(m.nodes > 0 && m.nodes_cap >= m.nodes);
        assert_eq!(m.names, private_name.len() * 2);
        assert!(m.names_cap >= m.names);
        data.ram.as_mut().unwrap().record(m, None);
        #[cfg(feature = "gui")]
        log.view(
            "map",
            m,
            View {
                rows: 3,
                cached: 1,
                ..Default::default()
            },
        );
        log.finish().unwrap();
        let csv = std::fs::read_to_string(&path).unwrap();
        std::fs::remove_file(path).unwrap();
        assert!(!csv.contains("hidden.txt"));
        assert!(csv.contains(";grow;"));
        assert!(csv.lines().last().unwrap().contains(";stop;"));
        for row in csv.lines().skip(1) {
            let cols = row.split(';').collect::<Vec<_>>();
            assert_eq!(cols.len(), HEADER.split(';').count());
            assert_eq!(cols.last(), Some(&"0"));
            if cols[1] == "map" {
                assert_eq!(cols[14], "3");
                assert_eq!(cols[19], "1");
            }
        }
    }
}
