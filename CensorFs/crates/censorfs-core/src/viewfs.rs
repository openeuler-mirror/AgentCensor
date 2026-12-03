use crate::codec;
use crate::error::{ErrorCode, Result, CensorFsError};
use crate::fault::FaultInjector;
use crate::ids::*;
use crate::model::*;
use crate::persist::Persistence;
use crate::store::VersionStore;
use crate::upper::UpperDirectory;
use parking_lot::{Condvar, Mutex, RwLock};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::{File, OpenOptions};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

fn now_ns() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos()
        .min(u64::MAX as u128) as u64
}

/// Stream interval of the per-ticket background flusher
/// (`CENSORFS_BG_FLUSH_MS`, default 20; 0 disables streaming and keeps the
/// pure fsync-boundary materialization behavior).
fn bg_flush_interval() -> Option<Duration> {
    let millis = std::env::var("CENSORFS_BG_FLUSH_MS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(20);
    (millis > 0).then(|| Duration::from_millis(millis))
}

/// Number of streaming workers per ticket (`CENSORFS_BG_FLUSH_WORKERS`,
/// default 4): each worker streams one file per step, so concurrent files
/// drain in parallel instead of queueing behind a single flusher thread.
fn bg_flush_workers() -> usize {
    std::env::var("CENSORFS_BG_FLUSH_WORKERS")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .filter(|workers| *workers > 0)
        .unwrap_or(4)
}

/// Parallelism of the freeze-boundary object fsync sweep
/// (`CENSORFS_SYNC_THREADS`, default min(8, available parallelism)): object
/// files are independent, so their fsyncs overlap instead of queueing
/// serial device waits behind each other.
fn sync_threads() -> usize {
    std::env::var("CENSORFS_SYNC_THREADS")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .filter(|threads| *threads > 0)
        .unwrap_or_else(|| {
            std::thread::available_parallelism()
                .map(|value| value.get().min(8))
                .unwrap_or(8)
        })
}

/// Gate separating data writes from path-structure changes.
///
/// Data writes (`write_handle`, `truncate_handle`) hold the shared side, so
/// concurrent writes — to different files or to one file, whose handle buffer
/// is separately locked — never contend here. Create/unlink/rename/mkdir take
/// the exclusive side, which still excludes every concurrent write to the
/// paths they touch.
///
/// The previous implementation kept a global `Mutex<HashSet<LogicalPath>>`
/// and inserted/removed the written path on every write: two global
/// acquisitions plus a hash, a clone and a condvar notify per write. Measured
/// on this host, that parked writers ~2.5M times per 12s at 4K rand-write 8
/// jobs and held aggregate throughput at ~120-220k IOPS; with this gate the
/// same point reaches ~290k (see `docs/bench/report.md`).
#[derive(Debug, Default)]
struct PathLockTable {
    gate: RwLock<()>,
}

/// The guard is held only for its `Drop`: the enum carries no data the
/// write path reads, so the fields are intentionally unused.
#[derive(Debug)]
#[allow(dead_code)]
enum PathGuardKind<'a> {
    Shared(parking_lot::RwLockReadGuard<'a, ()>),
    Exclusive(parking_lot::RwLockWriteGuard<'a, ()>),
}

#[derive(Debug)]
struct PathGuard<'a> {
    _kind: PathGuardKind<'a>,
}

impl PathLockTable {
    /// Data-write guard (shared side).
    fn shared(&self) -> PathGuard<'_> {
        PathGuard { _kind: PathGuardKind::Shared(self.gate.read()) }
    }

    /// Structure-change guard (exclusive side).
    fn exclusive(&self) -> PathGuard<'_> {
        PathGuard { _kind: PathGuardKind::Exclusive(self.gate.write()) }
    }
}

#[derive(Debug)]
struct MutationGuard<'a> {
    runtime: &'a TicketRuntime,
}

impl Drop for MutationGuard<'_> {
    fn drop(&mut self) {
        self.runtime.inflight.fetch_sub(1, Ordering::SeqCst);
        self.runtime.freeze_cv.notify_all();
    }
}

/// Borrowing view over a readable file's bytes for zero-copy replies.
#[derive(Debug)]
pub enum FileReadGuard {
    /// Immutable content-addressed object (shared cache buffer).
    Shared(Arc<Vec<u8>>),
    /// Live handle buffer of a writable ticket view (locked on read).
    Live(Arc<RwLock<Vec<u8>>>),
}

impl FileReadGuard {
    /// Invoke `sink` with the requested byte range, clamped to the buffer.
    pub fn with_slice<R>(&self, offset: u64, size: u32, sink: impl FnOnce(&[u8]) -> R) -> R {
        match self {
            Self::Shared(data) => {
                let (start, end) = clamp_range(offset, size, data.len());
                sink(&data[start..end])
            }
            Self::Live(data) => {
                let buffer = data.read();
                let (start, end) = clamp_range(offset, size, buffer.len());
                sink(&buffer[start..end])
            }
        }
    }
}

fn clamp_range(offset: u64, size: u32, len: usize) -> (usize, usize) {
    let start = usize::try_from(offset).unwrap_or(usize::MAX).min(len);
    let end = start.saturating_add(size as usize).min(len);
    (start, end)
}

#[derive(Debug)]
struct OpenHandle {
    view_id: ViewId,
    path: LogicalPath,
    /// Shared across all linked handles of the same path so a write is
    /// visible to every handle without copying the whole buffer.
    data: Arc<RwLock<Vec<u8>>>,
    writable: bool,
    linked: bool,
    /// False for a lazily-opened handle (`open_file`): the buffer is empty
    /// until `ensure_loaded` fills it on first read/write access.
    loaded: bool,
}

/// A write staged in memory: the shared handle buffer plus the metadata to
/// apply when the object is eventually materialized into the upper layer.
/// `storage_name` is set for deferred creations (see `create_file`): the
/// content goes to that reserved name at materialization instead of a fresh
/// `write_new` allocation, keeping the overlay entry valid. The background
/// flusher (see `ensure_flusher`) streams buffer bytes to that same object
/// ahead of the materialization point; `flush` tracks that progress.
#[derive(Debug)]
struct PendingWrite {
    data: Arc<RwLock<Vec<u8>>>,
    mode: u32,
    atime_ns: u64,
    mtime_ns: u64,
    size: usize,
    storage_name: Option<String>,
    flush: Option<FlushCursor>,
}

/// Byte granularity of the per-entry dirty bitmap: coarse enough to keep the
/// bitmap small (32KiB for a 1GiB file) and to keep streamed pwrites aligned;
/// fine enough that a random 4KiB write only rewrites one granule.
const DIRTY_GRANULE: usize = 4096;

/// Streaming progress of the background flusher for one pending entry: the
/// set of 4KiB granules whose latest buffer content is not yet in the storage
/// object. This replaces a single sequential watermark, which poisoned the
/// whole entry on any write below it and made every later fsync rewrite the
/// full buffer (512MiB-1GiB on the sync tier). With a bitmap a random rewrite
/// streams only the touched granules, and the synchronous materialization
/// writes exactly the still-dirty ranges. `poisoned` disables streaming for
/// the entry (an IO error or a shrinking buffer) so correctness never
/// depends on the background thread — the fsync-time path rewrites the full
/// object in that case.
#[derive(Debug, Default, Clone)]
struct FlushCursor {
    dirty: Vec<u64>,
    /// How many bytes the set bits stand for. The valve in `stage_pending`
    /// uses this to decide when a path has accumulated enough unflushed data
    /// to justify a materialization, so one 4KiB write no longer pays for an
    /// object open, a `set_len` and a journal append.
    dirty_bytes: usize,
    /// Streaming frontier: `[stream_start, stream_end)` is the contiguous
    /// span that may be written ahead of materialization. Only an append that
    /// touches the frontier extends it, so a random rewrite never turns into
    /// one pwrite per scattered granule; those stay dirty for the
    /// materialization point instead.
    stream_start: usize,
    stream_end: usize,
    inflight: bool,
    poisoned: bool,
}

impl FlushCursor {
    fn granule_end(bits: usize) -> usize {
        bits.saturating_mul(DIRTY_GRANULE)
    }

    fn bits_for(size: usize) -> usize {
        size.div_ceil(DIRTY_GRANULE)
    }

    fn grow_to(&mut self, bits: usize) {
        let words = bits.div_ceil(64);
        if self.dirty.len() < words {
            self.dirty.resize(words, 0);
        }
    }

    fn test(&self, bit: usize) -> bool {
        self.dirty[bit / 64] & (1u64 << (bit % 64)) != 0
    }

    fn clear(&mut self, bit: usize) {
        self.dirty[bit / 64] &= !(1u64 << (bit % 64));
    }

    /// Mark the granules covering `[from, to)` (raw, unclipped).
    fn set_range(&mut self, from: usize, to: usize) {
        if from >= to {
            return;
        }
        let first = from / DIRTY_GRANULE;
        let last = to.div_ceil(DIRTY_GRANULE); // exclusive
        self.grow_to(last);
        for bit in first..last {
            let word = bit / 64;
            let mask = 1u64 << (bit % 64);
            if self.dirty[word] & mask == 0 {
                self.dirty[word] |= mask;
                self.dirty_bytes += DIRTY_GRANULE;
            }
        }
    }

    /// Mark a write range, clipped to the authoritative buffer length, and
    /// extend the streamable frontier when the write appends to it.
    fn mark(&mut self, size: usize, from: usize, to: usize) {
        let to = to.min(size);
        self.set_range(from, to);
        if from <= self.stream_end && to > self.stream_end {
            self.stream_end = to;
        }
    }

    /// Clip the frontier and the bitmap after a length change (truncate).
    fn clamp(&mut self, size: usize) {
        let bits = Self::bits_for(size);
        let words = bits.div_ceil(64);
        if self.dirty.len() > words {
            // Bytes past the new length are gone; they can never be written
            // again, so they must not keep the valve open.
            self.dirty.truncate(words);
            self.dirty_bytes = self.dirty_bytes.min(size);
        }
        self.stream_end = self.stream_end.min(size);
        self.stream_start = self.stream_start.min(self.stream_end);
    }

    /// Mark every byte of a fresh object (nothing of it is on disk yet).
    fn mark_all(&mut self, size: usize) {
        let bits = Self::bits_for(size);
        self.grow_to(bits);
        let words = bits / 64;
        for word in 0..words {
            self.dirty[word] = u64::MAX;
        }
        let rest = bits % 64;
        if rest > 0 {
            self.dirty[words] = (1u64 << rest) - 1;
        }
        self.dirty_bytes = size;
        self.stream_start = 0;
        self.stream_end = size;
    }

    /// Next contiguous span of at most `max_bytes` from the streaming
    /// frontier, granule aligned, cleared from the bitmap. Returns `None` when
    /// the frontier is drained; scattered dirty granules stay for the
    /// materialization point, so a random workload never pays background
    /// pwrites per granule.
    fn take_stream(&mut self, max_bytes: usize) -> Option<(usize, usize)> {
        let to = (self.stream_start + max_bytes).min(self.stream_end);
        let to = to - (to - self.stream_start) % DIRTY_GRANULE;
        if to <= self.stream_start {
            return None;
        }
        let first = self.stream_start / DIRTY_GRANULE;
        let last = to.div_ceil(DIRTY_GRANULE);
        for bit in first..last {
            self.clear(bit);
        }
        self.dirty_bytes = self.dirty_bytes.saturating_sub(to - self.stream_start);
        Some((self.stream_start, to))
    }

    /// Every still-dirty range. Called only at a materialization point, which
    /// must leave the object exactly equal to the buffer; the caller owns the
    /// returned spans (the bitmap is cleared).
    fn take_dirty(&mut self, size: usize) -> Vec<(usize, usize)> {
        let bits = Self::bits_for(size);
        self.grow_to(bits);
        let mut runs = Vec::new();
        let mut bit = 0usize;
        while bit < bits {
            if !self.test(bit) {
                bit += 1;
                continue;
            }
            let start = bit;
            while bit < bits && self.test(bit) {
                self.clear(bit);
                bit += 1;
            }
            let from = Self::granule_end(start);
            let to = Self::granule_end(bit).min(size);
            self.dirty_bytes = self.dirty_bytes.saturating_sub(to - from);
            runs.push((from, to));
        }
        runs
    }
}

/// One streamed unit of work handed from the pending lock to a flusher
/// worker: a bounded set of dirty ranges of one file.
#[derive(Debug)]
struct ChunkTask {
    buffer: Arc<RwLock<Vec<u8>>>,
    storage_name: String,
    from: usize,
    to: usize,
}

/// Upper bound of one streamed unit; keeps the buffer read lock short so
/// concurrent writers never stall behind a large memcpy. 8MiB per step
/// (~20ms) keeps the streaming rate far above native ext4 writeback.
const FLUSH_CHUNK_BYTES: usize = 8 * 1024 * 1024;



/// In-memory write-back state for one ticket. Data becomes an upper-layer
/// object only at a materialization point (read-back, fsync, or the freeze
/// boundary) — the freeze boundary is the durability point of a ticket.
#[derive(Debug, Default)]
struct PendingState {
    map: HashMap<LogicalPath, PendingWrite>,
    bytes: usize,
}

/// Upper bound on buffered (not yet materialized) bytes per ticket. Past it
/// a write to a path whose unflushed tail reached [`MATERIALIZE_DIRTY_MIN`]
/// is written through inside the FUSE `write` call.
const PENDING_BYTES_LIMIT: usize = 256 * 1024 * 1024;

/// How much unflushed data a path must accumulate before going over
/// [`PENDING_BYTES_LIMIT`] triggers a write-through. Batching the dirty
/// ranges of 1024 granules into one materialization turns the per-write cost
/// (object open, `set_len`, journal append) into a per-4MiB cost.
const MATERIALIZE_DIRTY_MIN: usize = 4 * 1024 * 1024;

#[derive(Debug)]
pub struct TicketRuntime {
    pub meta: RwLock<TicketMeta>,
    pub overlay: RwLock<BTreeMap<LogicalPath, OverlayEntry>>,
    upper: UpperDirectory,
    fault: Arc<FaultInjector>,
    delta_path: PathBuf,
    /// Buffered journal writer: frame appends become memcpy under the lock
    /// (meta-create hot path) instead of a syscall per frame; durability is
    /// unchanged because the flush+fsync happens at the freeze boundary.
    delta_file: Mutex<BufWriter<File>>,
    delta_seq: AtomicU64,
    inflight: AtomicU64,
    writable_handles: AtomicU64,
    freeze_wait: Mutex<()>,
    freeze_cv: Condvar,
    path_locks: Arc<PathLockTable>,
    handles: RwLock<HashMap<u64, OpenHandle>>,
    pending: Mutex<PendingState>,
    /// Paired with the `pending` lock: quiesce handshake between synchronous
    /// consumers (`take_pending`, `sync_private_state`) and in-flight chunks.
    flush_cv: Condvar,
    /// While set, the flusher starts no new chunks (drain window).
    flush_gate: AtomicBool,
    /// Stream interval; `None` (`CENSORFS_BG_FLUSH_MS=0`) disables the
    /// background flusher entirely.
    bg_flush: Option<Duration>,
    flusher: Mutex<Vec<std::thread::JoinHandle<()>>>,
    next_handle: AtomicU64,
    directory_version: AtomicU64,
}

impl TicketRuntime {
    pub fn new(
        meta: TicketMeta,
        ticket_dir: &Path,
        fault: Arc<FaultInjector>,
    ) -> Result<Self> {
        let upper = UpperDirectory::open(ticket_dir.join("upper"))?;
        let delta_path = ticket_dir.join("delta.log");
        if !delta_path.exists() {
            File::create(&delta_path)?.sync_all()?;
        }
        let delta_file = BufWriter::new(
            OpenOptions::new().append(true).open(&delta_path)?,
        );
        Ok(Self {
            meta: RwLock::new(meta),
            overlay: RwLock::new(BTreeMap::new()),
            upper,
            fault,
            delta_path,
            delta_file: Mutex::new(delta_file),
            delta_seq: AtomicU64::new(0),
            inflight: AtomicU64::new(0),
            writable_handles: AtomicU64::new(0),
            freeze_wait: Mutex::new(()),
            freeze_cv: Condvar::new(),
            path_locks: Arc::new(PathLockTable::default()),
            handles: RwLock::new(HashMap::new()),
            pending: Mutex::new(PendingState::default()),
            flush_cv: Condvar::new(),
            flush_gate: AtomicBool::new(false),
            bg_flush: bg_flush_interval(),
            flusher: Mutex::new(Vec::new()),
            next_handle: AtomicU64::new(1),
            directory_version: AtomicU64::new(0),
        })
    }

    pub fn upper(&self) -> &UpperDirectory {
        &self.upper
    }
    pub fn writable_handles(&self) -> u64 {
        self.writable_handles.load(Ordering::SeqCst)
    }
    pub fn inflight_mutations(&self) -> u64 {
        self.inflight.load(Ordering::SeqCst)
    }

    /// Monotonic counter over name-changing mutations of this ticket; used
    /// as the readdir snapshot cache generation in the FUSE adapter.
    pub fn directory_version(&self) -> u64 {
        self.directory_version.load(Ordering::SeqCst)
    }

    pub fn bump_directory_version(&self) {
        self.directory_version.fetch_add(1, Ordering::SeqCst);
    }

    fn open_handle(
        &self,
        view_id: ViewId,
        path: LogicalPath,
        data: Arc<RwLock<Vec<u8>>>,
        loaded: bool,
        writable: bool,
    ) -> Result<u64> {
        let meta = self.meta.read();
        if writable && meta.state != TicketState::Open {
            return Err(CensorFsError::new(
                ErrorCode::StateChanged,
                format!("ticket is {:?}", meta.state),
            ));
        }
        let handle = self.next_handle.fetch_add(1, Ordering::SeqCst);
        let mut handles = self.handles.write();
        // Linked handles of the same path share one buffer, mirroring the
        // previous replace_linked_data propagation semantics.
        let (data, loaded) = handles
            .values()
            .find(|value| value.linked && value.path == path)
            .map(|value| (Arc::clone(&value.data), value.loaded || loaded))
            .unwrap_or_else(|| (data, loaded));
        handles.insert(
            handle,
            OpenHandle {
                view_id,
                path,
                data,
                writable,
                linked: true,
                loaded,
            },
        );
        drop(handles);
        if writable {
            self.writable_handles.fetch_add(1, Ordering::SeqCst);
        }
        Ok(handle)
    }

    fn release_handle(&self, handle: u64) -> Result<()> {
        let value = self
            .handles
            .write()
            .remove(&handle)
            .ok_or_else(|| CensorFsError::not_found("file handle", handle))?;
        if value.writable {
            self.writable_handles.fetch_sub(1, Ordering::SeqCst);
        }
        self.freeze_cv.notify_all();
        Ok(())
    }

    fn release_view_handles(&self, view_id: ViewId) {
        let mut handles = self.handles.write();
        let ids: Vec<_> = handles
            .iter()
            .filter_map(|(id, handle)| (handle.view_id == view_id).then_some(*id))
            .collect();
        for id in ids {
            if handles.remove(&id).is_some_and(|handle| handle.writable) {
                self.writable_handles.fetch_sub(1, Ordering::SeqCst);
            }
        }
        self.freeze_cv.notify_all();
    }

    fn mark_unlinked(&self, path: &LogicalPath) {
        let mut handles = self.handles.write();
        for handle in handles.values_mut() {
            if &handle.path == path && handle.linked {
                handle.linked = false;
                // Detach from the shared buffer so this handle diverges.
                let detached = Arc::clone(&handle.data);
                handle.data = Arc::new(RwLock::new(detached.read().clone()));
            }
        }
    }

    fn move_handles(&self, source: &LogicalPath, target: &LogicalPath) {
        for handle in self.handles.write().values_mut() {
            if &handle.path == source || handle.path.starts_with_dir(source) {
                let suffix = &handle.path.as_bytes()[source.as_bytes().len()..];
                let mut bytes = target.as_bytes().to_vec();
                bytes.extend_from_slice(suffix);
                if let Ok(path) = LogicalPath::new(bytes) {
                    handle.path = path;
                }
            }
        }
    }

    /// All linked handles of a path share one buffer (see [`OpenHandle::data`]),
    /// so writing through any one of them reaches every linked handle.
    fn update_linked_buffers(&self, path: &LogicalPath, data: &[u8]) {
        let mut handles = self.handles.write();
        if let Some(handle) = handles
            .values_mut()
            .find(|value| value.linked && value.path == *path)
        {
            let mut buffer = handle.data.write();
            buffer.clear();
            buffer.extend_from_slice(data);
            // The restaged content is authoritative — no lazy load needed.
            handle.loaded = true;
        }
    }

    /// Stage a linked write in memory. The buffer is shared with every
    /// linked handle of `path`, so later writes keep the staged data current.
    /// `dirty` is the buffer range the caller just wrote (`None` when only
    /// the length changed, e.g. truncate); the background flusher streams
    /// exactly those granules and the synchronous materialization writes
    /// whatever is still dirty. A previously reserved or materialized object
    /// name survives the restage, so a later write lands as an in-place range
    /// write instead of a full object rewrite.
    fn stage_pending<F>(
        &self,
        path: LogicalPath,
        data: Arc<RwLock<Vec<u8>>>,
        size: usize,
        meta: F,
        dirty: Option<(usize, usize)>,
    ) -> Result<()>
    where
        F: FnOnce() -> (u32, u64),
    {
        let write_through = {
            let mut state = self.pending.lock();
            // Take the old entry out and reuse its cursor: cloning the dirty
            // bitmap on every 4KiB write copied 16KiB for a 512MiB file and
            // capped random-write throughput at a few percent of memory speed.
            let old = state.map.remove(&path);
            let (storage_name, flush, mode, atime_ns) = match old {
                Some(old) => {
                    state.bytes -= old.size;
                    let mut flush = old.flush.unwrap_or_default();
                    flush.clamp(size);
                    if let Some((from, to)) = dirty {
                        flush.mark(size, from, to);
                    }
                    // A staged entry keeps the mode/atime that chmod/utimens
                    // patched onto it; re-reading the overlay would lose them.
                    (old.storage_name, Some(flush), old.mode, old.atime_ns)
                }
                None => {
                    let mut flush = FlushCursor::default();
                    if let Some((from, to)) = dirty {
                        flush.mark(size, from, to);
                    }
                    // First staging of this path: it may still have
                    // materialized into an upper object in an earlier round
                    // (its content equals the buffer, so adopting that name
                    // lets the next materialization write only the dirty
                    // ranges). Both the overlay probe and the metadata
                    // fallback are skipped by every later write, which reuses
                    // the entry's mode/atime.
                    let overlay_name = self.overlay.read().get(&path).and_then(|entry| {
                        match entry {
                            OverlayEntry::File { storage_name, .. } => {
                                Some(storage_name.clone())
                            }
                            _ => None,
                        }
                    });
                    let (mode, atime_ns) = meta();
                    (overlay_name, Some(flush), mode, atime_ns)
                }
            };
            let unflushed = flush.as_ref().map_or(0, |flush| flush.dirty_bytes);
            state.map.insert(
                path.clone(),
                PendingWrite { data, mode, atime_ns, mtime_ns: now_ns(), size, storage_name, flush },
            );
            state.bytes += size;
            // Materializing a file whose own buffer already exceeds the limit
            // frees nothing: the open handle still holds the same
            // `Arc<RwLock<Vec<u8>>>`, and `take_pending` drops only the pending
            // entry. Worse, every later write restaged a fresh cursor and
            // rewrote the whole file — a truncate to 1GiB followed by 1MiB
            // writes rewrote 1GiB per write and stalled the writer for
            // minutes. Files that alone exceed the limit are streamed by the
            // background flusher instead, whose cursor writes every byte once.
            //
            // Over the limit the entry is written through, but only once
            // [`MATERIALIZE_DIRTY_MIN`] bytes are unflushed: the materialization
            // then writes every accumulated range in one object open instead of
            // one journal append, one `set_len` and one object open per 4KiB
            // write. Below that threshold the bytes simply stay staged.
            state.bytes > PENDING_BYTES_LIMIT
                && size <= PENDING_BYTES_LIMIT
                && unflushed >= MATERIALIZE_DIRTY_MIN
        };
        if write_through {
            // Safety valve: flush the staged entry instead of buffering
            // without bound. It stays correct even if more writes follow —
            // they restage with a newer buffer state.
            if let Some(pending) = self.take_pending(&path) {
                self.materialize_pending(&path, pending)?;
            }
        }
        Ok(())
    }

    /// Stage a deferred creation: the overlay entry already references a
    /// reserved upper-object name, but neither the object nor the journal
    /// Upsert exist yet. Both appear at the next materialization point —
    /// mirroring the write-back rule that the freeze boundary is the
    /// durability point of a ticket.
    fn stage_create(
        &self,
        path: LogicalPath,
        data: Arc<RwLock<Vec<u8>>>,
        mode: u32,
        atime_ns: u64,
        storage_name: String,
    ) -> Result<()> {
        let size = data.read().len();
        let mut state = self.pending.lock();
        if let Some(old) = state.map.insert(
            path,
            PendingWrite {
                data,
                mode,
                atime_ns,
                mtime_ns: now_ns(),
                size,
                storage_name: Some(storage_name),
                flush: Some({
                    // A deferred creation starts from a fresh, empty object:
                    // every buffered byte has to reach it exactly once.
                    let mut flush = FlushCursor::default();
                    flush.mark_all(size);
                    flush
                }),
            },
        ) {
            state.bytes -= old.size;
        }
        state.bytes += size;
        Ok(())
    }

    /// Shared staged buffer for `path`, if one is pending. Peeking (not
    /// taking) lets a handle open share the exact buffer that will be
    /// materialized later, so a freshly created file can be opened without
    /// forcing the deferred materialization.
    fn staged_buffer(&self, path: &LogicalPath) -> Option<Arc<RwLock<Vec<u8>>>> {
        self.pending.lock().map.get(path).map(|p| Arc::clone(&p.data))
    }

    fn take_pending(&self, path: &LogicalPath) -> Option<PendingWrite> {
        let mut state = self.pending.lock();
        // A chunk of this entry may be mid-write on the flusher thread; ask
        // it to drop the progress and wait for the in-flight flag to clear so
        // the synchronous materialization below always wins.
        loop {
            match state.map.get_mut(path) {
                Some(pending) if pending.flush.as_ref().is_some_and(|f| f.inflight) => {
                    // The chunk's commit clears `inflight`; taken ranges are
                    // already reflected in the bitmap, so a plain wait lets
                    // the synchronous path take over.
                    self.flush_cv.wait(&mut state);
                }
                _ => break,
            }
        }
        state.map.remove(path).inspect(|p| state.bytes -= p.size)
    }

    fn discard_pending(&self, path: &LogicalPath) {
        let mut state = self.pending.lock();
        if let Some(p) = state.map.remove(path) {
            if p.flush.as_ref().is_some_and(|f| f.inflight) {
                // Entry removed under an in-flight chunk: the flusher's
                // commit finds nothing by storage name and the streamed
                // object bytes stay orphaned in the ticket's private upper
                // directory — never visible, never harvested.
                self.flush_cv.notify_all();
            }
            state.bytes -= p.size;
        }
    }

    /// Move staged writes when `source` is renamed to `target` (subtree-wide).
    fn move_pending(&self, source: &LogicalPath, target: &LogicalPath) {
        let mut state = self.pending.lock();
        let keys: Vec<LogicalPath> = state
            .map
            .keys()
            .filter(|p| *p == source || p.starts_with_dir(source))
            .cloned()
            .collect();
        for old in keys {
            if let Some(value) = state.map.remove(&old) {
                // The chunk commit looks entries up by storage name, so a
                // rename mid-flight keeps its progress bookkeeping consistent
                // (the renamed entry still owns the same object).
                let suffix = &old.as_bytes()[source.as_bytes().len()..];
                let mut bytes = target.as_bytes().to_vec();
                bytes.extend_from_slice(suffix);
                if let Ok(new) = LogicalPath::new(bytes) {
                    state.map.insert(new, value);
                }
            }
        }
    }

    fn patch_pending(
        &self,
        path: &LogicalPath,
        mode: Option<u32>,
        atime_ns: Option<u64>,
        mtime_ns: Option<u64>,
    ) {
        let mut state = self.pending.lock();
        if let Some(pending) = state.map.get_mut(path) {
            if let Some(mode) = mode {
                pending.mode = mode;
            }
            if let Some(atime_ns) = atime_ns {
                pending.atime_ns = atime_ns;
            }
            pending.mtime_ns = mtime_ns.unwrap_or_else(now_ns);
        }
    }

    fn restore_pending(&self, path: &LogicalPath, mut pending: PendingWrite) {
        pending
            .flush
            .get_or_insert_with(FlushCursor::default)
            .poisoned = true;
        let mut state = self.pending.lock();
        if let Some(current) = state.map.get_mut(path) {
            current
                .flush
                .get_or_insert_with(FlushCursor::default)
                .poisoned = true;
        } else {
            state.bytes += pending.size;
            state.map.insert(path.clone(), pending);
        }
    }

    /// Turn a staged write into a real upper-layer object and record it in
    /// the overlay plus the delta journal (single Upsert frame). A reserved
    /// name from a deferred creation is honored so the overlay entry (and
    /// the journal frame) keep referencing one stable object.
    fn materialize_pending(&self, path: &LogicalPath, mut pending: PendingWrite) -> Result<()> {
        let result = (|| {
            self.fault.checkpoint("upper.before_write")?;
            let (storage_name, size, mode, atime_ns, mtime_ns) = {
                let guard = pending.data.read();
                let len = guard.len();
                let (storage_name, size) = match pending.storage_name.clone() {
                    Some(name) => {
                        let poisoned = pending
                            .flush
                            .as_ref()
                            .is_some_and(|flush| flush.poisoned);
                        if poisoned {
                            // The streamed object may hold stale or partial bytes;
                            // a full rewrite restores the invariant that the
                            // object equals the buffer.
                            self.upper.write_named(&name, &guard)?;
                        } else {
                            // Only the dirty granules are missing from the object.
                            // Copy them while the buffer is locked, then write every
                            // range under a single object open: a batched
                            // materialization of a random workload writes hundreds of
                            // granules with one `open` instead of one per granule.
                            let runs = match pending.flush.as_mut() {
                                Some(flush) => flush.take_dirty(len),
                                None => vec![(0, len)],
                            };
                            let total: usize = runs.iter().map(|(from, to)| to - from).sum();
                            let mut payload = Vec::with_capacity(total);
                            for (from, to) in &runs {
                                payload.extend_from_slice(&guard[*from..*to]);
                            }
                            drop(guard);
                            self.upper.write_runs(&name, &runs, &payload, len as u64)?;
                        }
                        (name, len as u64)
                    }
                    None => self.upper.write_new(&guard)?,
                };
                (storage_name, size, pending.mode, pending.atime_ns, pending.mtime_ns)
            };
            let entry = OverlayEntry::File {
                storage_name,
                mode,
                atime_ns,
                mtime_ns,
                size,
            };
            self.overlay.write().insert(path.clone(), entry.clone());
            self.append_delta(DeltaOp::Upsert, path.clone(), None, Some(entry))
        })();
        if result.is_err() {
            self.restore_pending(path, pending);
        }
        result
    }

    fn materialize_all_pending(&self) -> Result<()> {
        let paths: Vec<LogicalPath> = self.pending.lock().map.keys().cloned().collect();
        for path in paths {
            if let Some(pending) = self.take_pending(&path) {
                self.materialize_pending(&path, pending)?;
            }
        }
        Ok(())
    }

    fn has_pending(&self, path: &LogicalPath) -> bool {
        self.pending.lock().map.contains_key(path)
    }

    /// Metadata override for a staged write: the shared buffer length and the
    /// staged times/mode win over the last materialized overlay entry.
    fn staged_file_meta(
        ticket: &Option<Arc<TicketRuntime>>,
        path: &LogicalPath,
        mode: u32,
        atime_ns: u64,
        mtime_ns: u64,
        size: u64,
    ) -> (u32, u64, u64, u64) {
        let Some(ticket) = ticket else {
            return (mode, atime_ns, mtime_ns, size);
        };
        let state = ticket.pending.lock();
        let Some(pending) = state.map.get(path) else {
            return (mode, atime_ns, mtime_ns, size);
        };
        let len = pending.data.read().len() as u64;
        (pending.mode, pending.atime_ns, pending.mtime_ns, len)
    }

    fn mutation(&self) -> Result<MutationGuard<'_>> {
        let state = self.meta.read();
        if state.state != TicketState::Open {
            return Err(CensorFsError::new(
                ErrorCode::StateChanged,
                format!("ticket is {:?}", state.state),
            ));
        }
        self.inflight.fetch_add(1, Ordering::SeqCst);
        drop(state);
        Ok(MutationGuard { runtime: self })
    }

    fn append_delta(
        &self,
        op: DeltaOp,
        path: LogicalPath,
        new_path: Option<LogicalPath>,
        overlay: Option<OverlayEntry>,
    ) -> Result<()> {
        let record = DeltaRecord {
            seq: self.delta_seq.fetch_add(1, Ordering::SeqCst) + 1,
            op,
            path,
            new_path,
            overlay,
        };
        let mut file = self.delta_file.lock();
        codec::write_journal_frame(&mut *file, &record)?;
        Ok(())
    }

    pub fn sync_private_state(&self) -> Result<()> {
        // Drain window: no new chunks may start while the synchronous
        // materialization runs; chunks already in flight land normally so
        // their watermarks commit and the final materialization below only
        // writes object tails (every byte physically written once).
        self.flush_gate.store(true, Ordering::SeqCst);
        {
            let mut state = self.pending.lock();
            while state
                .map
                .values()
                .any(|pending| pending.flush.as_ref().is_some_and(|f| f.inflight))
            {
                self.flush_cv.wait(&mut state);
            }
        }
        let result = self.materialize_all_pending();
        self.flush_gate.store(false, Ordering::SeqCst);
        result?;
        let names: Vec<String> = {
            let overlay = self.overlay.read();
            overlay
                .values()
                .filter_map(|entry| match entry {
                    OverlayEntry::File { storage_name, .. } => Some(storage_name.clone()),
                    _ => None,
                })
                .collect()
        };
        // Object fsyncs and the delta journal are independent files and a
        // crash before the boundary discards the ticket anyway, so they
        // flush concurrently; the directory sync (ordering hygiene) still
        // runs after all objects inside `sync_names_parallel`.
        std::thread::scope(|scope| {
            let delta = scope.spawn(|| -> Result<()> {
                let mut writer = self.delta_file.lock();
                writer.flush()?;
                drop(writer);
                OpenOptions::new()
                    .read(true)
                    .write(true)
                    .open(&self.delta_path)?
                    .sync_all()?;
                Ok(())
            });
            let objects = self.upper.sync_names_parallel(names.iter().map(String::as_str), sync_threads());
            let delta = match delta.join() {
                Ok(result) => result,
                Err(_) => Err(CensorFsError::new(ErrorCode::IoError, "delta sync panicked")),
            };
            objects?;
            delta
        })
    }

    /// Per-file fsync (the FUSE fsync op): drain this entry's in-flight
    /// chunk, materialize only this path's staged write and fsync only its
    /// object. Without a staged write the already-materialized object (if
    /// any) is fsynced directly. The delta journal and directory entry are
    /// covered at the freeze boundary — the ticket's durability point — so
    /// a per-file fsync stays well above the required crash semantics
    /// (a crash discards the unfrozen ticket regardless).
    pub fn sync_file(&self, path: &LogicalPath) -> Result<()> {
        let pending = {
            let mut state = self.pending.lock();
            loop {
                match state.map.get_mut(path) {
                    Some(pending) if pending.flush.as_ref().is_some_and(|f| f.inflight) => {
                        self.flush_cv.wait(&mut state);
                    }
                    _ => break,
                }
            }
            state.map.remove(path).inspect(|p| state.bytes -= p.size)
        };
        if let Some(pending) = pending {
            self.materialize_pending(path, pending)?;
        }
        let storage_name = {
            let overlay = self.overlay.read();
            match overlay.get(path) {
                Some(OverlayEntry::File { storage_name, .. }) => Some(storage_name.clone()),
                _ => None,
            }
        };
        if let Some(name) = storage_name {
            self.upper.sync_one(&name)?;
        }
        Ok(())
    }

    pub fn freeze(&self, timeout: Duration) -> Result<BTreeMap<LogicalPath, OverlayEntry>> {
        {
            let mut meta = self.meta.write();
            match meta.state {
                TicketState::Open => meta.state = TicketState::Freezing,
                TicketState::Prepared => return Ok(self.overlay.read().clone()),
                _ => {
                    return Err(CensorFsError::new(
                        ErrorCode::StateChanged,
                        format!("cannot prepare ticket in {:?}", meta.state),
                    ))
                }
            }
        }
        let deadline = Instant::now() + timeout;
        let mut wait = self.freeze_wait.lock();
        while self.inflight_mutations() != 0 || self.writable_handles() != 0 {
            let now = Instant::now();
            if now >= deadline {
                self.meta.write().state = TicketState::Open;
                return Err(CensorFsError::new(
                    ErrorCode::BusyOpenWriters,
                    "ticket still has active mutations or writable handles",
                ));
            }
            self.freeze_cv.wait_for(&mut wait, deadline - now);
        }
        drop(wait);
        if let Err(error) = self.sync_private_state() {
            self.meta.write().state = TicketState::Open;
            return Err(error);
        }
        Ok(self.overlay.read().clone())
    }
}

impl TicketRuntime {
    /// Spawn the per-ticket background flusher (user-space writeback): it
    /// streams pending buffer bytes into the reserved upper objects while
    /// the write loop runs, so the fsync/freeze boundary only pays the tail.
    /// The thread holds a `Weak` reference and exits when the runtime drops.
    pub fn ensure_flusher(self: &Arc<Self>) {
        if self.bg_flush.is_none() {
            return;
        }
        let mut slot = self.flusher.lock();
        if !slot.is_empty() {
            return;
        }
        for worker in 0..bg_flush_workers() {
            let weak = Arc::downgrade(self);
            let handle = std::thread::Builder::new()
                .name(format!("censorfs-flush-{worker}"))
                .spawn(move || {
                    while let Some(ticket) = weak.upgrade() {
                        if !ticket.flush_cycle() {
                            // No dirty range advanced (nothing staged or
                            // everything already streamed): idle until the
                            // next tick. While a backlog exists the loop runs
                            // back-to-back so the disk never idles between
                            // chunks.
                            std::thread::sleep(ticket.bg_flush.unwrap_or_default());
                        }
                        drop(ticket);
                    }
                })
                .ok();
            if let Some(handle) = handle {
                slot.push(handle);
            }
        }
    }

    /// One streaming step: pick a single eligible entry under the pending
    /// lock, take a bounded set of its dirty ranges, execute the IO without
    /// holding any lock, then commit the progress. Each worker handles one
    /// file per step, so several concurrently written files drain in
    /// parallel. Returns whether the step succeeded.
    fn flush_cycle(self: &Arc<Self>) -> bool {
        let task: Option<ChunkTask> = {
            let mut state = self.pending.lock();
            if state.map.is_empty() || self.flush_gate.load(Ordering::SeqCst) {
                return false;
            }
            let mut picked = None;
            for pending in state.map.values_mut() {
                let Some(flush) = pending.flush.as_mut() else {
                    continue;
                };
                if flush.inflight || flush.poisoned {
                    continue;
                }
                if pending.storage_name.is_none() {
                    // Pure UUID allocation, no IO. The object starts empty, so
                    // every buffered byte must be streamed exactly once.
                    pending.storage_name = Some(self.upper.reserve_name());
                    flush.mark_all(pending.size);
                }
                let Some((from, to)) = flush.take_stream(FLUSH_CHUNK_BYTES) else {
                    continue;
                };
                flush.inflight = true;
                picked = Some(ChunkTask {
                    buffer: Arc::clone(&pending.data),
                    storage_name: pending.storage_name.clone().unwrap(),
                    from,
                    to,
                });
                break;
            }
            picked
        };
        let Some(task) = task else {
            return false;
        };
        let ok = match task.buffer.read().get(task.from..task.to).map(Vec::from) {
            Some(bytes) => self
                .upper
                .write_range(&task.storage_name, task.from, &bytes)
                .is_ok(),
            // The buffer shrank under us (truncate race): poison so the
            // synchronous path rewrites the object from scratch.
            None => false,
        };
        // Commit before any durability step: the bitmap only asserts "bytes
        // are in the object file" (page-cache coherent), never "bytes are
        // durable" — crash safety never depends on the flusher, since a
        // crash before the freeze boundary discards the ticket. Clearing
        // `inflight` also releases a synchronous consumer waiting on this
        // entry's chunk.
        {
            let mut state = self.pending.lock();
            let pending = state
                .map
                .values_mut()
                .find(|pending| pending.storage_name.as_deref() == Some(task.storage_name.as_str()));
            if let Some(pending) = pending {
                if let Some(flush) = pending.flush.as_mut() {
                    if ok {
                        flush.stream_start = task.to;
                    } else {
                        // A partially written object cannot be trusted: the
                        // next materialization rewrites it completely.
                        flush.poisoned = true;
                    }
                    flush.inflight = false;
                }
            }
            self.flush_cv.notify_all();
        }
        ok
    }

}

#[derive(Debug, Clone)]
struct ViewContext {
    handle: ViewHandle,
    manifest: Arc<Manifest>,
    ticket: Option<Arc<TicketRuntime>>,
}

#[derive(Debug)]
pub struct ViewEngine {
    store: VersionStore,
    persist: Persistence,
    views: RwLock<HashMap<ViewId, ViewContext>>,
}

impl ViewEngine {
    pub fn new(store: VersionStore, persist: Persistence) -> Self {
        Self {
            store,
            persist,
            views: RwLock::new(HashMap::new()),
        }
    }

    pub fn register_view(
        &self,
        handle: ViewHandle,
        ticket: Option<Arc<TicketRuntime>>,
    ) -> Result<()> {
        let (_, manifest) = self.store.load_generation(handle.generation_id)?;
        if handle.can_write && ticket.is_none() {
            return Err(CensorFsError::bad_request("writable view requires a ticket"));
        }
        self.views.write().insert(
            handle.view_id,
            ViewContext {
                handle,
                manifest: Arc::new(manifest),
                ticket,
            },
        );
        Ok(())
    }

    pub fn view(&self, id: ViewId) -> Result<ViewHandle> {
        self.views
            .read()
            .get(&id)
            .map(|v| v.handle.clone())
            .ok_or_else(|| CensorFsError::not_found("view", id))
    }

    pub fn revoke(&self, id: ViewId) -> Result<()> {
        let mut views = self.views.write();
        let view = views
            .get_mut(&id)
            .ok_or_else(|| CensorFsError::not_found("view", id))?;
        view.handle.state = ViewState::Revoked;
        Ok(())
    }

    pub fn revoke_ticket_views(&self, ticket_id: TicketId) -> usize {
        let mut views = self.views.write();
        let mut revoked = 0;
        for view in views.values_mut() {
            if view.handle.ticket_id == Some(ticket_id)
                && matches!(view.handle.state, ViewState::Created | ViewState::Mounted)
            {
                view.handle.state = ViewState::Revoked;
                revoked += 1;
            }
        }
        revoked
    }

    pub fn mark_mounted(&self, id: ViewId, caller_uid: u32) -> Result<ViewHandle> {
        let mut views = self.views.write();
        let view = views
            .get_mut(&id)
            .ok_or_else(|| CensorFsError::not_found("view", id))?;
        if caller_uid != 0 && caller_uid != view.handle.owner_uid {
            return Err(CensorFsError::new(
                ErrorCode::AccessDenied,
                "view belongs to another uid",
            ));
        }
        if view.handle.state != ViewState::Created {
            return Err(CensorFsError::new(
                ErrorCode::StateChanged,
                "view is not in CREATED state",
            ));
        }
        view.handle.state = ViewState::Mounted;
        Ok(view.handle.clone())
    }

    pub fn close(&self, id: ViewId) -> Result<()> {
        let mut views = self.views.write();
        let mut view = views
            .remove(&id)
            .ok_or_else(|| CensorFsError::not_found("view", id))?;
        if let Some(ticket) = &view.ticket {
            ticket.release_view_handles(id);
        }
        view.handle.state = ViewState::Closed;
        Ok(())
    }

    fn context(&self, id: ViewId) -> Result<ViewContext> {
        let view = self
            .views
            .read()
            .get(&id)
            .cloned()
            .ok_or_else(|| CensorFsError::not_found("view", id))?;
        if matches!(view.handle.state, ViewState::Revoked | ViewState::Closed) {
            return Err(CensorFsError::new(
                ErrorCode::StateChanged,
                "view is no longer active",
            ));
        }
        Ok(view)
    }

    fn hidden_by_deleted_ancestor(
        overlay: &BTreeMap<LogicalPath, OverlayEntry>,
        path: &LogicalPath,
    ) -> bool {
        let mut current = path.parent();
        while let Some(parent) = current {
            if matches!(overlay.get(&parent), Some(OverlayEntry::Deleted)) {
                return true;
            }
            current = parent.parent();
        }
        false
    }

    /// Metadata of a file without consulting the pending map: overlay first,
    /// then the manifest. Only valid where no staged override can exist.
    fn file_meta_quick(view: &ViewContext, path: &LogicalPath) -> Option<(u32, u64)> {
        if let Some(ticket) = &view.ticket {
            if let Some(entry) = ticket.overlay.read().get(path) {
                return match entry {
                    OverlayEntry::File { mode, atime_ns, .. } => Some((*mode, *atime_ns)),
                    OverlayEntry::Directory { .. } | OverlayEntry::Deleted => None,
                };
            }
        }
        view.manifest.entries.get(path).map(|entry| (entry.mode, entry.atime_ns))
    }

    fn lookup_in(view: &ViewContext, path: &LogicalPath) -> Option<ManifestEntry> {
        if let Some(ticket) = &view.ticket {
            // Copy the scalar fields out of the overlay and drop the guard
            // before touching the pending table. The write path takes the
            // pending lock and then reads the overlay (`stage_pending`'s
            // storage-name probe), so holding an overlay read lock across a
            // pending lock would deadlock — this function is exactly such a
            // path (`staged_file_meta`).
            let hit = {
                let overlay = ticket.overlay.read();
                if Self::hidden_by_deleted_ancestor(&overlay, path) {
                    return None;
                }
                match overlay.get(path) {
                    Some(OverlayEntry::Deleted) => return None,
                    Some(OverlayEntry::Directory {
                        mode,
                        atime_ns,
                        mtime_ns,
                    }) => Some((EntryKind::Directory, *mode, *atime_ns, *mtime_ns, 0)),
                    Some(OverlayEntry::File {
                        mode,
                        atime_ns,
                        mtime_ns,
                        size,
                        ..
                    }) => Some((EntryKind::File, *mode, *atime_ns, *mtime_ns, *size)),
                    None => None,
                }
            };
            if let Some((kind, mode, atime_ns, mtime_ns, size)) = hit {
                let (mode, atime_ns, mtime_ns, size) = if kind == EntryKind::File {
                    TicketRuntime::staged_file_meta(
                        &view.ticket,
                        path,
                        mode,
                        atime_ns,
                        mtime_ns,
                        size,
                    )
                } else {
                    (mode, atime_ns, mtime_ns, size)
                };
                return Some(ManifestEntry {
                    path: path.clone(),
                    kind,
                    mode,
                    size,
                    atime_ns,
                    mtime_ns,
                    object_id: None,
                    content_digest: None,
                });
            }
        }
        // A staged write on a file that only exists in the generation
        // manifest must still report the staged size/metadata.
        if let Some(ticket) = &view.ticket {
            if ticket.has_pending(path) {
                if let Some(entry) = view.manifest.entries.get(path) {
                    if entry.kind == EntryKind::File {
                        let (mode, atime_ns, mtime_ns, size) = TicketRuntime::staged_file_meta(
                            &view.ticket,
                            path,
                            entry.mode,
                            entry.atime_ns,
                            entry.mtime_ns,
                            entry.size,
                        );
                        return Some(ManifestEntry {
                            path: path.clone(),
                            kind: EntryKind::File,
                            mode,
                            size,
                            atime_ns,
                            mtime_ns,
                            object_id: None,
                            content_digest: None,
                        });
                    }
                }
            }
        }
        view.manifest.entries.get(path).cloned()
    }

    pub fn lookup(&self, view_id: ViewId, path: &LogicalPath) -> Result<ManifestEntry> {
        let view = self.context(view_id)?;
        Self::lookup_in(&view, path).ok_or_else(|| CensorFsError::not_found("path", path))
    }

    /// Snapshot-cache generation for the FUSE adapter: the ticket's
    /// name-mutation counter, or 0 for immutable (manifest-only) views.
    pub fn directory_version(&self, view_id: ViewId) -> u64 {
        self.views
            .read()
            .get(&view_id)
            .and_then(|view| view.ticket.as_ref())
            .map(|ticket| ticket.directory_version())
            .unwrap_or(0)
    }

    pub fn read_file(&self, view_id: ViewId, path: &LogicalPath) -> Result<Vec<u8>> {
        let view = self.context(view_id)?;
        let entry =
            Self::lookup_in(&view, path).ok_or_else(|| CensorFsError::not_found("path", path))?;
        if entry.kind != EntryKind::File {
            return Err(CensorFsError::bad_request("path is not a regular file"));
        }
        if let Some(ticket) = &view.ticket {
            // A staged write is not yet an upper object; materialize it so
            // the read observes the latest buffer state.
            if let Some(pending) = ticket.take_pending(path) {
                ticket.materialize_pending(path, pending)?;
            }
            if let Some(OverlayEntry::File { storage_name, .. }) = ticket.overlay.read().get(path) {
                return ticket.upper.read(storage_name);
            }
        }
        self.store
            .read_object(entry.object_id.unwrap(), entry.content_digest.unwrap())
    }

    pub fn open_file(&self, view_id: ViewId, path: &LogicalPath, writable: bool) -> Result<u64> {
        let view = self.context(view_id)?;
        if writable && !view.handle.can_write {
            return Err(CensorFsError::new(ErrorCode::ReadOnly, "view is read-only"));
        }
        match view.ticket {
            Some(ticket) => {
                // Lazy open: the shared handle buffer is filled on first
                // read/write access (`ensure_loaded`). Open cost stays
                // memory-only, so open-and-fsync or open-and-read-from the
                // kernel page cache never materializes staged content or
                // reads the upper object back just to hold it in memory.
                let data = Arc::new(RwLock::new(Vec::new()));
                let handle = ticket.open_handle(view_id, path.clone(), data, false, writable)?;
                if writable {
                    self.ensure_loaded(view_id, path)?;
                }
                Ok(handle)
            }
            None => Ok(0),
        }
    }

    /// Fill the shared handle buffer of a lazily-opened file on first access
    /// (materializing staged content through the normal read path), then
    /// mark every linked handle loaded. No-op for eager handles.
    fn ensure_loaded(&self, view_id: ViewId, path: &LogicalPath) -> Result<()> {
        let view = self.context(view_id)?;
        let ticket = match view.ticket {
            Some(ticket) => ticket,
            None => return Ok(()),
        };
        let unloaded = {
            let handles = ticket.handles.read();
            handles
                .values()
                .find(|handle| handle.linked && handle.path == *path)
                .map(|handle| !handle.loaded)
                .unwrap_or(false)
        };
        if !unloaded {
            return Ok(());
        }
        // The staged buffer (if any) is the authoritative content; avoid
        // materializing it to the upper layer just to fill the handle.
        let content = match ticket.staged_buffer(path) {
            Some(buffer) => buffer.read().clone(),
            None => self.read_file(view_id, path)?,
        };
        let mut handles = ticket.handles.write();
        for handle in handles.values() {
            if handle.linked && handle.path == *path {
                let mut buffer = handle.data.write();
                if buffer.is_empty() {
                    *buffer = content.clone();
                }
            }
        }
        for handle in handles.values_mut() {
            if handle.linked && handle.path == *path {
                handle.loaded = true;
            }
        }
        Ok(())
    }

    /// Open a file without materializing its staged content. For a freshly
    /// created file the handle shares the pending buffer, so the FUSE CREATE
    /// hot path stays memory-only; the deferred materialization point
    /// (read-back / fsync / freeze) is unchanged. Falls back to a normal
    /// read-through open when nothing is staged.
    pub fn open_created(&self, view_id: ViewId, path: LogicalPath, writable: bool) -> Result<u64> {
        let view = self.context(view_id)?;
        if writable && !view.handle.can_write {
            return Err(CensorFsError::new(ErrorCode::ReadOnly, "view is read-only"));
        }
        match view.ticket {
            Some(ticket) => {
                let (data, loaded) = match ticket.staged_buffer(&path) {
                    // The staged buffer is authoritative; no load is needed.
                    Some(buffer) => (buffer, true),
                    None => (
                        Arc::new(RwLock::new(self.read_file(view_id, &path)?)),
                        true,
                    ),
                };
                ticket.open_handle(view_id, path, data, loaded, writable)
            }
            None => Ok(0),
        }
    }

    pub fn read_handle(
        &self,
        view_id: ViewId,
        handle: u64,
        path: &LogicalPath,
        offset: u64,
        size: u32,
    ) -> Result<Vec<u8>> {
        let guard = if handle == 0 {
            self.read_path_guard(view_id, path)?
        } else {
            self.read_handle_guard(view_id, handle)?
        };
        let mut out = Vec::new();
        guard.with_slice(offset, size, |slice| out.extend_from_slice(slice));
        Ok(out)
    }

    /// Zero-copy read guard for the FUSE hot path: the reply borrows a slice
    /// either from the immutable cached object or from the live handle buffer
    /// under its lock, avoiding the intermediate `Vec` copy.
    ///
    /// One handle-map lookup per read: a loaded handle needs neither its
    /// logical path nor the full-table scan of `ensure_loaded`, and the FUSE
    /// read path is the hottest lock user of the engine.
    pub fn read_handle_guard(&self, view_id: ViewId, handle: u64) -> Result<FileReadGuard> {
        let view = self.context(view_id)?;
        let ticket = view
            .ticket
            .ok_or_else(|| CensorFsError::not_found("file handle", handle))?;
        let (data, loaded, path) = {
            let handles = ticket.handles.read();
            let value = handles
                .get(&handle)
                .filter(|value| value.view_id == view_id)
                .ok_or_else(|| CensorFsError::not_found("file handle", handle))?;
            (Arc::clone(&value.data), value.loaded, value.path.clone())
        };
        if loaded {
            return Ok(FileReadGuard::Live(data));
        }
        self.ensure_loaded(view_id, &path)?;
        // Re-read the entry: a concurrent unlink may have detached the buffer
        // while it was being loaded.
        let data = {
            let handles = ticket.handles.read();
            handles
                .get(&handle)
                .filter(|value| value.view_id == view_id)
                .map(|value| Arc::clone(&value.data))
                .ok_or_else(|| CensorFsError::not_found("file handle", handle))?
        };
        Ok(FileReadGuard::Live(data))
    }

    /// Read guard for a path without a file handle (the kernel does not always
    /// pass one). Materializes a staged write through the normal read path.
    pub fn read_path_guard(&self, view_id: ViewId, path: &LogicalPath) -> Result<FileReadGuard> {
        let view = self.context(view_id)?;
        let entry =
            Self::lookup_in(&view, path).ok_or_else(|| CensorFsError::not_found("path", path))?;
        if entry.kind != EntryKind::File {
            return Err(CensorFsError::bad_request("path is not a regular file"));
        }
        if view.ticket.is_some() {
            return Ok(FileReadGuard::Shared(Arc::new(self.read_file(view_id, path)?)));
        }
        Ok(FileReadGuard::Shared(
            self.store
                .read_object_shared(entry.object_id.unwrap(), entry.content_digest.unwrap())?,
        ))
    }

    pub fn write_handle(
        &self,
        view_id: ViewId,
        handle: u64,
        offset: u64,
        data: &[u8],
    ) -> Result<u32> {
        let view = self.context(view_id)?;
        let ticket = view
            .ticket
            .as_ref()
            .ok_or_else(|| CensorFsError::new(ErrorCode::ReadOnly, "view is read-only"))?;
        // A lazily-opened handle must observe the file's previous content
        // before a write can extend or patch it; fill the shared buffer
        // before taking the mutation/path locks (no lock re-entrance). A
        // handle that is already loaded skips that second table scan entirely.
        // One handle-table lookup per write: the shared `RwLock` is on a hot
        // cache line, so the second acquisition this path used to make cost
        // more than the clone it saved.
        let (buffer, file_path, linked, writable, loaded) = {
            let handles = ticket.handles.read();
            let value = handles
                .get(&handle)
                .filter(|value| value.view_id == view_id)
                .ok_or_else(|| CensorFsError::not_found("file handle", handle))?;
            (
                Arc::clone(&value.data),
                value.path.clone(),
                value.linked,
                value.writable,
                value.loaded,
            )
        };
        if !loaded {
            self.ensure_loaded(view_id, &file_path)?;
        }
        if !writable {
            return Err(CensorFsError::new(
                ErrorCode::AccessDenied,
                "file handle is read-only",
            ));
        }
        let _mutation = ticket.mutation()?;
        let _paths = ticket.path_locks.shared();
        let start = usize::try_from(offset)
            .map_err(|_| CensorFsError::bad_request("write offset is too large"))?;
        let end = start
            .checked_add(data.len())
            .ok_or_else(|| CensorFsError::bad_request("write range overflows"))?;
        let size = {
            let mut contents = buffer.write();
            if contents.len() < end {
                contents.resize(end, 0);
            }
            contents[start..end].copy_from_slice(data);
            // Read the length while the write lock is already held instead of
            // re-acquiring the buffer lock inside `stage_pending`.
            contents.len()
        };
        if linked {
            // Write-back: stage in memory; the object is materialized at a
            // read-back, fsync, or the freeze boundary (`sync_private_state`).
            // The written range is the only dirty range: the flusher streams
            // it and an fsync writes back just that span at its offset.
            // The metadata fallback is lazy: a path that is already staged
            // keeps the mode/atime of its entry, so the overlay probe runs
            // once per path rather than once per write.
            let meta_path = file_path.clone();
            ticket.stage_pending(
                file_path,
                buffer,
                size,
                || Self::file_meta_quick(&view, &meta_path).unwrap_or((0o644, now_ns())),
                Some((start, end)),
            )?;
        }
        Ok(data.len() as u32)
    }

    pub fn truncate_handle(&self, view_id: ViewId, handle: u64, size: u64) -> Result<()> {
        let view = self.context(view_id)?;
        let ticket = view
            .ticket
            .as_ref()
            .ok_or_else(|| CensorFsError::new(ErrorCode::ReadOnly, "view is read-only"))?;
        let (buffer, file_path, linked, writable, loaded) = {
            let handles = ticket.handles.read();
            let file = handles
                .get(&handle)
                .filter(|value| value.view_id == view_id)
                .ok_or_else(|| CensorFsError::not_found("file handle", handle))?;
            (
                Arc::clone(&file.data),
                file.path.clone(),
                file.linked,
                file.writable,
                file.loaded,
            )
        };
        let size = usize::try_from(size)
            .map_err(|_| CensorFsError::bad_request("file size exceeds address space"))?;
        // Shrinking/growing must observe previous content for lazily-opened
        // handles; fill the shared buffer before the mutation/path locks.
        if !loaded {
            self.ensure_loaded(view_id, &file_path)?;
        }
        if !writable {
            return Err(CensorFsError::new(
                ErrorCode::AccessDenied,
                "file handle is read-only",
            ));
        }
        let _mutation = ticket.mutation()?;
        let _paths = ticket.path_locks.shared();
        let size = {
            let mut data = buffer.write();
            if size > data.len() {
                let additional = size - data.len();
                data.try_reserve_exact(additional).map_err(|_| {
                    CensorFsError::new(ErrorCode::NoSpace, "file size exceeds available memory")
                })?;
            }
            data.resize(size, 0);
            size
        };
        if linked {
            // Truncate only changes the length: bytes below the new size are
            // unchanged and a grow is zero-filled by `set_len` at
            // materialization, so no range is marked dirty.
            let meta_path = file_path.clone();
            ticket.stage_pending(
                file_path,
                buffer,
                size,
                || {
                    Self::lookup_in(&view, &meta_path)
                        .map(|entry| (entry.mode, entry.atime_ns))
                        .unwrap_or((0o644, now_ns()))
                },
                None,
            )?;
        }
        Ok(())
    }

    pub fn release_file(&self, view_id: ViewId, handle: u64) -> Result<()> {
        if handle == 0 {
            return Ok(());
        }
        let view = self
            .views
            .read()
            .get(&view_id)
            .cloned()
            .ok_or_else(|| CensorFsError::not_found("view", view_id))?;
        let ticket = view
            .ticket
            .ok_or_else(|| CensorFsError::not_found("file handle", handle))?;
        ticket.release_handle(handle)
    }

    fn require_parent(view: &ViewContext, path: &LogicalPath) -> Result<()> {
        let parent = path
            .parent()
            .ok_or_else(|| CensorFsError::bad_request("cannot mutate the view root"))?;
        match Self::lookup_in(view, &parent) {
            Some(entry) if entry.kind == EntryKind::Directory => Ok(()),
            _ => Err(CensorFsError::not_found("parent directory", parent)),
        }
    }

    fn new_upper_file(ticket: &TicketRuntime, data: &[u8]) -> Result<(String, u64)> {
        ticket.upper.write_new(data)
    }

    pub fn create_file(
        &self,
        view_id: ViewId,
        path: LogicalPath,
        data: &[u8],
        mode: u32,
        exclusive: bool,
    ) -> Result<()> {
        self.create_file_entry(view_id, path, data, mode, exclusive).map(|_| ())
    }

    /// Create a file and hand back both the resulting entry and the staged
    /// buffer, so the FUSE CREATE path can open a handle on that exact buffer
    /// without a second engine lookup or pending-table scan.
    pub fn create_file_entry(
        &self,
        view_id: ViewId,
        path: LogicalPath,
        data: &[u8],
        mode: u32,
        exclusive: bool,
    ) -> Result<(ManifestEntry, Arc<RwLock<Vec<u8>>>)> {
        let view = self.context(view_id)?;
        if !view.handle.can_write {
            return Err(CensorFsError::new(ErrorCode::ReadOnly, "view is read-only"));
        }
        let ticket = view.ticket.as_ref().unwrap();
        let _mutation = ticket.mutation()?;
        let _paths = ticket.path_locks.exclusive();
        Self::require_parent(&view, &path)?;
        // One existence probe covers the exclusive-create check, the directory
        // guard and atime reuse (was three lookups on the create hot path).
        let existing = Self::lookup_in(&view, &path);
        if exclusive && existing.is_some() {
            return Err(CensorFsError::new(
                ErrorCode::AlreadyExistsDifferent,
                "path already exists",
            ));
        }
        if matches!(&existing, Some(entry) if entry.kind == EntryKind::Directory) {
            return Err(CensorFsError::bad_request(
                "cannot replace a directory with a file",
            ));
        }
        let atime_ns = existing.map(|entry| entry.atime_ns).unwrap_or_else(now_ns);
        // Deferred creation: reserve the object name, make the file visible
        // via the overlay, and stage the content in memory. The upper object
        // and the journal Upsert appear together at the next materialization
        // point (read-back / fsync / freeze) — same durability rule as
        // write-back data. create therefore costs only memory operations.
        let storage_name = ticket.upper.reserve_name();
        let size = data.len() as u64;
        let mtime_ns = now_ns();
        let entry = OverlayEntry::File {
            storage_name: storage_name.clone(),
            mode: mode & 0o777,
            atime_ns,
            mtime_ns,
            size,
        };
        ticket.overlay.write().insert(path.clone(), entry);
        ticket.bump_directory_version();
        let buffer = Arc::new(RwLock::new(data.to_vec()));
        ticket.update_linked_buffers(&path, data);
        ticket.stage_create(
            path.clone(),
            Arc::clone(&buffer),
            mode & 0o777,
            atime_ns,
            storage_name,
        )?;
        Ok((
            ManifestEntry {
                path,
                kind: EntryKind::File,
                mode: mode & 0o777,
                size,
                atime_ns,
                mtime_ns,
                object_id: None,
                content_digest: None,
            },
            buffer,
        ))
    }

    /// Attach an open handle to a buffer staged by `create_file_entry`, so a
    /// freshly created file can be opened without re-reading or materializing.
    pub fn open_staged(
        &self,
        view_id: ViewId,
        path: LogicalPath,
        data: Arc<RwLock<Vec<u8>>>,
        writable: bool,
    ) -> Result<u64> {
        let view = self.context(view_id)?;
        if writable && !view.handle.can_write {
            return Err(CensorFsError::new(ErrorCode::ReadOnly, "view is read-only"));
        }
        match view.ticket {
            Some(ticket) => ticket.open_handle(view_id, path, data, true, writable),
            None => Ok(0),
        }
    }

    pub fn write_file(&self, view_id: ViewId, path: LogicalPath, data: &[u8]) -> Result<()> {
        let existing = self.lookup(view_id, &path);
        match existing {
            Ok(entry) if entry.kind == EntryKind::File => {
                self.create_file(view_id, path, data, entry.mode, false)
            }
            Ok(_) => Err(CensorFsError::bad_request("path is not a regular file")),
            Err(error) if error.code == ErrorCode::NotFound => {
                self.create_file(view_id, path, data, 0o644, true)
            }
            Err(error) => Err(error),
        }
    }

    pub fn truncate(&self, view_id: ViewId, path: LogicalPath, size: u64) -> Result<()> {
        let mut data = self.read_file(view_id, &path)?;
        let size = usize::try_from(size)
            .map_err(|_| CensorFsError::bad_request("file size exceeds address space"))?;
        if size > data.len() {
            let additional = size - data.len();
            data.try_reserve_exact(additional).map_err(|_| {
                CensorFsError::new(ErrorCode::NoSpace, "file size exceeds available memory")
            })?;
        }
        data.resize(size, 0);
        self.write_file(view_id, path, &data)
    }

    pub fn mkdir(&self, view_id: ViewId, path: LogicalPath, mode: u32) -> Result<()> {
        let view = self.context(view_id)?;
        if !view.handle.can_write {
            return Err(CensorFsError::new(ErrorCode::ReadOnly, "view is read-only"));
        }
        let ticket = view.ticket.as_ref().unwrap();
        let _mutation = ticket.mutation()?;
        let _paths = ticket.path_locks.exclusive();
        Self::require_parent(&view, &path)?;
        if Self::lookup_in(&view, &path).is_some() {
            return Err(CensorFsError::new(
                ErrorCode::AlreadyExistsDifferent,
                "path already exists",
            ));
        }
        let entry = OverlayEntry::Directory {
            mode: mode & 0o777,
            atime_ns: now_ns(),
            mtime_ns: now_ns(),
        };
        ticket.overlay.write().insert(path.clone(), entry.clone());
        ticket.append_delta(DeltaOp::Mkdir, path, None, Some(entry))
    }

    /// Collect direct children of `directory` using a BTreeMap range scan
    /// over its subtree (O(subtree)) instead of walking every manifest entry.
    fn direct_children<V>(
        directory: &LogicalPath,
        entries: &BTreeMap<LogicalPath, V>,
        paths: &mut BTreeSet<LogicalPath>,
    ) {
        if directory.is_root() {
            // Path ordering is lexicographic over full bytes, so root children
            // are interleaved with their subtrees; a full scan is required.
            for path in entries.keys() {
                if path.parent().as_ref() == Some(directory) {
                    paths.insert(path.clone());
                }
            }
            return;
        }
        let mut prefix = directory.as_bytes().to_vec();
        prefix.push(b'/');
        // Range starts at `directory/` — NOT at `directory` itself. Sibling
        // names that extend the prefix with a byte below '/' (e.g. directory
        // `bench-meta`, sibling `bench-meta-t1`: '-' 0x2D < '/' 0x2F) sort
        // between `directory` and `directory/...`, so starting at
        // `directory` and breaking on the first non-prefixed key would stop
        // before ever reaching the real children. From the `directory/` lower
        // bound the whole descendant block is contiguous, so breaking on the
        // first non-prefixed key is safe.
        for (path, _) in entries.range(LogicalPath::subtree_prefix(directory)..) {
            if !path.as_bytes().starts_with(&prefix) {
                break;
            }
            if path.parent().as_ref() == Some(directory) {
                paths.insert(path.clone());
            }
        }
    }

    pub fn readdir(&self, view_id: ViewId, directory: &LogicalPath) -> Result<Vec<ManifestEntry>> {
        let view = self.context(view_id)?;
        let dir = Self::lookup_in(&view, directory)
            .ok_or_else(|| CensorFsError::not_found("directory", directory))?;
        if dir.kind != EntryKind::Directory {
            return Err(CensorFsError::bad_request("path is not a directory"));
        }
        let mut paths = BTreeSet::new();
        Self::direct_children(directory, &view.manifest.entries, &mut paths);
        if let Some(ticket) = &view.ticket {
            let overlay = ticket.overlay.read();
            Self::direct_children(directory, &overlay, &mut paths);
        }
        Ok(paths
            .into_iter()
            .filter_map(|p| Self::lookup_in(&view, &p))
            .collect())
    }

    pub fn unlink(&self, view_id: ViewId, path: LogicalPath) -> Result<()> {
        let view = self.context(view_id)?;
        if !view.handle.can_write {
            return Err(CensorFsError::new(ErrorCode::ReadOnly, "view is read-only"));
        }
        let ticket = view.ticket.as_ref().unwrap();
        let _mutation = ticket.mutation()?;
        let _paths = ticket.path_locks.exclusive();
        let existing =
            Self::lookup_in(&view, &path).ok_or_else(|| CensorFsError::not_found("path", &path))?;
        if existing.kind != EntryKind::File {
            return Err(CensorFsError::bad_request("unlink requires a regular file"));
        }
        // Preserve open→unlink→read-handle: an unloaded lazy handle must
        // capture the content before the overlay entry is removed.
        self.ensure_loaded(view_id, &path)?;
        ticket.discard_pending(&path);
        ticket
            .overlay
            .write()
            .insert(path.clone(), OverlayEntry::Deleted);
        ticket.bump_directory_version();
        ticket.mark_unlinked(&path);
        ticket.append_delta(DeltaOp::Delete, path, None, Some(OverlayEntry::Deleted))
    }

    pub fn rmdir(&self, view_id: ViewId, path: LogicalPath) -> Result<()> {
        let view = self.context(view_id)?;
        if !view.handle.can_write {
            return Err(CensorFsError::new(ErrorCode::ReadOnly, "view is read-only"));
        }
        if path.is_root() {
            return Err(CensorFsError::bad_request("cannot remove the view root"));
        }
        let ticket = view.ticket.as_ref().unwrap();
        let _mutation = ticket.mutation()?;
        let _paths = ticket.path_locks.exclusive();
        let existing =
            Self::lookup_in(&view, &path).ok_or_else(|| CensorFsError::not_found("path", &path))?;
        if existing.kind != EntryKind::Directory {
            return Err(CensorFsError::bad_request("rmdir requires a directory"));
        }
        if !self.readdir(view_id, &path)?.is_empty() {
            return Err(CensorFsError::new(
                ErrorCode::DirectoryNotEmpty,
                "directory is not empty",
            ));
        }
        ticket
            .overlay
            .write()
            .insert(path.clone(), OverlayEntry::Deleted);
        ticket.bump_directory_version();
        ticket.append_delta(DeltaOp::Rmdir, path, None, Some(OverlayEntry::Deleted))
    }

    fn merged_tree(view: &ViewContext) -> BTreeMap<LogicalPath, ManifestEntry> {
        let mut result = view.manifest.entries.clone();
        if let Some(ticket) = &view.ticket {
            for (path, entry) in ticket.overlay.read().iter() {
                match entry {
                    OverlayEntry::Deleted => {
                        result.retain(|p, _| p != path && !p.starts_with_dir(path));
                    }
                    OverlayEntry::Directory {
                        mode,
                        atime_ns,
                        mtime_ns,
                    } => {
                        result.insert(
                            path.clone(),
                            ManifestEntry {
                                path: path.clone(),
                                kind: EntryKind::Directory,
                                mode: *mode,
                                size: 0,
                                atime_ns: *atime_ns,
                                mtime_ns: *mtime_ns,
                                object_id: None,
                                content_digest: None,
                            },
                        );
                    }
                    OverlayEntry::File {
                        mode,
                        atime_ns,
                        mtime_ns,
                        size,
                        ..
                    } => {
                        result.insert(
                            path.clone(),
                            ManifestEntry {
                                path: path.clone(),
                                kind: EntryKind::File,
                                mode: *mode,
                                size: *size,
                                atime_ns: *atime_ns,
                                mtime_ns: *mtime_ns,
                                object_id: None,
                                content_digest: None,
                            },
                        );
                    }
                }
            }
        }
        result
    }

    pub fn rename(&self, view_id: ViewId, source: LogicalPath, target: LogicalPath) -> Result<()> {
        let view = self.context(view_id)?;
        if !view.handle.can_write {
            return Err(CensorFsError::new(ErrorCode::ReadOnly, "view is read-only"));
        }
        if source == target {
            return Ok(());
        }
        if target.starts_with_dir(&source) {
            return Err(CensorFsError::bad_request(
                "cannot move a directory inside itself",
            ));
        }
        let ticket = view.ticket.as_ref().unwrap();
        let _mutation = ticket.mutation()?;
        let _paths = ticket.path_locks.exclusive();
        Self::require_parent(&view, &target)?;
        let tree = Self::merged_tree(&view);
        let source_entry = tree
            .get(&source)
            .cloned()
            .ok_or_else(|| CensorFsError::not_found("path", &source))?;
        if let Some(target_entry) = tree.get(&target) {
            if source_entry.kind != target_entry.kind {
                return Err(CensorFsError::bad_request(
                    "rename cannot replace a path of a different type",
                ));
            }
            if target_entry.kind == EntryKind::Directory
                && tree.keys().any(|path| path.starts_with_dir(&target))
            {
                return Err(CensorFsError::new(
                    ErrorCode::StateChanged,
                    "rename target directory is not empty",
                ));
            }
        }
        let selected: Vec<_> = tree
            .iter()
            .filter(|(p, _)| *p == &source || p.starts_with_dir(&source))
            .map(|(p, e)| (p.clone(), e.clone()))
            .collect();
        // Lazy handles opened on the source paths must be loaded before the
        // paths move, or a first read after the rename would resolve the
        // (now stale) path and lose the content.
        for (old, entry) in &selected {
            if entry.kind == EntryKind::File {
                self.ensure_loaded(view_id, old)?;
            }
        }
        let source_prefix = source.as_bytes().to_vec();
        let mut changes = Vec::new();
        for (old, entry) in selected {
            let suffix = &old.as_bytes()[source_prefix.len()..];
            let mut new_bytes = target.as_bytes().to_vec();
            new_bytes.extend_from_slice(suffix);
            let new_path = LogicalPath::new(new_bytes)?;
            let overlay_entry = match entry.kind {
                EntryKind::Directory => OverlayEntry::Directory {
                    mode: entry.mode,
                    atime_ns: entry.atime_ns,
                    mtime_ns: entry.mtime_ns,
                },
                EntryKind::File => {
                    if let Some(OverlayEntry::File {
                        storage_name,
                        mode,
                        atime_ns,
                        mtime_ns,
                        size,
                    }) = ticket.overlay.read().get(&old).cloned()
                    {
                        OverlayEntry::File {
                            storage_name,
                            mode,
                            atime_ns,
                            mtime_ns,
                            size,
                        }
                    } else {
                        let data = self
                            .store
                            .read_object(entry.object_id.unwrap(), entry.content_digest.unwrap())?;
                        let (storage_name, size) = Self::new_upper_file(ticket, &data)?;
                        OverlayEntry::File {
                            storage_name,
                            mode: entry.mode,
                            atime_ns: entry.atime_ns,
                            mtime_ns: entry.mtime_ns,
                            size,
                        }
                    }
                }
            };
            changes.push((new_path, overlay_entry));
        }
        {
            let mut overlay = ticket.overlay.write();
            overlay.insert(source.clone(), OverlayEntry::Deleted);
            for (path, entry) in &changes {
                overlay.insert(path.clone(), entry.clone());
            }
            ticket.bump_directory_version();
        }
        ticket.discard_pending(&target);
        ticket.move_pending(&source, &target);
        ticket.mark_unlinked(&target);
        ticket.move_handles(&source, &target);
        ticket.append_delta(DeltaOp::Rename, source, Some(target), None)
    }

    /// Create a hard link `target` -> `source`.
    ///
    /// CensorFS has no cross-path inode sharing: every overlay entry owns a
    /// private upper-layer object. So a hard link is modeled as a copy-up of
    /// the source content into a fresh object at the target path. This matches
    /// the only real caller (atomic no-replace publish: `link(temp, final)`
    /// then unlink temp), which never relies on shared-inode semantics — it
    /// only needs the publish to succeed and to fail with EEXIST if `target`
    /// already exists. Hard-linking a directory is rejected (EPERM), as on
    /// Linux.
    pub fn link(
        &self,
        view_id: ViewId,
        source: LogicalPath,
        target: LogicalPath,
    ) -> Result<()> {
        let view = self.context(view_id)?;
        if !view.handle.can_write {
            return Err(CensorFsError::new(ErrorCode::ReadOnly, "view is read-only"));
        }
        if source == target {
            return Err(CensorFsError::new(
                ErrorCode::AlreadyExistsDifferent,
                "link source and target are the same",
            ));
        }
        let ticket = view.ticket.as_ref().unwrap();
        let _mutation = ticket.mutation()?;
        let _paths = ticket.path_locks.exclusive();
        Self::require_parent(&view, &target)?;
        let source_entry = Self::lookup_in(&view, &source)
            .ok_or_else(|| CensorFsError::not_found("path", &source))?;
        if source_entry.kind != EntryKind::File {
            return Err(CensorFsError::new(
                ErrorCode::Unsupported,
                "hard links are only supported for regular files",
            ));
        }
        if Self::lookup_in(&view, &target).is_some() {
            return Err(CensorFsError::new(
                ErrorCode::AlreadyExistsDifferent,
                "target path already exists",
            ));
        }
        // Copy-up the source content into a new upper object at the target.
        let data = self.read_file(view_id, &source)?;
        let (storage_name, size) = Self::new_upper_file(ticket, &data)?;
        let entry = OverlayEntry::File {
            storage_name,
            mode: source_entry.mode,
            atime_ns: now_ns(),
            mtime_ns: source_entry.mtime_ns,
            size,
        };
        ticket.overlay.write().insert(target.clone(), entry.clone());
        ticket.bump_directory_version();
        ticket.append_delta(DeltaOp::Upsert, target, None, Some(entry))
    }

    pub fn chmod(&self, view_id: ViewId, path: LogicalPath, mode: u32) -> Result<()> {
        let view = self.context(view_id)?;
        if !view.handle.can_write {
            return Err(CensorFsError::new(ErrorCode::ReadOnly, "view is read-only"));
        }
        let ticket = view.ticket.as_ref().unwrap();
        let _mutation = ticket.mutation()?;
        let _paths = ticket.path_locks.exclusive();
        let entry =
            Self::lookup_in(&view, &path).ok_or_else(|| CensorFsError::not_found("path", &path))?;
        let updated = match ticket.overlay.read().get(&path).cloned() {
            Some(OverlayEntry::File {
                storage_name,
                atime_ns,
                mtime_ns,
                size,
                ..
            }) => OverlayEntry::File {
                storage_name,
                mode: mode & 0o777,
                atime_ns,
                mtime_ns,
                size,
            },
            Some(OverlayEntry::Directory {
                atime_ns, mtime_ns, ..
            }) => OverlayEntry::Directory {
                mode: mode & 0o777,
                atime_ns,
                mtime_ns,
            },
            _ if entry.kind == EntryKind::Directory => OverlayEntry::Directory {
                mode: mode & 0o777,
                atime_ns: entry.atime_ns,
                mtime_ns: entry.mtime_ns,
            },
            _ => {
                let data = self.read_file(view_id, &path)?;
                let (storage_name, size) = Self::new_upper_file(ticket, &data)?;
                OverlayEntry::File {
                    storage_name,
                    mode: mode & 0o777,
                    atime_ns: entry.atime_ns,
                    mtime_ns: entry.mtime_ns,
                    size,
                }
            }
        };
        ticket.patch_pending(&path, Some(mode & 0o777), None, None);
        ticket.overlay.write().insert(path.clone(), updated.clone());
        ticket.append_delta(DeltaOp::Metadata, path, None, Some(updated))
    }

    pub fn utimens(
        &self,
        view_id: ViewId,
        path: LogicalPath,
        atime_ns: u64,
        mtime_ns: u64,
    ) -> Result<()> {
        self.utimens_partial(view_id, path, Some(atime_ns), Some(mtime_ns))
            .map(|_| ())
    }

    /// Partial time update that returns the resulting entry, so the FUSE
    /// SETATTR reply does not need a second engine lookup.
    pub fn utimens_partial(
        &self,
        view_id: ViewId,
        path: LogicalPath,
        atime_ns: Option<u64>,
        mtime_ns: Option<u64>,
    ) -> Result<ManifestEntry> {
        let view = self.context(view_id)?;
        if !view.handle.can_write {
            return Err(CensorFsError::new(ErrorCode::ReadOnly, "view is read-only"));
        }
        let ticket = view.ticket.as_ref().unwrap();
        let _mutation = ticket.mutation()?;
        let _paths = ticket.path_locks.exclusive();
        let entry =
            Self::lookup_in(&view, &path).ok_or_else(|| CensorFsError::not_found("path", &path))?;
        let atime_ns = atime_ns.unwrap_or(entry.atime_ns);
        let mtime_ns = mtime_ns.unwrap_or(entry.mtime_ns);
        let updated = match ticket.overlay.read().get(&path).cloned() {
            Some(OverlayEntry::File {
                storage_name,
                mode,
                size,
                ..
            }) => OverlayEntry::File {
                storage_name,
                mode,
                atime_ns,
                mtime_ns,
                size,
            },
            Some(OverlayEntry::Directory { mode, .. }) => OverlayEntry::Directory {
                mode,
                atime_ns,
                mtime_ns,
            },
            _ if entry.kind == EntryKind::Directory => OverlayEntry::Directory {
                mode: entry.mode,
                atime_ns,
                mtime_ns,
            },
            _ => {
                let data = self.read_file(view_id, &path)?;
                let (storage_name, size) = Self::new_upper_file(ticket, &data)?;
                OverlayEntry::File {
                    storage_name,
                    mode: entry.mode,
                    atime_ns,
                    mtime_ns,
                    size,
                }
            }
        };
        ticket.patch_pending(&path, None, Some(atime_ns), Some(mtime_ns));
        ticket.overlay.write().insert(path.clone(), updated.clone());
        ticket.append_delta(DeltaOp::Metadata, path.clone(), None, Some(updated))?;
        Self::lookup_in(&view, &path).ok_or_else(|| CensorFsError::not_found("path", &path))
    }

    /// True when the overlay tombstone says this path no longer exists and no
    /// staged write is pending for it. The FUSE adapter uses this to answer the
    /// close-time mtime SETATTR of an already-unlinked inode without mutating
    /// (there is no upper object and the timestamp is not durable).
    pub fn is_deleted(&self, view_id: ViewId, path: &LogicalPath) -> bool {
        let Ok(view) = self.context(view_id) else {
            return false;
        };
        let Some(ticket) = view.ticket else {
            return false;
        };
        let deleted = {
            let overlay = ticket.overlay.read();
            matches!(overlay.get(path), Some(OverlayEntry::Deleted))
        };
        deleted && !ticket.has_pending(path)
    }

    /// FUSE fsync op: scope the sync to the single requested file (drain its
    /// in-flight chunk, materialize its staged write, fsync its object). The
    /// whole-ticket sweep stays at the freeze boundary.
    pub fn fsync(&self, view_id: ViewId, path: &LogicalPath) -> Result<()> {
        let view = self.context(view_id)?;
        if let Some(ticket) = view.ticket {
            ticket.sync_file(path)?;
        }
        Ok(())
    }

    pub fn persist_ticket_meta(&self, ticket: &TicketRuntime) -> Result<()> {
        let meta = ticket.meta.read().clone();
        self.persist.write_record(
            &self.persist.ticket_meta_path(meta.ticket_id),
            crate::codec::RecordKind::Ticket,
            &meta,
            false,
        )
    }
}
