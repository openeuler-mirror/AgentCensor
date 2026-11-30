//! One io_uring queue (`qid`) and its request entries.
//!
//! A queue owns `depth` entries. Each entry is a 288 byte
//! [`fuse_uring_req_header`] followed by a payload buffer, and is handed to the
//! kernel with `FUSE_IO_URING_CMD_REGISTER`. When the kernel copies a request
//! into it, a CQE arrives; the request is rebuilt into a contiguous scratch
//! buffer and dispatched through the regular `Filesystem` traits. The reply is
//! written back into the entry and the entry is returned to the kernel with
//! `FUSE_IO_URING_CMD_COMMIT_AND_FETCH`.

use std::cell::UnsafeCell;
use std::fmt;
use std::io;
use std::io::IoSlice;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::thread::{self, ThreadId};
use std::time::Duration;

use log::{debug, error, warn};
use zerocopy::IntoBytes;

use super::sys::Ring;
use crate::channel::SessionChannel;
use crate::ll::fuse_abi as abi;
use crate::ll::fuse_abi::consts::{
    FUSE_IO_URING_CMD_COMMIT_AND_FETCH, FUSE_IO_URING_CMD_REGISTER,
};
use crate::request::Request;
use crate::session::Session;
use crate::Filesystem;

/// Upper bound for a blocking completion wait. Also bounds how long a queue
/// thread takes to notice `stop`, so shutdown costs at most this many ms.
const WAIT_TIMEOUT: Duration = Duration::from_millis(100);

const REQ_HEADER_SZ: usize = core::mem::size_of::<abi::fuse_uring_req_header>();
const IN_HEADER_SZ: usize = core::mem::size_of::<abi::fuse_in_header>();
const OUT_HEADER_SZ: usize = core::mem::size_of::<abi::fuse_out_header>();
const OP_IN_SZ: usize = abi::consts::FUSE_URING_OP_IN_OUT_SZ;
/// The kernel puts the per-op argument (the first `fuse_in_arg`) in `op_in`,
/// i.e. at offset 128 of the entry header, not in the payload buffer.
const OP_IN_OFF: usize = core::mem::offset_of!(abi::fuse_uring_req_header, op_in);
const ENT_OFF: usize = core::mem::offset_of!(abi::fuse_uring_req_header, ring_ent_in_out);
const COMMIT_ID_OFF: usize = ENT_OFF + core::mem::offset_of!(abi::fuse_uring_ent_in_out, commit_id);
const PAYLOAD_SZ_OFF: usize = ENT_OFF + core::mem::offset_of!(abi::fuse_uring_ent_in_out, payload_sz);

/// One registered ring entry.
///
/// The header and payload live in a single allocation so the two iovecs handed
/// to the kernel stay valid for the entry's whole lifetime (`Arc` keeps the
/// allocation pinned).
pub(crate) struct UringEntry {
    /// Submission index; also the CQE `user_data` that identifies this entry.
    index: u64,
    qid: u16,
    /// Queue thread. Replies are only valid from here (dispatch is synchronous).
    thread: ThreadId,
    block: UnsafeCell<Box<[u8]>>,
    payload_cap: usize,
    iov: [libc::iovec; 2],
    ring: Arc<Mutex<Ring>>,
    /// Set by the reply path so the queue knows no reply is owed.
    committed: AtomicBool,
    /// Set whenever a reply was attempted (even if it failed), so a failed
    /// reply is answered with an error instead of a silent empty success.
    replied: AtomicBool,
}

// Safety: the raw pointers in `iov` point into `block`, which is owned by this
// entry and never moved while the entry is alive.
unsafe impl Send for UringEntry {}
unsafe impl Sync for UringEntry {}

impl fmt::Debug for UringEntry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UringEntry")
            .field("index", &self.index)
            .field("qid", &self.qid)
            .finish_non_exhaustive()
    }
}

impl UringEntry {
    fn new(index: u64, qid: u16, payload_cap: usize, ring: Arc<Mutex<Ring>>) -> Arc<Self> {
        let block = vec![0u8; REQ_HEADER_SZ + payload_cap].into_boxed_slice();
        let base = block.as_ptr() as *mut u8;
        let iov = [
            libc::iovec {
                iov_base: base as *mut libc::c_void,
                iov_len: REQ_HEADER_SZ,
            },
            libc::iovec {
                // SAFETY: `base` points at `REQ_HEADER_SZ + payload_cap` bytes.
                iov_base: unsafe { base.add(REQ_HEADER_SZ) } as *mut libc::c_void,
                iov_len: payload_cap,
            },
        ];
        Arc::new(Self {
            index,
            qid,
            thread: thread::current().id(),
            block: UnsafeCell::new(block),
            payload_cap,
            iov,
            ring,
            committed: AtomicBool::new(false),
            replied: AtomicBool::new(false),
        })
    }

    fn iov_addr(&self) -> u64 {
        self.iov.as_ptr() as u64
    }

    /// Kernel-writable view of the entry. Only touched by the queue thread (and
    /// the reply, which runs synchronously on it) while the kernel is not
    /// writing; the kernel only writes between a commit and the next CQE.
    fn raw(&self) -> &mut [u8] {
        // SAFETY: see above; `UnsafeCell` opts out of the shared-reference rule.
        unsafe { &mut *self.block.get() }
    }

    /// Write the reply into the entry and hand it back to the kernel.
    pub(super) fn commit(&self, bufs: &[IoSlice<'_>]) -> io::Result<()> {
        self.replied.store(true, Ordering::Relaxed);
        if thread::current().id() != self.thread {
            return Err(io::Error::from_raw_os_error(libc::EIO));
        }
        let Some(header) = bufs.first() else {
            return Err(io::Error::from_raw_os_error(libc::EINVAL));
        };
        if header.len() != OUT_HEADER_SZ {
            return Err(io::Error::from_raw_os_error(libc::EINVAL));
        }

        let block = self.raw();
        block[..OUT_HEADER_SZ].copy_from_slice(&header[..]);
        let mut written = 0usize;
        for data in &bufs[1..] {
            let end = written + data.len();
            if end > self.payload_cap {
                return Err(io::Error::from_raw_os_error(libc::EINVAL));
            }
            block[REQ_HEADER_SZ + written..REQ_HEADER_SZ + end].copy_from_slice(&data[..]);
            written = end;
        }
        block[PAYLOAD_SZ_OFF..PAYLOAD_SZ_OFF + 4].copy_from_slice(&(written as u32).to_ne_bytes());
        let commit_id = u64::from_ne_bytes(block[COMMIT_ID_OFF..COMMIT_ID_OFF + 8].try_into().unwrap());

        let cmd = abi::fuse_uring_cmd_req {
            flags: 0,
            commit_id,
            qid: self.qid,
            padding: [0; 6],
        };
        let mut ring = self.ring.lock().expect("FUSE io_uring ring mutex poisoned");
        ring.push_cmd(
            FUSE_IO_URING_CMD_COMMIT_AND_FETCH,
            self.index,
            self.iov_addr(),
            2,
            cmd.as_bytes(),
        )?;
        // The command stays pending: the queue thread's next wait submits it
        // together with the blocking wait (one syscall per request).
        drop(ring);
        self.committed.store(true, Ordering::Relaxed);
        Ok(())
    }

    /// Commit an empty reply. `error` is a negative errno, as in the out header.
    fn commit_simple(&self, unique: u64, error: i32) {
        let header = abi::fuse_out_header {
            len: OUT_HEADER_SZ as u32,
            error,
            unique,
        };
        let iov = [IoSlice::new(header.as_bytes())];
        if let Err(err) = self.commit(&iov) {
            warn!("FUSE io_uring qid {}: failed to commit entry {}: {}", self.qid, self.index, err);
        }
    }
}

/// Entry point of a queue thread: register the entries and then serve CQEs
/// until `stop` is set or the mount goes away.
pub(super) fn run<FS: Filesystem + Send + Sync + 'static>(
    session: Weak<Session<FS>>,
    ring: Arc<Mutex<Ring>>,
    qid: u16,
    depth: u32,
    payload_cap: usize,
    stop: Arc<AtomicBool>,
) {
    let entries: Vec<Arc<UringEntry>> = (0..depth as u64)
        .map(|index| UringEntry::new(index, qid, payload_cap, Arc::clone(&ring)))
        .collect();

    {
        let mut guard = ring.lock().expect("FUSE io_uring ring mutex poisoned");
        for entry in &entries {
            let cmd = abi::fuse_uring_cmd_req {
                flags: 0,
                commit_id: 0,
                qid,
                padding: [0; 6],
            };
            if let Err(err) = guard.push_cmd(
                FUSE_IO_URING_CMD_REGISTER,
                entry.index,
                entry.iov_addr(),
                2,
                cmd.as_bytes(),
            ) {
                error!("FUSE io_uring qid {}: REGISTER submission failed: {}", qid, err);
                eprintln!("FUSE io_uring qid {qid}: REGISTER submission failed: {err}");
                return;
            }
        }
        if let Err(err) = guard.flush_submit() {
            error!("FUSE io_uring qid {}: REGISTER submit failed: {}", qid, err);
            eprintln!("FUSE io_uring qid {qid}: REGISTER submit failed: {err}");
            return;
        }
    }

    // Per-thread request scratch buffer: `[in_header][op_in][payload]`. The
    // extra 8 bytes let us align the start to 8 bytes without changing length.
    let total = REQ_HEADER_SZ.max(IN_HEADER_SZ + OP_IN_SZ + payload_cap);
    let mut scratch_buf = vec![0u8; total + 8];
    let off = (8 - scratch_buf.as_ptr() as usize % 8) % 8;
    let scratch = &mut scratch_buf[off..off + total];
    // Only reported when `CENSORFS_URING_STATS` is set: proves requests really
    // travel through the ring and not through `/dev/fuse`.
    let stats = std::env::var_os("CENSORFS_URING_STATS").is_some();
    // Busy-poll window after serving a request (`CENSORFS_URING_SPIN_US`,
    // default 100µs, 0 disables). Same role as `CENSORFS_FUSE_SPIN` on the
    // `/dev/fuse` path: chained requests then avoid a sleep/wake cycle.
    let spin = Duration::from_micros(
        std::env::var("CENSORFS_URING_SPIN_US")
            .ok()
            .and_then(|value| value.trim().parse().ok())
            .unwrap_or(100),
    );
    let mut served: u64 = 0;

    loop {
        if stop.load(Ordering::Relaxed) {
            break;
        }
        let cqe = {
            let mut guard = ring.lock().expect("FUSE io_uring ring mutex poisoned");
            match guard.wait(spin, Some(WAIT_TIMEOUT)) {
                Ok(Some(cqe)) => cqe,
                Ok(None) => continue,
                Err(err) => {
                    error!("FUSE io_uring qid {}: waiting for a completion failed: {}", qid, err);
                    eprintln!("FUSE io_uring qid {qid}: waiting for a completion failed: {err}");
                    break;
                }
            }
        };
        if cqe.res < 0 {
            let errno = -cqe.res;
            if errno == libc::ENODEV || errno == libc::ECANCELED {
                debug!("FUSE io_uring qid {}: entry cancelled ({})", qid, errno);
            } else {
                warn!("FUSE io_uring qid {}: completion failed ({})", qid, errno);
                eprintln!("FUSE io_uring qid {qid}: completion failed (errno {errno})");
            }
            break;
        }

        let index = cqe.user_data as usize;
        let Some(entry) = entries.get(index).cloned() else {
            warn!("FUSE io_uring qid {}: completion for unknown entry {}", qid, index);
            continue;
        };

        let block = entry.raw();
        let in_len = u32::from_ne_bytes(block[0..4].try_into().unwrap()) as usize;
        let unique = u64::from_ne_bytes(block[8..16].try_into().unwrap());
        let payload_sz =
            u32::from_ne_bytes(block[PAYLOAD_SZ_OFF..PAYLOAD_SZ_OFF + 4].try_into().unwrap()) as usize;

        let body = in_len.saturating_sub(IN_HEADER_SZ);
        if in_len < IN_HEADER_SZ || body < payload_sz || payload_sz > payload_cap {
            warn!(
                "FUSE io_uring qid {}: malformed request (len {}, payload {})",
                qid, in_len, payload_sz
            );
            eprintln!("FUSE io_uring qid {qid}: malformed request (len {in_len}, payload {payload_sz})");
            entry.commit_simple(unique, -libc::EIO);
            continue;
        }
        let op_arg_size = body - payload_sz;
        if op_arg_size > OP_IN_SZ {
            warn!(
                "FUSE io_uring qid {}: operation arguments too large ({})",
                qid, op_arg_size
            );
            entry.commit_simple(unique, -libc::EIO);
            continue;
        }

        scratch[..IN_HEADER_SZ].copy_from_slice(&block[..IN_HEADER_SZ]);
        scratch[IN_HEADER_SZ..IN_HEADER_SZ + op_arg_size]
            .copy_from_slice(&block[OP_IN_OFF..OP_IN_OFF + op_arg_size]);
        scratch[IN_HEADER_SZ + op_arg_size..in_len]
            .copy_from_slice(&block[REQ_HEADER_SZ..REQ_HEADER_SZ + payload_sz]);

        let Some(session) = session.upgrade() else {
            break;
        };
        entry.committed.store(false, Ordering::Relaxed);
        entry.replied.store(false, Ordering::Relaxed);
        let req = Request::new(
            SessionChannel::Uring(super::reply::UringReplySender(Arc::clone(&entry))),
            &scratch[..in_len],
        );
        match req {
            Some(req) => req.dispatch(&session),
            None => entry.commit_simple(unique, -libc::EIO),
        }
        served += 1;
        if !entry.committed.load(Ordering::Relaxed) {
            // Requests without a reply (FORGET) still have to return the entry;
            // a reply that failed is reported as an error rather than as an
            // empty successful result.
            let error = if entry.replied.load(Ordering::Relaxed) {
                -libc::EIO
            } else {
                0
            };
            entry.commit_simple(unique, error);
        }
    }

    // A commit pushed right before `stop` would otherwise never reach the
    // kernel; the entry is cancelled at teardown either way, so errors here are
    // expected and ignored.
    {
        let mut guard = ring.lock().expect("FUSE io_uring ring mutex poisoned");
        let _ = guard.flush_submit();
    }
    if stats {
        eprintln!("FUSE io_uring qid {qid}: served {served} requests");
    }
    debug!("FUSE io_uring qid {}: queue stopped", qid);
}
