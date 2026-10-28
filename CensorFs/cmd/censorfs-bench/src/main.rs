//! Filesystem micro-benchmark: sequential/random I/O throughput & latency,
//! metadata ops. Runs against any directory — a CensorFS FUSE mount point or
//! a native ext4 directory as the control group. Zero dependencies beyond clap.
//!
//! Fairness note: seq/rand reads on ext4 may hit the kernel page cache, while
//! CensorFS writable views are mounted with FOPEN_DIRECT_IO (no page cache).
//! Read-side numbers therefore favour ext4; this matches real usage patterns.
//!
//! Multi-threading: `--threads N` splits rand/meta workloads across N worker
//! threads, each owning an independent file (or directory) so there is no
//! cross-thread sharing at the target filesystem level. Throughput is derived
//! from per-phase wall time (all threads), latency percentiles from merged
//! per-op samples.

use clap::Parser;
use std::fs::{self, File, OpenOptions};
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
use std::time::Instant;

#[derive(Debug, Parser)]
#[command(name = "censorfs-bench", about = "Filesystem micro-benchmark")]
struct Arguments {
    /// Working directory (a FUSE mount point or a native directory)
    #[arg(short, long)]
    target: std::path::PathBuf,
    /// Workloads to run: all | seq | rand | meta
    #[arg(long, default_value = "all")]
    workload: String,
    /// Sequential transfer size in MiB
    #[arg(long, default_value_t = 256)]
    seq_size_mib: u64,
    /// Sequential write/read block size in KiB
    #[arg(long, default_value_t = 1024)]
    seq_block_kib: u64,
    /// Random-I/O area size in MiB (per thread)
    #[arg(long, default_value_t = 64)]
    rand_size_mib: u64,
    /// Random-I/O block size in KiB (offsets are block-aligned)
    #[arg(long, default_value_t = 4)]
    rand_block_kib: u64,
    /// Number of files for metadata workloads (per thread)
    #[arg(long, default_value_t = 1000)]
    meta_count: usize,
    /// Parallel worker threads for rand/meta workloads
    #[arg(long, default_value_t = 1)]
    threads: usize,
    /// Run the full sweep matrix (seq sizes x rand/meta thread levels)
    #[arg(long)]
    sweep: bool,
    /// Emit machine-readable JSON instead of a table
    #[arg(long)]
    json: bool,
}

struct Samples(Vec<u128>); // per-op latency in ns

impl Samples {
    fn new(capacity: usize) -> Self {
        Self(Vec::with_capacity(capacity))
    }
    fn push(&mut self, nanos: u128) {
        self.0.push(nanos);
    }
    fn merge(all: Vec<Samples>) -> Samples {
        let mut merged =
            Samples(Vec::with_capacity(all.iter().map(|s| s.0.len()).sum()));
        for samples in all {
            merged.0.extend(samples.0);
        }
        merged
    }
    fn report(&self) -> Report {
        let mut values = self.0.clone();
        values.sort_unstable();
        let count = values.len();
        let sum: u128 = values.iter().sum();
        let percentile = |p: f64| -> u128 {
            let index = ((p / 100.0) * (count.max(1) - 1) as f64).round() as usize;
            values[index.min(count - 1)]
        };
        Report {
            count,
            mean_ns: if count == 0 { 0 } else { sum / count as u128 },
            p50_ns: percentile(50.0),
            p99_ns: percentile(99.0),
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct Report {
    count: usize,
    mean_ns: u128,
    p50_ns: u128,
    p99_ns: u128,
}

fn format_ns(nanos: u128) -> String {
    if nanos >= 1_000_000 {
        format!("{:.2}ms", nanos as f64 / 1_000_000.0)
    } else if nanos >= 1_000 {
        format!("{:.1}µs", nanos as f64 / 1_000.0)
    } else {
        format!("{}ns", nanos)
    }
}

fn random_seeded(index: u64) -> u64 {
    // xorshift64* — deterministic, cheap "random" offsets
    let mut x = index.wrapping_mul(0x9E3779B97F4A7C15) | 1;
    x ^= x >> 12;
    x ^= x << 25;
    x ^= x >> 27;
    x.wrapping_mul(0x2545F4914F6CDD1D)
}

fn rand_file(target: &std::path::Path, thread: usize) -> std::path::PathBuf {
    if thread == 0 {
        target.join("bench-rand.dat")
    } else {
        target.join(format!("bench-rand-t{thread}.dat"))
    }
}

/// Deterministic, block-aligned random offsets. Op count scales down for
/// larger blocks so both the op count stays statistically useful and the
/// total bytes per thread stay bounded (32MiB) — matching across block
/// sizes compares IOPS over an equal byte volume:
/// `iterations = min(16384, max(256, area / block * 4), 32MiB / block)`.
fn rand_offsets(size_mib: u64, block: usize) -> Vec<usize> {
    let area = (size_mib as usize).max(1) * 1024 * 1024;
    let blocks = (area / block.max(1)).max(1);
    let iterations = 16_384usize
        .min((blocks * 4).max(256))
        .min((32 * 1024 * 1024 / block.max(1)).max(16));
    (0..iterations)
        .map(|index| ((random_seeded(index as u64) as usize) % blocks) * block)
        .collect()
}

fn run_seq(target: &std::path::Path, size_mib: u64, block_bytes: usize) -> (f64, f64) {
    let path = target.join("bench-seq.dat");
    let block = vec![0xA5u8; block_bytes];
    let blocks = ((size_mib as usize).max(1) * 1024 * 1024) / block_bytes.max(1);

    let start = Instant::now();
    let file = File::create(&path).expect("create seq file");
    let mut writer = BufWriter::with_capacity(block_bytes, file);
    for block_data in std::iter::repeat(&block).take(blocks) {
        writer.write_all(block_data).expect("seq write");
    }
    writer.flush().expect("flush");
    drop(writer);
    File::open(&path).and_then(|f| f.sync_all()).ok();
    let write_seconds = start.elapsed().as_secs_f64();

    let start = Instant::now();
    let mut file = File::open(&path).expect("open seq file");
    let mut sink = vec![0u8; block_bytes];
    let mut total = 0usize;
    loop {
        let read = file.read(&mut sink).expect("seq read");
        if read == 0 {
            break;
        }
        total += read;
    }
    let read_seconds = start.elapsed().as_secs_f64();
    let _ = fs::remove_file(&path);
    assert_eq!(total, blocks * block_bytes, "seq read byte count mismatch");
    (
        size_mib as f64 / write_seconds,
        size_mib as f64 / read_seconds,
    )
}

/// Write phase of the random workload for one thread (own file, own offsets).
fn run_rand_write(target: &std::path::Path, size_mib: u64, block_bytes: usize, thread: usize) -> Samples {
    let path = rand_file(target, thread);
    let area = (size_mib as usize).max(1) * 1024 * 1024;
    let offsets = rand_offsets(size_mib, block_bytes);

    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(true)
        .open(&path)
        .expect("create rand file");
    file.set_len(area as u64).expect("resize rand file");

    let block = vec![0u8; block_bytes];
    let mut samples = Samples::new(offsets.len());
    for &offset in &offsets {
        let start = Instant::now();
        file.seek(SeekFrom::Start(offset as u64)).unwrap();
        file.write_all(&block).unwrap();
        samples.push(start.elapsed().as_nanos());
    }
    file.sync_all().ok();
    samples
}

/// Read phase of the random workload for one thread (same deterministic offsets).
fn run_rand_read(target: &std::path::Path, size_mib: u64, block_bytes: usize, thread: usize) -> Samples {
    let path = rand_file(target, thread);
    let offsets = rand_offsets(size_mib, block_bytes);
    let mut file = File::open(&path).expect("open rand file");
    let mut block = vec![0u8; block_bytes];
    let mut samples = Samples::new(offsets.len());
    for &offset in &offsets {
        let start = Instant::now();
        file.seek(SeekFrom::Start(offset as u64)).unwrap();
        file.read_exact(&mut block).unwrap();
        samples.push(start.elapsed().as_nanos());
    }
    let _ = fs::remove_file(&path);
    samples
}

/// Random workload across `threads` workers; returns merged per-op samples
/// plus per-phase wall time (all workers, writes and reads separately).
fn run_rand_threaded(
    target: &std::path::Path,
    size_mib: u64,
    block_bytes: usize,
    threads: usize,
) -> (Samples, Samples, f64, f64) {
    let threads = threads.max(1);
    let start = Instant::now();
    let writes: Vec<Samples> = std::thread::scope(|scope| {
        (0..threads)
            .map(|id| scope.spawn(move || run_rand_write(target, size_mib, block_bytes, id)))
            .collect::<Vec<_>>()
            .into_iter()
            .map(|handle| handle.join().expect("rand write worker"))
            .collect()
    });
    let wall_write = start.elapsed().as_secs_f64();

    let start = Instant::now();
    let reads: Vec<Samples> = std::thread::scope(|scope| {
        (0..threads)
            .map(|id| scope.spawn(move || run_rand_read(target, size_mib, block_bytes, id)))
            .collect::<Vec<_>>()
            .into_iter()
            .map(|handle| handle.join().expect("rand read worker"))
            .collect()
    });
    let wall_read = start.elapsed().as_secs_f64();

    (Samples::merge(writes), Samples::merge(reads), wall_write, wall_read)
}

fn meta_dir(target: &std::path::Path, thread: usize) -> std::path::PathBuf {
    if thread == 0 {
        target.join("bench-meta")
    } else {
        target.join(format!("bench-meta-t{thread}"))
    }
}

fn meta_file(directory: &std::path::Path, index: usize) -> std::path::PathBuf {
    directory.join(format!("f{index:05}.dat"))
}

/// Create phase: each thread fills its own directory with `count` small files.
fn run_meta_create(target: &std::path::Path, count: usize, thread: usize) -> Samples {
    let directory = meta_dir(target, thread);
    fs::create_dir_all(&directory).expect("create meta dir");
    let payload = vec![0x42u8; 1024];
    let mut samples = Samples::new(count);
    for index in 0..count {
        let start = Instant::now();
        let file = File::create(meta_file(&directory, index)).expect("create");
        let mut writer = BufWriter::new(file);
        writer.write_all(&payload).unwrap();
        writer.flush().unwrap();
        drop(writer);
        samples.push(start.elapsed().as_nanos());
    }
    samples
}

fn run_meta_stat(target: &std::path::Path, count: usize, thread: usize) -> Samples {
    let directory = meta_dir(target, thread);
    let mut samples = Samples::new(count);
    for index in 0..count {
        let start = Instant::now();
        let metadata = fs::metadata(meta_file(&directory, index)).expect("stat");
        assert_eq!(metadata.len(), 1024);
        samples.push(start.elapsed().as_nanos());
    }
    samples
}

fn run_meta_readdir(target: &std::path::Path, count: usize, thread: usize) -> Samples {
    let directory = meta_dir(target, thread);
    let start = Instant::now();
    let entries = fs::read_dir(&directory).expect("readdir").count();
    assert_eq!(entries, count, "readdir entry count");
    let mut samples = Samples::new(1);
    samples.push(start.elapsed().as_nanos());
    samples
}

fn run_meta_unlink(target: &std::path::Path, count: usize, thread: usize) -> Samples {
    let directory = meta_dir(target, thread);
    let mut samples = Samples::new(count);
    for index in 0..count {
        let start = Instant::now();
        fs::remove_file(meta_file(&directory, index)).expect("unlink");
        samples.push(start.elapsed().as_nanos());
    }
    let _ = fs::remove_dir(&directory);
    samples
}

/// Metadata workload across `threads` workers in per-phase barrier steps;
/// returns merged samples and per-phase wall time.
#[allow(clippy::type_complexity)]
fn run_meta_threaded(
    target: &std::path::Path,
    count: usize,
    threads: usize,
) -> (Samples, Samples, Samples, Samples, [f64; 4]) {
    let threads = threads.max(1);
    let phases: [fn(&std::path::Path, usize, usize) -> Samples; 4] = [
        run_meta_create,
        run_meta_stat,
        run_meta_readdir,
        run_meta_unlink,
    ];
    let mut merged: Vec<Samples> = Vec::with_capacity(4);
    let mut walls = [0.0f64; 4];
    for (phase, function) in phases.iter().enumerate() {
        let start = Instant::now();
        let results: Vec<Samples> = std::thread::scope(|scope| {
            (0..threads)
                .map(|id| scope.spawn(move || function(target, count, id)))
                .collect::<Vec<_>>()
                .into_iter()
                .map(|handle| handle.join().expect("meta worker"))
                .collect()
        });
        walls[phase] = start.elapsed().as_secs_f64();
        merged.push(Samples::merge(results));
    }
    let mut iter = merged.into_iter();
    (
        iter.next().unwrap(),
        iter.next().unwrap(),
        iter.next().unwrap(),
        iter.next().unwrap(),
        walls,
    )
}

#[derive(Debug, Clone)]
struct Row {
    name: &'static str,
    #[allow(dead_code)]
    unit: &'static str,
    value: String,
    mean: String,
    p50: String,
    p99: String,
}

fn record(
    rows: &mut Vec<Row>,
    json_rows: &mut Vec<serde_json_free::Row>,
    name: &'static str,
    unit: &'static str,
    value: String,
    report: Option<Report>,
    threads: usize,
    size_mib: u64,
    block_kib: u64,
) {
    json_rows.push(serde_json_free::Row {
        workload: name.to_string(),
        value: value.clone(),
        count: report.map(|r| r.count).unwrap_or(0),
        mean_ns: report.map(|r| r.mean_ns).unwrap_or(0),
        p50_ns: report.map(|r| r.p50_ns).unwrap_or(0),
        p99_ns: report.map(|r| r.p99_ns).unwrap_or(0),
        threads,
        size_mib,
        block_kib,
    });
    if let Some(report) = report {
        rows.push(Row {
            name,
            unit,
            value,
            mean: format_ns(report.mean_ns),
            p50: format_ns(report.p50_ns),
            p99: format_ns(report.p99_ns),
        });
    } else {
        rows.push(Row { name, unit, value, mean: "-".to_string(), p50: "-".to_string(), p99: "-".to_string() });
    }
}

fn main() {
    let arguments = Arguments::parse();
    let run_all = arguments.workload == "all";
    fs::create_dir_all(&arguments.target).expect("target directory");

    if arguments.sweep {
        run_sweep(&arguments);
        return;
    }

    let mut rows: Vec<Row> = Vec::new();
    let mut json_rows: Vec<serde_json_free::Row> = Vec::new();

    let run_seq_enabled = run_all || arguments.workload == "seq";
    let run_rand_enabled = run_all || arguments.workload == "rand";
    let run_meta_enabled = run_all || arguments.workload == "meta";

    if run_seq_enabled {
        let (write_mibs, read_mibs) = run_seq(&arguments.target, arguments.seq_size_mib, arguments.seq_block_kib as usize * 1024);
        record(&mut rows, &mut json_rows, "seq-write", "MB/s", format!("{write_mibs:.1}"), None, 1, arguments.seq_size_mib, arguments.seq_block_kib);
        record(&mut rows, &mut json_rows, "seq-read", "MB/s", format!("{read_mibs:.1}"), None, 1, arguments.seq_size_mib, arguments.seq_block_kib);
    }
    if run_rand_enabled {
        let (writes, reads, wall_write, wall_read) =
            run_rand_threaded(&arguments.target, arguments.rand_size_mib, arguments.rand_block_kib as usize * 1024, arguments.threads);
        let write_report = writes.report();
        let read_report = reads.report();
        let write_iops = write_report.count as f64 / wall_write.max(1e-9);
        let read_iops = read_report.count as f64 / wall_read.max(1e-9);
        record(&mut rows, &mut json_rows, "rand-write", "IOPS", format!("{write_iops:.0}"), Some(write_report), arguments.threads, arguments.rand_size_mib, arguments.rand_block_kib);
        record(&mut rows, &mut json_rows, "rand-read", "IOPS", format!("{read_iops:.0}"), Some(read_report), arguments.threads, arguments.rand_size_mib, arguments.rand_block_kib);
    }
    if run_meta_enabled {
        let (creates, stats, readdir, unlinks, walls) =
            run_meta_threaded(&arguments.target, arguments.meta_count, arguments.threads);
        let names = ["meta-create", "meta-stat", "meta-readdir", "meta-unlink"];
        let reports = [creates.report(), stats.report(), readdir.report(), unlinks.report()];
        for ((name, report), wall) in names.iter().zip(reports).zip(walls) {
            let qps = report.count as f64 / wall.max(1e-9);
            record(
                &mut rows,
                &mut json_rows,
                name,
                "QPS",
                format!("{qps:.0}"),
                Some(report),
                arguments.threads,
                arguments.meta_count as u64,
                0,
            );
        }
    }

    emit(&arguments.json, rows, json_rows);
}

/// Full sweep matrix; always emits JSON with dimension fields.
/// seq: size {1,8,32,128} MiB x block {64K,1M}; rand: block {4,64,1024} KiB
/// x threads {1,8} (8 MiB/thread to stay under the 256 MiB pending limit);
/// meta: threads {1,2,4,8}.
fn run_sweep(arguments: &Arguments) {
    let mut json_rows: Vec<serde_json_free::Row> = Vec::new();

    for size in [1u64, 8, 32, 128] {
        for block_kib in [64u64, 1024] {
            let (write_mibs, read_mibs) = run_seq(&arguments.target, size, block_kib as usize * 1024);
            record(&mut Vec::new(), &mut json_rows, "seq-write", "MB/s", format!("{write_mibs:.1}"), None, 1, size, block_kib);
            record(&mut Vec::new(), &mut json_rows, "seq-read", "MB/s", format!("{read_mibs:.1}"), None, 1, size, block_kib);
        }
    }

    for block_kib in [4u64, 64, 1024] {
        for threads in [1usize, 8] {
            let (writes, reads, wall_write, wall_read) =
                run_rand_threaded(&arguments.target, 8, block_kib as usize * 1024, threads);
            let write_report = writes.report();
            let read_report = reads.report();
            let write_iops = write_report.count as f64 / wall_write.max(1e-9);
            let read_iops = read_report.count as f64 / wall_read.max(1e-9);
            record(&mut Vec::new(), &mut json_rows, "rand-write", "IOPS", format!("{write_iops:.0}"), Some(write_report), threads, 8, block_kib);
            record(&mut Vec::new(), &mut json_rows, "rand-read", "IOPS", format!("{read_iops:.0}"), Some(read_report), threads, 8, block_kib);
        }
    }

    for threads in [1usize, 2, 4, 8] {
        let (creates, stats, readdir, unlinks, walls) =
            run_meta_threaded(&arguments.target, 1000, threads);
        let names = ["meta-create", "meta-stat", "meta-readdir", "meta-unlink"];
        let reports = [creates.report(), stats.report(), readdir.report(), unlinks.report()];
        for ((name, report), wall) in names.iter().zip(reports).zip(walls) {
            let qps = report.count as f64 / wall.max(1e-9);
            record(&mut Vec::new(), &mut json_rows, name, "QPS", format!("{qps:.0}"), Some(report), threads, 1000, 0);
        }
    }

    emit(&true, Vec::new(), json_rows);
}

fn emit(as_json: &bool, rows: Vec<Row>, json_rows: Vec<serde_json_free::Row>) {
    if *as_json {
        println!("[");
        for (index, row) in json_rows.iter().enumerate() {
            let comma = if index + 1 == json_rows.len() { "" } else { "," };
            println!(
            "  {{\"name\":\"{}\",\"value\":\"{}\",\"count\":{},\"mean_ns\":{},\"p50_ns\":{},\"p99_ns\":{},\"threads\":{},\"size_mib\":{},\"block_kib\":{}}}{comma}",
            row.workload, row.value, row.count, row.mean_ns, row.p50_ns, row.p99_ns, row.threads, row.size_mib, row.block_kib
        );
        }
        println!("]");
    } else {
        println!(
            "{:<14} {:>10} {:>12} {:>12} {:>12}",
            "workload", "value", "mean", "p50", "p99"
        );
        for row in rows {
            println!(
                "{:<14} {:>10} {:>12} {:>12} {:>12}",
                row.name, row.value, row.mean, row.p50, row.p99
            );
        }
    }
}

mod serde_json_free {
    #[allow(dead_code)]
    pub struct Row {
        pub workload: String,
        pub value: String,
        pub count: usize,
        pub mean_ns: u128,
        pub p50_ns: u128,
        pub p99_ns: u128,
        pub threads: usize,
        pub size_mib: u64,
        pub block_kib: u64,
    }
}
