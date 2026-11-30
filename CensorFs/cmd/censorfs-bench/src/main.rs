//! Filesystem micro-benchmark: sequential/random I/O throughput & latency,
//! metadata ops. Runs against any directory — a CensorFS FUSE mount point or
//! a native ext4 directory as the control group. Zero dependencies beyond clap.
//!
//! Fairness note: seq/rand reads on ext4 may hit the kernel page cache, while
//! CensorFS writable views are mounted with FOPEN_DIRECT_IO (no page cache).
//! Read-side numbers therefore favour ext4; this matches real usage patterns.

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
    /// Random-I/O area size in MiB
    #[arg(long, default_value_t = 64)]
    rand_size_mib: u64,
    /// Number of files for metadata workloads
    #[arg(long, default_value_t = 1000)]
    meta_count: usize,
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

fn run_seq(target: &std::path::Path, size_mib: u64) -> (f64, f64) {
    let path = target.join("bench-seq.dat");
    let block = vec![0xA5u8; 1024 * 1024];
    let blocks = (size_mib as usize).max(1);

    let start = Instant::now();
    let file = File::create(&path).expect("create seq file");
    let mut writer = BufWriter::with_capacity(1024 * 1024, file);
    for block_data in std::iter::repeat(&block).take(blocks) {
        writer.write_all(block_data).expect("seq write");
    }
    writer.flush().expect("flush");
    drop(writer);
    File::open(&path).and_then(|f| f.sync_all()).ok();
    let write_seconds = start.elapsed().as_secs_f64();

    let start = Instant::now();
    let mut file = File::open(&path).expect("open seq file");
    let mut sink = vec![0u8; 1024 * 1024];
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
    assert_eq!(total, blocks * 1024 * 1024, "seq read byte count mismatch");
    (
        size_mib as f64 / write_seconds,
        size_mib as f64 / read_seconds,
    )
}

fn run_rand(target: &std::path::Path, size_mib: u64, json: bool) -> (Samples, Samples) {
    let path = target.join("bench-rand.dat");
    let area = (size_mib as usize).max(1) * 1024 * 1024;
    let iterations = 16_384usize;
    let mut offsets = Vec::with_capacity(iterations);
    for index in 0..iterations {
        offsets.push((random_seeded(index as u64) as usize) % area);
    }

    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(true)
        .open(&path)
        .expect("create rand file");
    file.set_len(area as u64).expect("resize rand file");

    let mut block = [0u8; 4096];
    let mut write_samples = Samples::new(iterations);
    for &offset in &offsets {
        let start = Instant::now();
        file.seek(SeekFrom::Start(offset as u64)).unwrap();
        file.write_all(&block).unwrap();
        write_samples.push(start.elapsed().as_nanos());
    }
    file.sync_all().ok();

    let mut read_samples = Samples::new(iterations);
    for &offset in &offsets {
        let start = Instant::now();
        file.seek(SeekFrom::Start(offset as u64)).unwrap();
        file.read_exact(&mut block).unwrap();
        read_samples.push(start.elapsed().as_nanos());
    }
    let _ = fs::remove_file(&path);
    if json {
        // keep samples out of stdout; caller prints JSON separately
    }
    (write_samples, read_samples)
}

fn run_meta(target: &std::path::Path, count: usize) -> (Samples, Samples, Samples, Samples) {
    let directory = target.join("bench-meta");
    fs::create_dir_all(&directory).expect("create meta dir");

    let mut create_samples = Samples::new(count);
    let payload = vec![0x42u8; 1024];
    for index in 0..count {
        let start = Instant::now();
        let file = File::create(directory.join(format!("f{index:05}.dat"))).expect("create");
        let mut writer = BufWriter::new(file);
        writer.write_all(&payload).unwrap();
        writer.flush().unwrap();
        drop(writer);
        create_samples.push(start.elapsed().as_nanos());
    }

    let mut stat_samples = Samples::new(count);
    for index in 0..count {
        let start = Instant::now();
        let metadata = fs::metadata(directory.join(format!("f{index:05}.dat"))).expect("stat");
        assert_eq!(metadata.len(), 1024);
        stat_samples.push(start.elapsed().as_nanos());
    }

    let mut readdir_samples = Samples::new(1);
    let start = Instant::now();
    let entries = fs::read_dir(&directory).expect("readdir").count();
    assert_eq!(entries, count, "readdir entry count");
    readdir_samples.push(start.elapsed().as_nanos());

    let mut unlink_samples = Samples::new(count);
    for index in 0..count {
        let start = Instant::now();
        fs::remove_file(directory.join(format!("f{index:05}.dat"))).expect("unlink");
        unlink_samples.push(start.elapsed().as_nanos());
    }
    let _ = fs::remove_dir(&directory);
    (create_samples, stat_samples, readdir_samples, unlink_samples)
}

fn main() {
    let arguments = Arguments::parse();
    let run_all = arguments.workload == "all";
    fs::create_dir_all(&arguments.target).expect("target directory");

    struct Row {
        name: &'static str,
        #[allow(dead_code)]
        unit: &'static str,
        value: String,
        mean: String,
        p50: String,
        p99: String,
    }
    let mut rows: Vec<Row> = Vec::new();
    let mut json_rows: Vec<serde_json_free::Row> = Vec::new();

    let record = |rows: &mut Vec<Row>, json_rows: &mut Vec<serde_json_free::Row>,
                      name: &'static str, unit: &'static str, value: String, report: Option<Report>| {
        if let Some(report) = report {
            json_rows.push(serde_json_free::Row {
                name: name.to_string(),
                value: value.clone(),
                count: report.count,
                mean_ns: report.mean_ns,
                p50_ns: report.p50_ns,
                p99_ns: report.p99_ns,
            });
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
    };

    let run_seq_enabled = run_all || arguments.workload == "seq";
    let run_rand_enabled = run_all || arguments.workload == "rand";
    let run_meta_enabled = run_all || arguments.workload == "meta";

    if run_seq_enabled {
        let (write_mibs, read_mibs) = run_seq(&arguments.target, arguments.seq_size_mib);
        for (name, value) in [("seq-write", write_mibs), ("seq-read", read_mibs)] {
            json_rows.push(serde_json_free::Row {
                name: name.to_string(),
                value: format!("{value:.1}"),
                count: 0,
                mean_ns: 0,
                p50_ns: 0,
                p99_ns: 0,
            });
        }
        record(&mut rows, &mut json_rows, "seq-write", "MB/s", format!("{write_mibs:.1}"), None);
        record(&mut rows, &mut json_rows, "seq-read", "MB/s", format!("{read_mibs:.1}"), None);
    }
    if run_rand_enabled {
        let (writes, reads) = run_rand(&arguments.target, arguments.rand_size_mib, arguments.json);
        let write_report = writes.report();
        let read_report = reads.report();
        let total_seconds = |report: &Report| report.mean_ns as f64 * report.count as f64 / 1e9;
        let write_iops = {
            let s = total_seconds(&write_report);
            if s > 0.0 { write_report.count as f64 / s } else { 0.0 }
        };
        let read_iops = {
            let s = total_seconds(&read_report);
            if s > 0.0 { read_report.count as f64 / s } else { 0.0 }
        };
        record(&mut rows, &mut json_rows, "rand-write", "IOPS", format!("{write_iops:.0}"), Some(write_report));
        record(&mut rows, &mut json_rows, "rand-read", "IOPS", format!("{read_iops:.0}"), Some(read_report));
    }
    if run_meta_enabled {
        let (creates, stats, readdir, unlinks) = run_meta(&arguments.target, arguments.meta_count);
        let qps = |report: &Report| -> f64 {
            let total_seconds = report.mean_ns as f64 * report.count as f64 / 1e9;
            if total_seconds > 0.0 { report.count as f64 / total_seconds } else { 0.0 }
        };
        record(&mut rows, &mut json_rows, "meta-create", "QPS", format!("{:.0}", qps(&creates.report())), Some(creates.report()));
        record(&mut rows, &mut json_rows, "meta-stat", "QPS", format!("{:.0}", qps(&stats.report())), Some(stats.report()));
        record(&mut rows, &mut json_rows, "meta-readdir", "QPS", format!("{:.0}", qps(&readdir.report())), Some(readdir.report()));
        record(&mut rows, &mut json_rows, "meta-unlink", "QPS", format!("{:.0}", qps(&unlinks.report())), Some(unlinks.report()));
    }

    if arguments.json {
        println!("[");
        for (index, row) in json_rows.iter().enumerate() {
            let comma = if index + 1 == json_rows.len() { "" } else { "," };
            println!(
                "  {{\"name\":\"{}\",\"value\":\"{}\",\"count\":{},\"mean_ns\":{},\"p50_ns\":{},\"p99_ns\":{}}}{comma}",
                row.name, row.value, row.count, row.mean_ns, row.p50_ns, row.p99_ns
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
    pub struct Row {
        pub name: String,
        pub value: String,
        pub count: usize,
        pub mean_ns: u128,
        pub p50_ns: u128,
        pub p99_ns: u128,
    }
}
