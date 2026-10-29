use crate::codec;
use crate::error::{ErrorCode, Result, CensorFsError};
use crate::ids::*;
use crate::model::*;
use crate::persist::Persistence;
use crate::store::VersionStore;
use crate::upper::UpperDirectory;
use parking_lot::{Condvar, Mutex, RwLock};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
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

#[derive(Debug, Default)]
struct PathLockState {
    held: HashSet<LogicalPath>,
}

#[derive(Debug, Default)]
struct PathLockTable {
    state: Mutex<PathLockState>,
    cv: Condvar,
}

#[derive(Debug)]
struct PathGuard {
    table: Arc<PathLockTable>,
    paths: Vec<LogicalPath>,
}

impl PathLockTable {
    fn lock(self: &Arc<Self>, mut paths: Vec<LogicalPath>) -> PathGuard {
        paths.sort();
        paths.dedup();
        let mut state = self.state.lock();
        while paths.iter().any(|path| {
            state.held.iter().any(|held| {
                path == held || path.starts_with_dir(held) || held.starts_with_dir(path)
            })
        }) {
            self.cv.wait(&mut state);
        }
        state.held.extend(paths.iter().cloned());
        drop(state);
        PathGuard {
            table: Arc::clone(self),
            paths,
        }
    }
}

impl Drop for PathGuard {
    fn drop(&mut self) {
        let mut state = self.table.state.lock();
        for path in &self.paths {
            state.held.remove(path);
        }
        self.table.cv.notify_all();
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

/// Streaming progress of the background flusher for one pending entry.
/// `flushed_len` bytes of the buffer are already written to the storage
/// object; the final synchronous materialization only
/// writes the tail. `poisoned` disables streaming for the entry (an in-place
/// write below the watermark or an IO error) so correctness never depends on
/// the background thread — the fsync-time path rewrites the full object.
#[derive(Debug, Default, Clone)]
struct FlushCursor {
    flushed_len: usize,
    inflight: bool,
    quiesce: bool,
    poisoned: bool,
}

/// One streamed range handed from the pending lock to the flusher thread.
#[derive(Debug)]
struct ChunkTask {
    path: LogicalPath,
    buffer: Arc<RwLock<Vec<u8>>>,
    storage_name: String,
    from: usize,
    to: usize,
}

/// Upper bound of one streamed chunk; keeps the buffer read lock short so
/// concurrent writers never stall behind a large memcpy. 8MiB per cycle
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

/// Upper bound on buffered (not yet materialized) bytes per ticket; staging
/// beyond this limit falls back to write-through for the current write.
const PENDING_BYTES_LIMIT: usize = 256 * 1024 * 1024;

#[derive(Debug)]
pub struct TicketRuntime {
    pub meta: RwLock<TicketMeta>,
    pub overlay: RwLock<BTreeMap<LogicalPath, OverlayEntry>>,
    upper: UpperDirectory,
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
    handles: Mutex<HashMap<u64, OpenHandle>>,
    pending: Mutex<PendingState>,
    /// Paired with the `pending` lock: quiesce handshake between synchronous
    /// consumers (`take_pending`, `sync_private_state`) and in-flight chunks.
    flush_cv: Condvar,
    /// While set, the flusher starts no new chunks (drain window).
    flush_gate: AtomicBool,
    /// Stream interval; `None` (`CENSORFS_BG_FLUSH_MS=0`) disables the
    /// background flusher entirely.
    bg_flush: Option<Duration>,
    flusher: Mutex<Option<std::thread::JoinHandle<()>>>,
    next_handle: AtomicU64,
    directory_version: AtomicU64,
}

impl TicketRuntime {
    pub fn new(meta: TicketMeta, ticket_dir: &Path) -> Result<Self> {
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
            delta_path,
            delta_file: Mutex::new(delta_file),
            delta_seq: AtomicU64::new(0),
            inflight: AtomicU64::new(0),
            writable_handles: AtomicU64::new(0),
            freeze_wait: Mutex::new(()),
            freeze_cv: Condvar::new(),
            path_locks: Arc::new(PathLockTable::default()),
            handles: Mutex::new(HashMap::new()),
            pending: Mutex::new(PendingState::default()),
            flush_cv: Condvar::new(),
            flush_gate: AtomicBool::new(false),
            bg_flush: bg_flush_interval(),
            flusher: Mutex::new(None),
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
        let mut handles = self.handles.lock();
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
            .lock()
            .remove(&handle)
            .ok_or_else(|| CensorFsError::not_found("file handle", handle))?;
        if value.writable {
            self.writable_handles.fetch_sub(1, Ordering::SeqCst);
        }
        self.freeze_cv.notify_all();
        Ok(())
    }

    fn release_view_handles(&self, view_id: ViewId) {
        let mut handles = self.handles.lock();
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
        let mut handles = self.handles.lock();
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
        for handle in self.handles.lock().values_mut() {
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
        let mut handles = self.handles.lock();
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
    /// A previously reserved creation name (see `stage_create`) survives the
    /// restage so materialization keeps honoring the overlay entry.
    fn stage_pending(
        &self,
        path: LogicalPath,
        data: Arc<RwLock<Vec<u8>>>,
        mode: u32,
        atime_ns: u64,
        dirty_from: usize,
    ) -> Result<()> {
        let size = data.read().len();
        let write_through = {
            let mut state = self.pending.lock();
            let (storage_name, flush) = match state.map.get(&path) {
                Some(old) => {
                    // Keep the background flusher's streaming progress across
                    // a restage; a write that lands below the watermark (or a
                    // full-buffer rewrite such as truncate) invalidates it.
                    // A transient quiesce (rename/unlink race) resumes.
                    let mut flush = old.flush.clone().unwrap_or_default();
                    if dirty_from < flush.flushed_len {
                        flush.poisoned = true;
                    }
                    flush.quiesce = false;
                    (old.storage_name.clone(), Some(flush))
                }
                None => (None, Some(FlushCursor::default())),
            };
            if let Some(old) = state
                .map
                .insert(path.clone(), PendingWrite { data, mode, atime_ns, mtime_ns: now_ns(), size, storage_name, flush })
            {
                state.bytes -= old.size;
            }
            state.bytes += size;
            state.bytes > PENDING_BYTES_LIMIT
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
                flush: Some(FlushCursor::default()),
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
                    if let Some(flush) = pending.flush.as_mut() {
                        flush.quiesce = true;
                    }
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
            if let Some(mut value) = state.map.remove(&old) {
                // The chunk commit looks entries up by storage name, so a
                // rename mid-flight keeps its progress bookkeeping consistent;
                // quiesce just makes the commit a no-op for this cycle.
                if value.flush.as_ref().is_some_and(|f| f.inflight) {
                    if let Some(flush) = value.flush.as_mut() {
                        flush.quiesce = true;
                    }
                }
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

    /// Turn a staged write into a real upper-layer object and record it in
    /// the overlay plus the delta journal (single Upsert frame). A reserved
    /// name from a deferred creation is honored so the overlay entry (and
    /// the journal frame) keep referencing one stable object.
    fn materialize_pending(&self, path: &LogicalPath, pending: PendingWrite) -> Result<()> {
        let (storage_name, size, mode, atime_ns, mtime_ns) = {
            let guard = pending.data.read();
            // A clean streaming cursor means bytes [0..flushed_len] are
            // already in the object file; writing only the
            // tail keeps the physical write of every byte to exactly once.
            let clean_stream = pending.flush.as_ref().is_some_and(|flush| {
                !flush.poisoned && !flush.inflight && flush.flushed_len > 0
            });
            let (storage_name, size) = match &pending.storage_name {
                Some(name) => {
                    if clean_stream {
                        let flushed = pending.flush.as_ref().map(|f| f.flushed_len).unwrap_or(0);
                        self.upper
                            .write_named_at(name, flushed, &guard[flushed.min(guard.len())..])?;
                    } else {
                        self.upper.write_named(name, &guard)?;
                    }
                    (name.clone(), guard.len() as u64)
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
    }

    fn materialize_all_pending(&self) -> Result<()> {
        let staged: Vec<(LogicalPath, PendingWrite)> = {
            let mut state = self.pending.lock();
            let staged: Vec<_> = state.map.drain().collect();
            state.bytes = 0;
            staged
        };
        for (path, pending) in staged {
            self.materialize_pending(&path, pending)?;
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
                        if let Some(flush) = pending.flush.as_mut() {
                            flush.quiesce = true;
                        }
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
        self.sync_private_state()?;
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
        if slot.is_some() {
            return;
        }
        let weak = Arc::downgrade(self);
        *slot = std::thread::Builder::new()
            .name("censorfs-flush".into())
            .spawn(move || {
                while let Some(ticket) = weak.upgrade() {
                    if !ticket.flush_cycle() {
                        // No chunk advanced (nothing staged or already caught
                        // up): idle until the next tick. While a backlog
                        // exists the loop runs back-to-back so the disk
                        // never idles between chunks.
                        std::thread::sleep(ticket.bg_flush.unwrap_or_default());
                    }
                    drop(ticket);
                }
            })
            .ok();
    }

    /// One streaming pass: snapshot chunk tasks under the pending lock,
    /// execute the IO without any lock held, then commit the watermarks.
    /// Returns whether any chunk advanced.
    fn flush_cycle(self: &Arc<Self>) -> bool {
        let tasks: Vec<ChunkTask> = {
            let mut state = self.pending.lock();
            if state.map.is_empty() || self.flush_gate.load(Ordering::SeqCst) {
                return false;
            }
            let mut tasks = Vec::new();
            for (path, pending) in state.map.iter_mut() {
                let Some(flush) = pending.flush.as_mut() else {
                    continue;
                };
                if flush.poisoned || flush.inflight || flush.quiesce {
                    continue;
                }
                if pending.storage_name.is_none() {
                    // Pure UUID allocation, no IO — safe under the lock.
                    pending.storage_name = Some(self.upper.reserve_name());
                }
                if pending.size <= flush.flushed_len {
                    continue;
                }
                flush.inflight = true;
                let to = pending.size.min(flush.flushed_len + FLUSH_CHUNK_BYTES);
                tasks.push(ChunkTask {
                    path: path.clone(),
                    buffer: Arc::clone(&pending.data),
                    storage_name: pending.storage_name.clone().unwrap(),
                    from: flush.flushed_len,
                    to,
                });
            }
            tasks
        };
        if tasks.is_empty() {
            return false;
        }
        let mut results = Vec::with_capacity(tasks.len());
        for task in tasks {
            let chunk = task.buffer.read().get(task.from..task.to).map(Vec::from);
            let outcome = match chunk {
                Some(bytes) => self.upper.write_range(&task.storage_name, task.from, &bytes),
                // The buffer shrank under us (truncate race): poison so the
                // synchronous path rewrites the object from scratch.
                None => Err(CensorFsError::bad_request("buffer shrank below cursor")),
            };
            results.push((task, outcome.is_ok()));
        }
        // Commit the watermarks before fsyncing: the cursor only asserts
        // "bytes are in the object file" (page-cache coherent), never "bytes
        // are durable" — crash safety never depends on the flusher, since a
        // crash before the boundary discards the ticket. Committing early
        // lets a concurrent per-file fsync's quiesce handshake proceed after
        // at most one pwrite instead of waiting out a full fsync.
        {
            let mut state = self.pending.lock();
            let mut advanced = false;
            for (task, ok) in results.iter() {
                let ok = *ok;
                let Some(pending) = state
                    .map
                    .values_mut()
                    .find(|pending| pending.storage_name.as_deref() == Some(task.storage_name.as_str()))
                else {
                    continue;
                };
                if let Some(flush) = pending.flush.as_mut() {
                    if ok && !flush.quiesce && !flush.poisoned && flush.flushed_len == task.from && pending.size >= task.to {
                        flush.flushed_len = task.to;
                        advanced = true;
                    } else if !ok {
                        flush.poisoned = true;
                    }
                    flush.inflight = false;
                }
            }
            self.flush_cv.notify_all();
            if !advanced {
                return false;
            }
        }
        // Per-object fsync: starts physical writes while the kernel is still
        // delivering FUSE writeback pages (or while the write loop runs), so
        // disk time overlaps with data arrival instead of serializing behind
        // it at the fsync boundary. With 8MiB chunks the streaming rate
        // matches the disk (~100MB/s); the boundary's sync_names only pays
        // the tail. The fsync is for overlap, not durability.
        let mut synced = Vec::new();
        for (task, ok) in &results {
            if *ok && !synced.contains(&task.storage_name) {
                synced.push(task.storage_name.clone());
            }
        }
        for name in synced {
            let _ = self.upper.sync_one(&name);
        }
        true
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

    fn lookup_in(view: &ViewContext, path: &LogicalPath) -> Option<ManifestEntry> {
        if let Some(ticket) = &view.ticket {
            let overlay = ticket.overlay.read();
            if Self::hidden_by_deleted_ancestor(&overlay, path) {
                return None;
            }
            if let Some(entry) = overlay.get(path) {
                return match entry {
                    OverlayEntry::Deleted => None,
                    OverlayEntry::Directory {
                        mode,
                        atime_ns,
                        mtime_ns,
                    } => Some(ManifestEntry {
                        path: path.clone(),
                        kind: EntryKind::Directory,
                        mode: *mode,
                        size: 0,
                        atime_ns: *atime_ns,
                        mtime_ns: *mtime_ns,
                        object_id: None,
                        content_digest: None,
                    }),
                    OverlayEntry::File {
                        mode,
                        atime_ns,
                        mtime_ns,
                        size,
                        ..
                    } => {
                        let (staged_mode, staged_atime, staged_mtime, staged_size) =
                            TicketRuntime::staged_file_meta(&view.ticket, path, *mode, *atime_ns, *mtime_ns, *size);
                        Some(ManifestEntry {
                            path: path.clone(),
                            kind: EntryKind::File,
                            mode: staged_mode,
                            size: staged_size,
                            atime_ns: staged_atime,
                            mtime_ns: staged_mtime,
                            object_id: None,
                            content_digest: None,
                        })
                    }
                };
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
            let handles = ticket.handles.lock();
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
        let mut handles = ticket.handles.lock();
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
        let guard = self.read_handle_guard(view_id, handle, path)?;
        let mut out = Vec::new();
        guard.with_slice(offset, size, |slice| out.extend_from_slice(slice));
        Ok(out)
    }

    /// Zero-copy read guard for the FUSE hot path: the reply borrows a slice
    /// either from the immutable cached object or from the live handle buffer
    /// under its lock, avoiding the intermediate `Vec` copy.
    pub fn read_handle_guard(
        &self,
        view_id: ViewId,
        handle: u64,
        path: &LogicalPath,
    ) -> Result<FileReadGuard> {
        if handle == 0 {
            let view = self.context(view_id)?;
            let entry =
                Self::lookup_in(&view, path).ok_or_else(|| CensorFsError::not_found("path", path))?;
            if entry.kind != EntryKind::File {
                return Err(CensorFsError::bad_request("path is not a regular file"));
            }
            return Ok(FileReadGuard::Shared(
                self.store
                    .read_object_shared(entry.object_id.unwrap(), entry.content_digest.unwrap())?,
            ));
        }
        let view = self.context(view_id)?;
        let ticket = view
            .ticket
            .ok_or_else(|| CensorFsError::not_found("file handle", handle))?;
        let data = {
            let handles = ticket.handles.lock();
            handles
                .get(&handle)
                .filter(|value| value.view_id == view_id)
                .map(|value| Arc::clone(&value.data))
                .ok_or_else(|| CensorFsError::not_found("file handle", handle))?
        };
        self.ensure_loaded(view_id, path)?;
        Ok(FileReadGuard::Live(data))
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
        let path = {
            let handles = ticket.handles.lock();
            handles
                .get(&handle)
                .filter(|value| value.view_id == view_id)
                .map(|value| value.path.clone())
                .ok_or_else(|| CensorFsError::not_found("file handle", handle))?
        };
        // A lazily-opened handle must observe the file's previous content
        // before a write can extend or patch it; fill the shared buffer
        // before taking the mutation/path locks (no lock re-entrance).
        self.ensure_loaded(view_id, &path)?;
        let _mutation = ticket.mutation()?;
        let _paths = ticket.path_locks.lock(vec![path.clone()]);
        // Grab only the handle metadata under the global handles lock; the
        // buffer write and the overlay/pending lookups below run without it
        // so concurrent writes to other files do not serialize here.
        let (buffer, file_path, linked, writable) = {
            let handles = ticket.handles.lock();
            let file = handles
                .get(&handle)
                .filter(|value| value.view_id == view_id)
                .ok_or_else(|| CensorFsError::not_found("file handle", handle))?;
            (
                Arc::clone(&file.data),
                file.path.clone(),
                file.linked,
                file.writable,
            )
        };
        if !writable {
            return Err(CensorFsError::new(
                ErrorCode::AccessDenied,
                "file handle is read-only",
            ));
        }
        let start = usize::try_from(offset)
            .map_err(|_| CensorFsError::bad_request("write offset is too large"))?;
        let end = start
            .checked_add(data.len())
            .ok_or_else(|| CensorFsError::bad_request("write range overflows"))?;
        {
            let mut contents = buffer.write();
            if contents.len() < end {
                contents.resize(end, 0);
            }
            contents[start..end].copy_from_slice(data);
        }
        let (mode, atime_ns) = Self::lookup_in(&view, &file_path)
            .map(|entry| (entry.mode, entry.atime_ns))
            .unwrap_or((0o644, now_ns()));
        if linked {
            // Write-back: stage in memory; the object is materialized at a
            // read-back, fsync, or the freeze boundary (`sync_private_state`).
            // `start` marks the dirty lower bound so the background flusher
            // can keep streaming the untouched prefix.
            ticket.stage_pending(path, buffer, mode, atime_ns, start)?;
        }
        Ok(data.len() as u32)
    }

    pub fn truncate_handle(&self, view_id: ViewId, handle: u64, size: u64) -> Result<()> {
        let view = self.context(view_id)?;
        let ticket = view
            .ticket
            .as_ref()
            .ok_or_else(|| CensorFsError::new(ErrorCode::ReadOnly, "view is read-only"))?;
        let path = {
            let handles = ticket.handles.lock();
            handles
                .get(&handle)
                .filter(|value| value.view_id == view_id)
                .map(|value| value.path.clone())
                .ok_or_else(|| CensorFsError::not_found("file handle", handle))?
        };
        let size = usize::try_from(size)
            .map_err(|_| CensorFsError::bad_request("file size exceeds address space"))?;
        // Shrinking/growing must observe previous content for lazily-opened
        // handles; fill the shared buffer before the mutation/path locks.
        self.ensure_loaded(view_id, &path)?;
        let _mutation = ticket.mutation()?;
        let _paths = ticket.path_locks.lock(vec![path.clone()]);
        // Same critical-section discipline as `write_handle`: only fetch the
        // handle metadata under the global lock.
        let (buffer, file_path, linked, writable) = {
            let handles = ticket.handles.lock();
            let file = handles
                .get(&handle)
                .filter(|value| value.view_id == view_id)
                .ok_or_else(|| CensorFsError::not_found("file handle", handle))?;
            (
                Arc::clone(&file.data),
                file.path.clone(),
                file.linked,
                file.writable,
            )
        };
        if !writable {
            return Err(CensorFsError::new(
                ErrorCode::AccessDenied,
                "file handle is read-only",
            ));
        }
        buffer.write().resize(size, 0);
        let (mode, atime_ns) = Self::lookup_in(&view, &file_path)
            .map(|entry| (entry.mode, entry.atime_ns))
            .unwrap_or((0o644, now_ns()));
        if linked {
            // Truncate invalidates the whole logical layout relative to any
            // streamed prefix: fall back to a full synchronous rewrite.
            ticket.stage_pending(path, buffer, mode, atime_ns, 0)?;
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
        let view = self.context(view_id)?;
        if !view.handle.can_write {
            return Err(CensorFsError::new(ErrorCode::ReadOnly, "view is read-only"));
        }
        let ticket = view.ticket.as_ref().unwrap();
        let _mutation = ticket.mutation()?;
        let _paths = ticket.path_locks.lock(vec![path.clone()]);
        Self::require_parent(&view, &path)?;
        if exclusive && Self::lookup_in(&view, &path).is_some() {
            return Err(CensorFsError::new(
                ErrorCode::AlreadyExistsDifferent,
                "path already exists",
            ));
        }
        if matches!(Self::lookup_in(&view, &path), Some(e) if e.kind == EntryKind::Directory) {
            return Err(CensorFsError::bad_request(
                "cannot replace a directory with a file",
            ));
        }
        let atime_ns = Self::lookup_in(&view, &path)
            .map(|entry| entry.atime_ns)
            .unwrap_or_else(now_ns);
        // Deferred creation: reserve the object name, make the file visible
        // via the overlay, and stage the content in memory. The upper object
        // and the journal Upsert appear together at the next materialization
        // point (read-back / fsync / freeze) — same durability rule as
        // write-back data. create therefore costs only memory operations.
        let storage_name = ticket.upper.reserve_name();
        let size = data.len() as u64;
        let entry = OverlayEntry::File {
            storage_name: storage_name.clone(),
            mode: mode & 0o777,
            atime_ns,
            mtime_ns: now_ns(),
            size,
        };
        ticket.overlay.write().insert(path.clone(), entry);
        ticket.bump_directory_version();
        let buffer = Arc::new(RwLock::new(data.to_vec()));
        ticket.update_linked_buffers(&path, data);
        ticket.stage_create(path, buffer, mode & 0o777, atime_ns, storage_name)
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
        let _paths = ticket.path_locks.lock(vec![path.clone()]);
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
        let _paths = ticket.path_locks.lock(vec![path.clone()]);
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
        let _paths = ticket.path_locks.lock(vec![path.clone()]);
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
        let _paths = ticket.path_locks.lock(vec![source.clone(), target.clone()]);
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
        let _paths = ticket.path_locks.lock(vec![source.clone(), target.clone()]);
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
        let _paths = ticket.path_locks.lock(vec![path.clone()]);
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
        let view = self.context(view_id)?;
        if !view.handle.can_write {
            return Err(CensorFsError::new(ErrorCode::ReadOnly, "view is read-only"));
        }
        let ticket = view.ticket.as_ref().unwrap();
        let _mutation = ticket.mutation()?;
        let _paths = ticket.path_locks.lock(vec![path.clone()]);
        let entry =
            Self::lookup_in(&view, &path).ok_or_else(|| CensorFsError::not_found("path", &path))?;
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
        ticket.append_delta(DeltaOp::Metadata, path, None, Some(updated))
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
