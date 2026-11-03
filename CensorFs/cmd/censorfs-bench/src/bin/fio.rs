//! fio-style steady-state filesystem runner.
//!
//! Unlike `censorfs-bench` (which measures per-phase wall clock over a size
//! sweep), this runner reproduces the fio semantics that matter when comparing
//! filesystems:
//!
//! * fixed per-job files (`--size`), created before any timing starts;
//! * a warm-up window (`--ramp`) whose operations are not recorded;
//! * a time-bounded steady-state window (`--runtime`) instead of a fixed op
//!   count, so the numbers do not depend on how many iterations fit in a phase;
//! * `--numjobs` independent files and `--iodepth` synchronous lanes per job.
//!   FUSE read/write are synchronous, so one lane is one thread issuing
//!   `pread`/`pwrite`; `numjobs * iodepth` is the equivalent queue depth;
//! * per-operation latency histograms (mean/p50/p99/p99.9) and IOPS/bandwidth
//!   over the steady-state window only;
//! * read workloads pre-fill the job file and then walk it once before any
//!   timing starts (preconditioning), so a freshly mounted FUSE view and a
//!   reused native directory begin the measured window with a warm page
//!   cache — the same starting state on both sides;
//! * optional `O_DIRECT`.
//!
//! Sequential lanes split each job file into `--iodepth` contiguous slices so
//! lanes of one job never overlap; random lanes pick block-aligned offsets
//! anywhere inside the job file, matching fio.
//!
//! Output is one JSON object per invocation so a driver can append runs and
//! merge medians across repetitions.

use clap::Parser;
use std::alloc::{alloc_zeroed, dealloc, Layout};
use std::fs::File;
use std::io::{self, Write};
use std::os::unix::fs::{FileExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::ptr::NonNull;
use std::time::{Duration, Instant};

/// `O_DIRECT` comes from libc: its numeric value is architecture-specific
/// (0x4000 on x86_64, 0x10000 on aarch64 — where 0x4000 is `O_DIRECTORY`).
const O_DIRECT: i32 = libc::O_DIRECT;

/// Pre-fill reads with 1MiB chunks regardless of `--bs` so setting up a
/// multi-hundred-MiB working set does not cost a million 4KiB writes.
const PREFILL_BLOCK: usize = 1024 * 1024;

#[derive(Debug, Parser)]
#[command(name = "censorfs-fio", about = "fio-style steady-state filesystem benchmark")]
struct Arguments {
    /// Working directory (a mounted view or a native directory)
    #[arg(short, long)]
    target: PathBuf,
    /// Workload: seqread | seqwrite | randread | randwrite | stat | readdir | create
    #[arg(long)]
    rw: String,
    /// Block size, e.g. 4k or 1m
    #[arg(long, default_value = "4k")]
    bs: String,
    /// Working set per job, e.g. 512m
    #[arg(long, default_value = "512m")]
    size: String,
    /// Number of independent job files
    #[arg(long, default_value_t = 1)]
    numjobs: usize,
    /// Synchronous lanes per job (equivalent queue depth)
    #[arg(long, default_value_t = 1)]
    iodepth: usize,
    /// Steady-state duration in seconds
    #[arg(long, default_value_t = 30)]
    runtime: u64,
    /// Warm-up duration in seconds (not recorded)
    #[arg(long, default_value_t = 5)]
    ramp: u64,
    /// Entries per job directory for the metadata workloads (stat/readdir)
    #[arg(long, default_value_t = 512)]
    files: usize,
    /// Open files with O_DIRECT (0/1)
    #[arg(long, default_value_t = 0)]
    direct: u8,
    /// fsync after every write (0/1) — makes each write durable, like
    /// `fio --sync=1`
    #[arg(long, default_value_t = 0)]
    sync: u8,
    /// Label stored in the JSON row (e.g. censorfs or ext4)
    #[arg(long, default_value = "run")]
    side: String,
    /// Emit JSON instead of a table
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    SeqRead,
    SeqWrite,
    RandRead,
    RandWrite,
    /// `stat` one of the pre-created entries per operation.
    Stat,
    /// One complete `readdir` enumeration per operation.
    Readdir,
    /// `create` a fresh name, close it, then `unlink` it again so the
    /// directory stays bounded.
    Create,
}

impl Mode {
    fn parse(value: &str) -> Mode {
        match value {
            "seqread" => Mode::SeqRead,
            "seqwrite" => Mode::SeqWrite,
            "randread" => Mode::RandRead,
            "randwrite" => Mode::RandWrite,
            "stat" => Mode::Stat,
            "readdir" => Mode::Readdir,
            "create" => Mode::Create,
            other => panic!(
                "unknown --rw {other:?} (seqread|seqwrite|randread|randwrite|stat|readdir|create)"
            ),
        }
    }

    fn is_write(self) -> bool {
        matches!(self, Mode::SeqWrite | Mode::RandWrite)
    }

    fn is_random(self) -> bool {
        matches!(self, Mode::RandRead | Mode::RandWrite)
    }

    /// Read-only data workload: the working set must be pre-conditioned so
    /// the steady window does not pay for the first page-cache fill (a fresh
    /// FUSE mount starts cold, a reused native directory usually does not).
    fn is_read(self) -> bool {
        matches!(self, Mode::SeqRead | Mode::RandRead)
    }

    /// Namespace/metadata workload: one path operation per sample instead of
    /// a data transfer.
    fn is_meta(self) -> bool {
        matches!(self, Mode::Stat | Mode::Readdir | Mode::Create)
    }
}

/// Parse a size with an optional k/m/g suffix (`4k`, `1m`, `512m`) or plain
/// bytes.
fn parse_size(text: &str) -> u64 {
    let text = text.trim();
    let (digits, scale) = match text.as_bytes().last().copied() {
        Some(b'k') | Some(b'K') => (&text[..text.len() - 1], 1024u64),
        Some(b'm') | Some(b'M') => (&text[..text.len() - 1], 1024 * 1024),
        Some(b'g') | Some(b'G') => (&text[..text.len() - 1], 1024 * 1024 * 1024),
        _ => (text, 1),
    };
    digits.parse::<u64>().unwrap_or_else(|_| panic!("invalid size {text:?}")) * scale
}

/// log2 histogram with 6 fractional bits (≈1.5% resolution per bucket).
const HIST_BUCKETS: usize = 41 * 64 + 64;

fn bucket_of(nanos: u64) -> usize {
    let nanos = nanos.max(1);
    let exponent = 63 - nanos.leading_zeros() as usize;
    let base = 1u64 << exponent;
    let fraction = (((nanos - base) * 64) / base) as usize;
    exponent * 64 + fraction.min(63)
}

fn bucket_nanos(index: usize) -> f64 {
    let exponent = index / 64;
    let fraction = index % 64;
    let base = (1u64 << exponent) as f64;
    base + base * (fraction as f64 / 64.0) + base / 128.0
}

#[derive(Clone)]
struct Histogram {
    buckets: Vec<u64>,
    count: u64,
    sum_ns: u64,
}

impl Histogram {
    fn new() -> Self {
        Histogram { buckets: vec![0; HIST_BUCKETS], count: 0, sum_ns: 0 }
    }

    fn add(&mut self, nanos: u64) {
        self.buckets[bucket_of(nanos)] += 1;
        self.count += 1;
        self.sum_ns = self.sum_ns.saturating_add(nanos);
    }

    fn merge(&mut self, other: &Histogram) {
        for (into, from) in self.buckets.iter_mut().zip(&other.buckets) {
            *into += *from;
        }
        self.count += other.count;
        self.sum_ns = self.sum_ns.saturating_add(other.sum_ns);
    }

    fn mean_ns(&self) -> f64 {
        if self.count == 0 {
            0.0
        } else {
            self.sum_ns as f64 / self.count as f64
        }
    }

    /// Nearest-rank percentile over the histogram buckets.
    fn percentile(&self, percent: f64) -> f64 {
        if self.count == 0 {
            return 0.0;
        }
        let target = ((percent / 100.0) * (self.count as f64 - 1.0)).round() as u64;
        let mut seen = 0u64;
        for (index, count) in self.buckets.iter().enumerate() {
            seen += count;
            if seen > target {
                return bucket_nanos(index);
            }
        }
        bucket_nanos(HIST_BUCKETS - 1)
    }
}

/// Buffer aligned to 4096 bytes, required for `O_DIRECT` transfers.
enum Buffer {
    Plain(Vec<u8>),
    Aligned { ptr: NonNull<u8>, layout: Layout },
}

impl Buffer {
    fn new(length: usize, direct: bool) -> Self {
        if !direct {
            return Buffer::Plain(vec![0; length]);
        }
        let layout = Layout::from_size_align(length, 4096).expect("aligned layout");
        // SAFETY: size/alignment are non-zero, and the allocation is freed in
        // `Drop` with the same layout.
        let ptr = unsafe { alloc_zeroed(layout) };
        let ptr = NonNull::new(ptr).expect("aligned allocation");
        Buffer::Aligned { ptr, layout }
    }

    fn as_slice(&self) -> &[u8] {
        match self {
            Buffer::Plain(vector) => vector,
            // SAFETY: `ptr` owns `layout.size()` initialized bytes.
            Buffer::Aligned { ptr, layout } => unsafe {
                std::slice::from_raw_parts(ptr.as_ptr(), layout.size())
            },
        }
    }

    fn as_mut_slice(&mut self) -> &mut [u8] {
        match self {
            Buffer::Plain(vector) => vector,
            // SAFETY: see `as_slice`; the buffer is uniquely borrowed.
            Buffer::Aligned { ptr, layout } => unsafe {
                std::slice::from_raw_parts_mut(ptr.as_ptr(), layout.size())
            },
        }
    }
}

impl Drop for Buffer {
    fn drop(&mut self) {
        if let Buffer::Aligned { ptr, layout } = self {
            // SAFETY: allocated with `alloc_zeroed` and the same layout.
            unsafe { dealloc(ptr.as_ptr(), *layout) };
        }
    }
}

fn job_path(target: &Path, job: usize) -> PathBuf {
    target.join(format!("fio-job-{job}.dat"))
}

fn open_file(path: &Path, mode: Mode, direct: bool) -> io::Result<File> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    if mode.is_write() {
        options.write(true);
    }
    if direct {
        options.custom_flags(O_DIRECT);
    }
    options.open(path)
}

/// Create every job file before timing starts. Read workloads are pre-filled
/// sequentially so reads hit real data; write workloads are only sized
/// (`set_len`) so the pre-fill cost never lands in the measurement.
fn meta_dir(target: &Path, job: usize) -> PathBuf {
    target.join(format!("fio-meta-{job}"))
}

/// Metadata workloads own one directory per job. `stat`/`readdir` read a
/// pre-created entry set so the measured operations never create files; the
/// `create` workload keeps its directory empty between samples.
fn prepare_meta(target: &Path, mode: Mode, jobs: usize, files: usize) -> io::Result<()> {
    for job in 0..jobs {
        let dir = meta_dir(target, job);
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir(&dir)?;
        if mode != Mode::Create {
            for index in 0..files {
                File::create(dir.join(format!("f{index:04}")))?;
            }
        }
    }
    Ok(())
}

fn prepare(target: &Path, mode: Mode, jobs: usize, size: usize, block: usize) -> io::Result<()> {
    let prefill = PREFILL_BLOCK.max(block);
    for job in 0..jobs {
        let path = job_path(target, job);
        // Read+write: read workloads read the file back to warm the page
        // cache right after the pre-fill.
        let mut file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&path)?;
        file.set_len(size as u64)?;
        if mode.is_write() {
            continue;
        }
        let buffer = Buffer::new(prefill, false);
        let mut written = 0usize;
        while written < size {
            let length = prefill.min(size - written);
            file.write_all(&buffer.as_slice()[..length])?;
            written += length;
        }
        file.sync_all()?;
        if mode.is_read() {
            // fio-style preconditioning: walk the whole working set once so
            // both sides start the measured window with a warm page cache.
            let mut buffer = Buffer::new(prefill, false);
            let mut offset = 0usize;
            while offset < size {
                let length = prefill.min(size - offset);
                file.read_exact_at(&mut buffer.as_mut_slice()[..length], offset as u64)?;
                offset += length;
            }
        }
    }
    Ok(())
}

struct WorkerResult {
    histogram: Histogram,
    ops: u64,
    bytes: u64,
    errors: u64,
}

/// One synchronous IO lane. `region_start..region_end` is the slice of the job
/// file this lane owns; sequential lanes walk it and wrap, random lanes pick
/// block-aligned offsets inside it.
#[allow(clippy::too_many_arguments)]
fn worker(
    id: usize,
    job: usize,
    region_start: usize,
    region_end: usize,
    mode: Mode,
    target: &Path,
    block: usize,
    direct: bool,
    sync: bool,
    steady_start: Instant,
    steady_end: Instant,
) -> WorkerResult {
    let path = job_path(target, job);
    let file = open_file(&path, mode, direct).expect("open job file");
    let mut buffer = Buffer::new(block, direct);
    let mut histogram = Histogram::new();
    let mut random = (id as u64)
        .wrapping_mul(0x9E37_79B9_7F4A_7C15)
        .wrapping_add(0x1234_5678_9ABC_DEF1)
        | 1;

    let blocks = ((region_end - region_start) / block).max(1) as u64;
    let mut offset = region_start;

    let mut result = WorkerResult { histogram: Histogram::new(), ops: 0, bytes: 0, errors: 0 };
    loop {
        let now = Instant::now();
        if now >= steady_end {
            break;
        }
        let recording = now >= steady_start;

        let file_offset = if mode.is_random() {
            // xorshift64* state advances per operation.
            random ^= random >> 12;
            random ^= random << 25;
            random ^= random >> 27;
            let index = random.wrapping_mul(0x2545_F491_4F6C_DD1D) % blocks;
            region_start + (index as usize) * block
        } else {
            offset
        };

        let started = if recording { Some(Instant::now()) } else { None };
        let outcome = if mode.is_write() {
            file.write_at(buffer.as_slice(), file_offset as u64)
        } else {
            file.read_at(buffer.as_mut_slice(), file_offset as u64)
        };
        let outcome = if outcome.is_ok() && sync && mode.is_write() {
            // SAFETY: `file` owns a valid descriptor for the duration of the call.
            let rc = unsafe { libc::fsync(std::os::unix::io::AsRawFd::as_raw_fd(&file)) };
            if rc == 0 {
                outcome
            } else {
                Err(io::Error::last_os_error())
            }
        } else {
            outcome
        };

        match outcome {
            Ok(length) if length == block => {
                if let Some(started) = started {
                    histogram.add(started.elapsed().as_nanos() as u64);
                    result.ops += 1;
                    result.bytes = result.bytes.saturating_add(block as u64);
                }
            }
            Ok(_) | Err(_) => {
                result.errors += 1;
                if result.errors > 16 {
                    break;
                }
            }
        }

        if !mode.is_random() {
            offset += block;
            if offset >= region_end {
                offset = region_start;
            }
        }
    }

    result.histogram = histogram;
    result
}

/// One metadata lane: repeated `stat`, full `readdir`, or
/// `create`+`unlink` of a fresh name. Latency is the whole path operation,
/// which is what the caller sees.
fn meta_worker(
    id: usize,
    job: usize,
    mode: Mode,
    target: &Path,
    files: usize,
    steady_start: Instant,
    steady_end: Instant,
) -> WorkerResult {
    let dir = meta_dir(target, job);
    let mut histogram = Histogram::new();
    let mut ops = 0u64;
    let mut errors = 0u64;
    let mut sequence = (id as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ 0x5DEE_CE66;
    loop {
        let now = Instant::now();
        if now >= steady_end {
            break;
        }
        let recording = now >= steady_start;
        let started = if recording { Some(Instant::now()) } else { None };
        let outcome = match mode {
            Mode::Stat => {
                sequence = sequence.wrapping_add(1);
                let name = dir.join(format!("f{:04}", (sequence as usize) % files));
                std::fs::metadata(&name).map(|_| ())
            }
            Mode::Readdir => {
                let mut entries = 0u64;
                let result = std::fs::read_dir(&dir).and_then(|reader| {
                    for entry in reader {
                        let _ = entry?;
                        entries += 1;
                    }
                    Ok(())
                });
                if result.is_ok() && entries == 0 {
                    Err(io::Error::other("readdir returned no entries"))
                } else {
                    result
                }
            }
            Mode::Create => {
                sequence = sequence.wrapping_add(1);
                let name = dir.join(format!("c{id}-{:04}", (sequence as usize) % 64));
                let created = File::create(&name);
                let _ = std::fs::remove_file(&name);
                created.map(|_| ())
            }
            _ => unreachable!("meta_worker only handles metadata workloads"),
        };
        match outcome {
            Ok(()) => {
                if let Some(started) = started {
                    histogram.add(started.elapsed().as_nanos() as u64);
                    ops += 1;
                }
            }
            Err(_) => {
                errors += 1;
                if errors > 16 {
                    break;
                }
            }
        }
    }
    WorkerResult { histogram, ops, bytes: 0, errors }
}

fn format_nanos(nanos: f64) -> String {
    if nanos >= 1_000_000.0 {
        format!("{:.2}ms", nanos / 1_000_000.0)
    } else if nanos >= 1_000.0 {
        format!("{:.1}µs", nanos / 1_000.0)
    } else {
        format!("{:.0}ns", nanos)
    }
}

fn main() {
    let arguments = Arguments::parse();
    let mode = Mode::parse(&arguments.rw);
    let block = parse_size(&arguments.bs) as usize;
    let size = parse_size(&arguments.size) as usize;
    if !mode.is_meta() {
        assert!(block > 0 && size >= block, "--bs must fit inside --size");
    }
    let jobs = arguments.numjobs.max(1);
    let depth = arguments.iodepth.max(1);
    let direct = arguments.direct != 0;
    let sync = arguments.sync != 0;
    std::fs::create_dir_all(&arguments.target).expect("target directory");

    if mode.is_meta() {
        prepare_meta(&arguments.target, mode, jobs, arguments.files.max(1))
            .expect("prepare metadata directories");
    } else {
        prepare(&arguments.target, mode, jobs, size, block).expect("prepare job files");
    }

    let steady_start = Instant::now() + Duration::from_secs(arguments.ramp);
    let steady_end = steady_start + Duration::from_secs(arguments.runtime);

    let results: Vec<WorkerResult> = std::thread::scope(|scope| {
        (0..jobs * depth)
            .map(|id| {
                let target = arguments.target.clone();
                let job = id / depth;
                let lane = id % depth;
                if mode.is_meta() {
                    let files = arguments.files.max(1);
                    return scope.spawn(move || {
                        meta_worker(
                            id,
                            job,
                            mode,
                            &target,
                            files,
                            steady_start,
                            steady_end,
                        )
                    });
                }
                // Sequential lanes get a contiguous slice; random lanes cover
                // the whole job file.
                let (region_start, region_end) = if mode.is_random() {
                    (0, size)
                } else {
                    let span = (size / block).div_ceil(depth) * block;
                    let start = (lane * span).min(size);
                    let end = ((lane + 1) * span).min(size);
                    if end > start {
                        (start, end)
                    } else {
                        (0, size)
                    }
                };
                scope.spawn(move || {
                    worker(
                        id,
                        job,
                        region_start,
                        region_end,
                        mode,
                        &target,
                        block,
                        direct,
                        sync,
                        steady_start,
                        steady_end,
                    )
                })
            })
            .collect::<Vec<_>>()
            .into_iter()
            .map(|handle| handle.join().expect("fio worker"))
            .collect()
    });

    let mut histogram = Histogram::new();
    let mut ops = 0u64;
    let mut bytes = 0u64;
    let mut errors = 0u64;
    for result in &results {
        histogram.merge(&result.histogram);
        ops += result.ops;
        bytes += result.bytes;
        errors += result.errors;
    }
    let elapsed = arguments.runtime as f64;
    let iops = ops as f64 / elapsed.max(1e-9);
    let bandwidth = bytes as f64 / elapsed.max(1e-9) / (1024.0 * 1024.0);

    for job in 0..jobs {
        if mode.is_meta() {
            let _ = std::fs::remove_dir_all(meta_dir(&arguments.target, job));
        } else {
            let _ = std::fs::remove_file(job_path(&arguments.target, job));
        }
    }

    if arguments.json {
        println!(
            "{{\"side\":\"{}\",\"rw\":\"{}\",\"bs\":\"{}\",\"bs_bytes\":{},\"numjobs\":{},\"iodepth\":{},\"size_mib\":{},\"runtime_s\":{},\"ramp_s\":{},\"direct\":{},\"sync\":{},\"iops\":{:.0},\"bw_mib_s\":{:.1},\"lat_mean_us\":{:.2},\"p50_us\":{:.2},\"p99_us\":{:.2},\"p999_us\":{:.2},\"ops\":{},\"errors\":{}}}",
            arguments.side,
            arguments.rw,
            arguments.bs,
            block,
            jobs,
            depth,
            size / (1024 * 1024),
            arguments.runtime,
            arguments.ramp,
            arguments.direct,
            arguments.sync,
            iops,
            bandwidth,
            histogram.mean_ns() / 1000.0,
            histogram.percentile(50.0) / 1000.0,
            histogram.percentile(99.0) / 1000.0,
            histogram.percentile(99.9) / 1000.0,
            ops,
            errors,
        );
    } else {
        println!(
            "{:<9} {:<8} {:>8} {:>6} {:>6} {:>6} {:>10} {:>10} {:>10} {:>10} {:>6}",
            "side", "rw", "bs", "jobs", "depth", "direct", "iops", "bw_mib/s", "p50", "p99", "errors"
        );
        println!(
            "{:<9} {:<8} {:>8} {:>6} {:>6} {:>6} {:>10.0} {:>10.1} {:>10} {:>10} {:>6}",
            arguments.side,
            arguments.rw,
            arguments.bs,
            jobs,
            depth,
            arguments.direct,
            iops,
            bandwidth,
            format_nanos(histogram.percentile(50.0)),
            format_nanos(histogram.percentile(99.0)),
            errors,
        );
    }
}
