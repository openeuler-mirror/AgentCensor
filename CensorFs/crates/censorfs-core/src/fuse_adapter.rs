//! Linux FUSE adapter. The stateful filesystem rules live in `ViewEngine`; this module only
//! translates kernel requests and deliberately opts writable ticket views out of page caching.

use crate::error::{ErrorCode, CensorFsError};
use crate::ids::ViewId;
use crate::model::{EntryKind, LogicalPath, ManifestEntry};
use crate::viewfs::ViewEngine;
use fuser::{
    FileAttr, FileType, Filesystem, KernelConfig, ReplyAttr, ReplyCreate, ReplyData,
    ReplyDirectory, ReplyEmpty, ReplyEntry, ReplyOpen, ReplyWrite, Request, TimeOrNow,
};
use parking_lot::{Mutex, RwLock};
use std::collections::HashMap;
use std::ffi::OsStr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const ROOT_INO: u64 = 1;
const READ_TTL: Duration = Duration::from_secs(60);
/// Optional attr/entry TTL for writable views (`CENSORFS_ATTR_TTL_MS`,
/// default 0 = strict zero-TTL). Safe because a ticket view is single-mount,
/// single-writer: within-view self-visibility is preserved by the kernel's
/// own dentry/inode cache on its operations, and nothing is published before
/// the freeze boundary, so cross-view visibility semantics are unchanged.
fn writable_attr_ttl() -> Duration {
    let millis = std::env::var("CENSORFS_ATTR_TTL_MS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(0);
    Duration::from_millis(millis)
}

#[derive(Debug)]
pub struct FuseViewAdapter {
    engine: Arc<ViewEngine>,
    view_id: ViewId,
    writable: bool,
    inode_to_path: RwLock<HashMap<u64, LogicalPath>>,
    path_to_inode: RwLock<HashMap<LogicalPath, u64>>,
    directories: Mutex<HashMap<u64, Arc<Vec<(u64, FileType, String)>>>>,
    next_directory: AtomicU64,
    /// readdir snapshot cache keyed by inode, storing the engine's
    /// directory_version at build time; entries are rebuilt when the version
    /// moves so listings never go stale after create/unlink/rename.
    snapshot_cache: Mutex<HashMap<u64, (u64, Arc<Vec<(u64, FileType, String)>>)>>,
    /// Last attr handed to the kernel, keyed by inode. Only consulted for the
    /// close-time SETATTR of an already-unlinked inode, where the name no
    /// longer resolves but the reply still has to carry a valid attr.
    inode_attrs: RwLock<HashMap<u64, FileAttr>>,
    /// View owner, fixed for the lifetime of the mount: `attr` is on the
    /// lookup/getattr hot path and must not re-lock the engine view registry.
    owner_uid: u32,
    owner_gid: u32,
}

impl FuseViewAdapter {
    pub fn new(engine: Arc<ViewEngine>, view_id: ViewId) -> crate::Result<Self> {
        let view = engine.view(view_id)?;
        let writable = view.can_write;
        let root = LogicalPath::root();
        Ok(Self {
            engine,
            view_id,
            writable,
            inode_to_path: RwLock::new(HashMap::from([(ROOT_INO, root.clone())])),
            path_to_inode: RwLock::new(HashMap::from([(root, ROOT_INO)])),
            directories: Mutex::new(HashMap::new()),
            next_directory: AtomicU64::new(1),
            snapshot_cache: Mutex::new(HashMap::new()),
            inode_attrs: RwLock::new(HashMap::new()),
            owner_uid: view.owner_uid,
            owner_gid: view.owner_gid,
        })
    }

    fn ttl(&self) -> Duration {
        if self.writable {
            writable_attr_ttl()
        } else {
            READ_TTL
        }
    }

    fn inode(&self, path: &LogicalPath) -> u64 {
        if let Some(value) = self.path_to_inode.read().get(path) {
            return *value;
        }
        let mut digest = blake3::Hasher::new();
        digest.update(self.view_id.0.as_bytes());
        digest.update(path.as_bytes());
        let mut inode = u64::from_le_bytes(digest.finalize().as_bytes()[..8].try_into().unwrap());
        inode = inode.max(2);
        let mut by_inode = self.inode_to_path.write();
        while by_inode
            .get(&inode)
            .is_some_and(|existing| existing != path)
        {
            inode = inode.wrapping_add(1).max(2);
        }
        by_inode.insert(inode, path.clone());
        self.path_to_inode.write().insert(path.clone(), inode);
        inode
    }

    fn path(&self, inode: u64) -> crate::Result<LogicalPath> {
        self.inode_to_path
            .read()
            .get(&inode)
            .cloned()
            .ok_or_else(|| CensorFsError::new(ErrorCode::NotFound, "unknown inode"))
    }

    fn child(&self, parent: u64, name: &OsStr) -> crate::Result<LogicalPath> {
        use std::os::unix::ffi::OsStrExt;
        let parent = self.path(parent)?;
        let bytes = if parent.is_root() {
            name.as_bytes().to_vec()
        } else {
            let mut bytes = parent.as_bytes().to_vec();
            bytes.push(b'/');
            bytes.extend_from_slice(name.as_bytes());
            bytes
        };
        LogicalPath::new(bytes)
    }

    /// True when this inode maps to a path the engine already unlinked: the
    /// name no longer resolves, but an open handle may still exist.
    fn is_unlinked_inode(&self, ino: u64) -> bool {
        match self.path(ino) {
            Ok(path) => self.engine.is_deleted(self.view_id, &path),
            Err(_) => false,
        }
    }

    fn attr(&self, entry: &ManifestEntry) -> FileAttr {
        let kind = match entry.kind {
            EntryKind::File => FileType::RegularFile,
            EntryKind::Directory => FileType::Directory,
        };
        let atime = UNIX_EPOCH + Duration::from_nanos(entry.atime_ns);
        let mtime = UNIX_EPOCH + Duration::from_nanos(entry.mtime_ns);
        let attr = FileAttr {
            ino: self.inode(&entry.path),
            size: entry.size,
            blocks: entry.size.div_ceil(512),
            atime,
            mtime,
            ctime: mtime,
            crtime: UNIX_EPOCH,
            kind,
            perm: (entry.mode & 0o777) as u16,
            nlink: if entry.kind == EntryKind::Directory {
                2
            } else {
                1
            },
            uid: self.owner_uid,
            gid: self.owner_gid,
            rdev: 0,
            blksize: 4096,
            flags: 0,
        };
        if self.writable {
            self.inode_attrs.write().insert(attr.ino, attr);
        }
        attr
    }

    /// Version-checked readdir snapshot. For ticket views the engine's
    /// directory_version invalidates on any name mutation; manifest-only
    /// views are immutable and cache forever.
    fn cached_snapshot(
        &self,
        inode: u64,
    ) -> crate::Result<Arc<Vec<(u64, FileType, String)>>> {
        let version = self.engine.directory_version(self.view_id);
        if let Some((cached_version, snapshot)) = self.snapshot_cache.lock().get(&inode) {
            if *cached_version == version {
                return Ok(Arc::clone(snapshot));
            }
        }
        let snapshot = Arc::new(self.directory_snapshot(inode)?);
        self.snapshot_cache
            .lock()
            .insert(inode, (version, Arc::clone(&snapshot)));
        Ok(snapshot)
    }

    fn directory_snapshot(&self, inode: u64) -> crate::Result<Vec<(u64, FileType, String)>> {
        let path = self.path(inode)?;
        let entries = self.engine.readdir(self.view_id, &path)?;
        let mut rows = Vec::with_capacity(entries.len() + 2);
        rows.push((inode, FileType::Directory, ".".to_owned()));
        let parent = path
            .parent()
            .map(|value| self.inode(&value))
            .unwrap_or(inode);
        rows.push((parent, FileType::Directory, "..".to_owned()));
        rows.extend(entries.into_iter().map(|entry| {
            let kind = if entry.kind == EntryKind::Directory {
                FileType::Directory
            } else {
                FileType::RegularFile
            };
            (
                self.inode(&entry.path),
                kind,
                String::from_utf8_lossy(entry.path.file_name()).into_owned(),
            )
        }));
        Ok(rows)
    }
}

/// Number of concurrent FUSE dispatch loops, overridable via
/// `CENSORFS_FUSE_THREADS` (default: min(4, available parallelism)).
fn worker_threads() -> usize {
    std::env::var("CENSORFS_FUSE_THREADS")
        .ok()
        .and_then(|value| value.parse().ok())
        .filter(|threads| *threads > 0)
        .unwrap_or_else(|| {
            std::thread::available_parallelism()
                .map(|value| value.get().min(4))
                .unwrap_or(4)
        })
}

/// Kernel write-back cache mode (`CENSORFS_FUSE_WRITEBACK=1`, default off).
/// Buffered writes/reads then live in the kernel page cache — the same
/// caching tier native ext4 enjoys — instead of per-request DIRECT_IO
/// round-trips. Durability is unchanged: the freeze boundary remains the
/// persistence point, but callers MUST issue `syncfs` (or fsync every open
/// file) on the mount before freeze, otherwise dirty kernel pages have not
/// reached the daemon yet. Crash semantics match the strict mode: data not
/// frozen at crash time is lost, which is identical to losing the in-daemon
/// pending table.
///
/// In write-through mode (default) opens still keep the kernel cache
/// (`FOPEN_KEEP_CACHE`): every write is delivered synchronously to the
/// daemon (no syncfs requirement, the background flusher sees bytes
/// immediately) while reads and freshly written pages stay cached, so the
/// read side keeps the page-cache tier. Within a view every mutation flows
/// through those same kernel pages, so cached data never diverges from the
/// daemon's pending buffer; the exposure equals the write-back mode that
/// shipped earlier.
fn writeback_cache() -> bool {
    std::env::var("CENSORFS_FUSE_WRITEBACK")
        .ok()
        .is_some_and(|value| value == "1" || value.eq_ignore_ascii_case("true"))
}

/// FUSE max_write in KiB (`CENSORFS_MAX_WRITE_KIB`); unset keeps the fuser
/// default. Larger values amortize the per-request round-trip for big IO.
fn max_write_bytes() -> Option<usize> {
    std::env::var("CENSORFS_MAX_WRITE_KIB")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .map(|kib| kib.saturating_mul(1024))
        .filter(|bytes| *bytes > 0)
}

/// Whether the daemon should ask for FUSE-over-io_uring
/// (`CENSORFS_FUSE_URING`; off unless set, `1` enables).
///
/// Off by default because the K2 matrix still shows a 4KiB random-read
/// regression at eight threads. Asking is safe even when the kernel does not
/// offer the capability: the request then fails and the session keeps using
/// `/dev/fuse`.
fn fuse_uring_enabled() -> bool {
    std::env::var("CENSORFS_FUSE_URING")
        .map(|value| value.trim() != "0")
        .unwrap_or(false)
}

/// Path of the module parameter that gates FUSE-over-io_uring (root-only write).
const FUSE_ENABLE_URING: &str = "/sys/module/fuse/parameters/enable_uring";

/// `enable_uring` is a global module parameter that only root can flip, so the
/// daemon never writes it; it just tells the operator why rings stay idle.
fn report_uring_state() {
    if !fuse_uring_enabled() {
        return;
    }
    let Ok(state) = std::fs::read_to_string(FUSE_ENABLE_URING) else {
        // No such parameter: this kernel has no FUSE io_uring at all.
        return;
    };
    let state = state.trim();
    if state != "Y" && state != "1" {
        eprintln!(
            "censorfs: FUSE over io_uring is disabled by the kernel \
             (enable_uring={state}); as root run \
             `echo 1 > {FUSE_ENABLE_URING}` to enable it"
        );
    }
}

pub fn spawn_session(
    engine: Arc<ViewEngine>,
    view_id: ViewId,
    descriptor: std::os::fd::OwnedFd,
) -> crate::Result<()> {
    report_uring_state();
    let threads = worker_threads();
    let adapter = FuseViewAdapter::new(engine, view_id)?;
    fuser::Session::from_fd(adapter, descriptor, fuser::SessionACL::All)
        .spawn_workers(threads)
        .map_err(Into::into)
        .map(|_background| {
            let _ = threads; // logged at mounter level if needed
        })
}

/// Placeholder attribute for a negative lookup reply (`nodeid = 0`).
fn negative_attr() -> FileAttr {
    FileAttr {
        ino: 0,
        size: 0,
        blocks: 0,
        atime: UNIX_EPOCH,
        mtime: UNIX_EPOCH,
        ctime: UNIX_EPOCH,
        crtime: UNIX_EPOCH,
        kind: FileType::RegularFile,
        perm: 0,
        nlink: 0,
        uid: 0,
        gid: 0,
        rdev: 0,
        flags: 0,
        blksize: 0,
    }
}

fn time_to_ns(value: TimeOrNow) -> u64 {
    let time = match value {
        TimeOrNow::SpecificTime(value) => value,
        TimeOrNow::Now => SystemTime::now(),
    };
    time.duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos()
        .min(u64::MAX as u128) as u64
}

fn errno(error: &CensorFsError) -> i32 {
    match error.code {
        ErrorCode::BadRequest => libc::EINVAL,
        ErrorCode::NotFound => libc::ENOENT,
        ErrorCode::AccessDenied => libc::EACCES,
        ErrorCode::ReadOnly => libc::EROFS,
        ErrorCode::AlreadyExistsDifferent => libc::EEXIST,
        ErrorCode::BusyOpenWriters => libc::EBUSY,
        ErrorCode::StateChanged | ErrorCode::HeadChanged => libc::EBUSY,
        ErrorCode::DirectoryNotEmpty => libc::ENOTEMPTY,
        ErrorCode::Unsupported => libc::EOPNOTSUPP,
        ErrorCode::NoSpace => libc::ENOSPC,
        _ => libc::EIO,
    }
}

impl Filesystem for FuseViewAdapter {
    fn init(
        &self,
        _request: &Request<'_>,
        config: &mut KernelConfig,
    ) -> std::result::Result<(), libc::c_int> {
        // More in-flight background requests: the kernel counts every async
        // READ/WRITE (including writeback-cache flush pages) against this
        // budget and throttles writers once it is exhausted. The default 16
        // and even 64 cap writeback throughput; 1024 keeps the writeback
        // pipeline full under the multi-thread dispatch loop.
        let _ = config.set_max_background(1024);
        let _ = config.set_congestion_threshold(768);
        if let Some(bytes) = max_write_bytes() {
            let _ = config.set_max_write(bytes as u32);
        }
        if writeback_cache() && self.writable {
            // Kernel write-back page cache for buffered IO (see
            // `writeback_cache` for the freeze/syncfs constraint).
            let _ = config.add_capabilities(fuser::consts::FUSE_WRITEBACK_CACHE as u64);
        }
        if fuse_uring_enabled()
            && config
                .add_capabilities(fuser::consts::FUSE_OVER_IO_URING)
                .is_ok()
        {
            // Every ring entry must be able to hold the largest request the
            // kernel may send (`max_write` and `max_pages * PAGE_SIZE`), so both
            // are capped to the entry payload when the ring transport is used.
            let payload = fuser::io_uring_payload_size() as u32;
            if payload > 0 {
                let requested = max_write_bytes()
                    .map(|bytes| bytes as u32)
                    .unwrap_or(u32::MAX);
                let _ = config.set_max_write(requested.min(payload));
                let _ = config.set_max_readahead(payload);
            }
        }
        Ok(())
    }

    fn lookup(&self, _request: &Request<'_>, parent: u64, name: &OsStr, reply: ReplyEntry) {
        let result = self
            .child(parent, name)
            .and_then(|path| self.engine.lookup(self.view_id, &path));
        match result {
            Ok(entry) => reply.entry(&self.ttl(), &self.attr(&entry), 0),
            // Negative caching: `nodeid = 0` teaches the kernel that the name
            // does not exist for the entry TTL, so an O_CREAT/create loop
            // skips the separate LOOKUP request before every CREATE. The
            // kernel drops the negative dentry as soon as our CREATE reply
            // instantiates the name.
            Err(error) if error.code == ErrorCode::NotFound => {
                reply.entry(&self.ttl(), &negative_attr(), 0)
            }
            Err(error) => reply.error(errno(&error)),
        }
    }

    fn getattr(&self, _request: &Request<'_>, ino: u64, _fh: Option<u64>, reply: ReplyAttr) {
        let result = self
            .path(ino)
            .and_then(|path| self.engine.lookup(self.view_id, &path));
        match result {
            Ok(entry) => reply.attr(&self.ttl(), &self.attr(&entry)),
            Err(error) => reply.error(errno(&error)),
        }
    }

    fn open(&self, _request: &Request<'_>, ino: u64, flags: i32, reply: ReplyOpen) {
        let wants_write = flags & (libc::O_WRONLY | libc::O_RDWR) != 0;
        if wants_write && !self.writable {
            return reply.error(libc::EROFS);
        }
        let path = match self.path(ino) {
            Ok(value) => value,
            Err(error) => return reply.error(errno(&error)),
        };
        let handle = match self.engine.open_file(self.view_id, &path, wants_write) {
            Ok(value) => value,
            Err(error) => return reply.error(errno(&error)),
        };
        let open_flags = fuser::consts::FOPEN_KEEP_CACHE;
        reply.opened(handle, open_flags);
    }

    fn read(
        &self,
        _request: &Request<'_>,
        ino: u64,
        _fh: u64,
        offset: i64,
        size: u32,
        _flags: i32,
        _lock_owner: Option<u64>,
        reply: ReplyData,
    ) {
        if offset < 0 {
            return reply.error(libc::EINVAL);
        }
        // A file handle carries everything the engine needs; the inode
        // mapping is only consulted when the kernel sends no handle.
        let result = if _fh != 0 {
            self.engine.read_handle_guard(self.view_id, _fh)
        } else {
            self.path(ino)
                .and_then(|path| self.engine.read_path_guard(self.view_id, &path))
        };
        match result {
            Ok(guard) => guard.with_slice(offset as u64, size, |slice| reply.data(slice)),
            Err(error) => reply.error(errno(&error)),
        }
    }

    fn write(
        &self,
        _request: &Request<'_>,
        _ino: u64,
        fh: u64,
        offset: i64,
        data: &[u8],
        _write_flags: u32,
        _flags: i32,
        _lock_owner: Option<u64>,
        reply: ReplyWrite,
    ) {
        if offset < 0 {
            return reply.error(libc::EINVAL);
        }
        match self
            .engine
            .write_handle(self.view_id, fh, offset as u64, data)
        {
            Ok(size) => reply.written(size),
            Err(error) => reply.error(errno(&error)),
        }
    }

    fn release(
        &self,
        _request: &Request<'_>,
        _ino: u64,
        fh: u64,
        _flags: i32,
        _lock_owner: Option<u64>,
        _flush: bool,
        reply: ReplyEmpty,
    ) {
        match self.engine.release_file(self.view_id, fh) {
            Ok(()) => reply.ok(),
            Err(error) => reply.error(errno(&error)),
        }
    }

    fn readdir(
        &self,
        _request: &Request<'_>,
        ino: u64,
        _fh: u64,
        offset: i64,
        mut reply: ReplyDirectory,
    ) {
        let result = if _fh == 0 {
            self.cached_snapshot(ino)
        } else {
            self.directories
                .lock()
                .get(&_fh)
                .cloned()
                .ok_or_else(|| CensorFsError::not_found("directory handle", _fh))
        };
        match result {
            Ok(rows) => {
                for (index, (inode, kind, name)) in
                    rows.iter().enumerate().skip(offset.max(0) as usize)
                {
                    if reply.add(*inode, (index + 1) as i64, *kind, name.as_str()) {
                        break;
                    }
                }
                reply.ok();
            }
            Err(error) => reply.error(errno(&error)),
        }
    }

    fn opendir(&self, _request: &Request<'_>, ino: u64, _flags: i32, reply: ReplyOpen) {
        match self.cached_snapshot(ino) {
            Ok(snapshot) => {
                let handle = self.next_directory.fetch_add(1, Ordering::SeqCst);
                self.directories.lock().insert(handle, Arc::clone(&snapshot));
                reply.opened(handle, 0);
            }
            Err(error) => reply.error(errno(&error)),
        }
    }

    fn releasedir(
        &self,
        _request: &Request<'_>,
        _ino: u64,
        fh: u64,
        _flags: i32,
        reply: ReplyEmpty,
    ) {
        if self.directories.lock().remove(&fh).is_some() {
            reply.ok();
        } else {
            reply.error(libc::EBADF);
        }
    }

    fn mkdir(
        &self,
        _request: &Request<'_>,
        parent: u64,
        name: &OsStr,
        mode: u32,
        _umask: u32,
        reply: ReplyEntry,
    ) {
        let result = self.child(parent, name).and_then(|path| {
            self.engine.mkdir(self.view_id, path.clone(), mode)?;
            self.engine.lookup(self.view_id, &path)
        });
        match result {
            Ok(entry) => reply.entry(&self.ttl(), &self.attr(&entry), 0),
            Err(error) => reply.error(errno(&error)),
        }
    }

    fn create(
        &self,
        _request: &Request<'_>,
        parent: u64,
        name: &OsStr,
        mode: u32,
        _umask: u32,
        flags: i32,
        reply: ReplyCreate,
    ) {
        let result = self.child(parent, name).and_then(|path| {
            // Create and open in one engine pass: `create_file_entry` hands
            // back the entry it just staged and the exact buffer to attach, so
            // CREATE needs neither a follow-up lookup nor a pending-table scan.
            let writable = flags & (libc::O_WRONLY | libc::O_RDWR) != 0;
            let (entry, buffer) = self.engine.create_file_entry(
                self.view_id,
                path.clone(),
                &[],
                mode,
                true,
            )?;
            let handle = self
                .engine
                .open_staged(self.view_id, path, buffer, writable)?;
            Ok((entry, handle))
        });
        match result {
            Ok((entry, handle)) => reply.created(
                &self.ttl(),
                &self.attr(&entry),
                0,
                handle,
                fuser::consts::FOPEN_KEEP_CACHE,
            ),
            Err(error) => reply.error(errno(&error)),
        }
    }

    fn unlink(&self, _request: &Request<'_>, parent: u64, name: &OsStr, reply: ReplyEmpty) {
        let result = self
            .child(parent, name)
            .and_then(|path| self.engine.unlink(self.view_id, path));
        match result {
            Ok(()) => reply.ok(),
            Err(error) => reply.error(errno(&error)),
        }
    }

    fn rmdir(&self, _request: &Request<'_>, parent: u64, name: &OsStr, reply: ReplyEmpty) {
        let result = self
            .child(parent, name)
            .and_then(|path| self.engine.rmdir(self.view_id, path));
        match result {
            Ok(()) => reply.ok(),
            Err(error) => reply.error(errno(&error)),
        }
    }

    fn rename(
        &self,
        _request: &Request<'_>,
        parent: u64,
        name: &OsStr,
        newparent: u64,
        newname: &OsStr,
        flags: u32,
        reply: ReplyEmpty,
    ) {
        if flags != 0 {
            return reply.error(libc::EOPNOTSUPP);
        }
        let result = self.child(parent, name).and_then(|old| {
            self.child(newparent, newname)
                .and_then(|new| self.engine.rename(self.view_id, old, new))
        });
        match result {
            Ok(()) => reply.ok(),
            Err(error) => reply.error(errno(&error)),
        }
    }

    fn link(
        &self,
        _request: &Request<'_>,
        ino: u64,
        newparent: u64,
        newname: &OsStr,
        reply: ReplyEntry,
    ) {
        // Hard link: copy-up source content into a fresh object at the target
        // (CensorFS has no cross-path inode sharing), then return the target's attr.
        let result = self.path(ino).and_then(|source| {
            self.child(newparent, newname).and_then(|target| {
                self.engine.link(self.view_id, source, target.clone())?;
                self.engine.lookup(self.view_id, &target)
            })
        });
        match result {
            Ok(entry) => reply.entry(&self.ttl(), &self.attr(&entry), 0),
            Err(error) => reply.error(errno(&error)),
        }
    }

    fn fsync(
        &self,
        _request: &Request<'_>,
        ino: u64,
        _fh: u64,
        _datasync: bool,
        reply: ReplyEmpty,
    ) {
        // Scope the sync to this inode's file: fsyncing one fd must not
        // materialize/fsync every other staged write of the ticket (the
        // freeze boundary remains the whole-ticket durability point).
        let result = self.path(ino).and_then(|path| self.engine.fsync(self.view_id, &path));
        match result {
            Ok(()) => reply.ok(),
            Err(error) => reply.error(errno(&error)),
        }
    }

    /// close() in writeback-cache mode would send FLUSH per open description,
    /// but this filesystem has nothing to flush: writeback lands asynchronously
    /// in the ticket's pending buffers and durability is enforced at the
    /// freeze/fsync boundary. Answering ENOSYS (once) is the documented way to
    /// tell the kernel not to send FLUSH at all, which removes a round trip
    /// from every close; the kernel turns this reply into a success.
    fn flush(
        &self,
        _request: &Request<'_>,
        _ino: u64,
        _fh: u64,
        _lock_owner: u64,
        reply: ReplyEmpty,
    ) {
        reply.error(libc::ENOSYS);
    }

    fn setattr(
        &self,
        _request: &Request<'_>,
        ino: u64,
        mode: Option<u32>,
        uid: Option<u32>,
        gid: Option<u32>,
        size: Option<u64>,
        atime: Option<TimeOrNow>,
        mtime: Option<TimeOrNow>,
        _ctime: Option<SystemTime>,
        fh: Option<u64>,
        _crtime: Option<SystemTime>,
        _chgtime: Option<SystemTime>,
        _bkuptime: Option<SystemTime>,
        _flags: Option<u32>,
        reply: ReplyAttr,
    ) {
        // Fast path for the writeback close-time timestamp update of an inode
        // that was unlinked between writeback and close: POSIX lets an open fd
        // touch an unlinked file, so answering from the cached attr keeps
        // close() from failing with ENOENT without resolving the dead name.
        if size.is_none()
            && mode.is_none()
            && uid.is_none()
            && gid.is_none()
            && (atime.is_some() || mtime.is_some())
            && self.is_unlinked_inode(ino)
        {
            if let Some(mut attr) = self.inode_attrs.read().get(&ino).copied() {
                if let Some(value) = atime.map(time_to_ns) {
                    attr.atime = UNIX_EPOCH + Duration::from_nanos(value);
                }
                if let Some(value) = mtime.map(time_to_ns) {
                    attr.mtime = UNIX_EPOCH + Duration::from_nanos(value);
                    attr.ctime = attr.mtime;
                }
                return reply.attr(&self.ttl(), &attr);
            }
        }
        let result = self.path(ino).and_then(|path| {
            if uid.is_some() || gid.is_some() {
                return Err(CensorFsError::new(
                    ErrorCode::Unsupported,
                    "chown is not supported",
                ));
            }
            if let Some(size) = size {
                if let Some(handle) = fh.filter(|handle| *handle != 0) {
                    self.engine.truncate_handle(self.view_id, handle, size)?;
                } else {
                    self.engine.truncate(self.view_id, path.clone(), size)?;
                }
            }
            if let Some(mode) = mode {
                self.engine.chmod(self.view_id, path.clone(), mode)?;
            }
            if atime.is_some() || mtime.is_some() {
                // One engine pass: the update returns the resulting entry, so
                // the reply needs no trailing lookup.
                self.engine.utimens_partial(
                    self.view_id,
                    path.clone(),
                    atime.map(time_to_ns),
                    mtime.map(time_to_ns),
                )
            } else {
                self.engine.lookup(self.view_id, &path)
            }
        });
        match result {
            Ok(entry) => reply.attr(&self.ttl(), &self.attr(&entry)),
            Err(error) => reply.error(errno(&error)),
        }
    }
}
