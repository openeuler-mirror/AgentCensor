//! FUSE over io_uring (protocol 7.42) transport.
//!
//! The kernel only creates the ring queues when the daemon negotiates
//! `FUSE_OVER_IO_URING` during INIT *and* `/sys/module/fuse/parameters/enable_uring`
//! is set. When either side is unavailable the pool simply never starts and the
//! legacy `/dev/fuse` dispatch loops keep serving every request.

mod queue;
mod reply;
mod sys;

pub(crate) use reply::UringReplySender;

use std::fmt;
use std::io;
use std::os::unix::io::RawFd;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::thread::{self, JoinHandle};

use log::warn;

use crate::session::Session;
use crate::Filesystem;

/// Bytes of payload reserved per ring entry when nothing is configured.
pub(crate) const DEFAULT_PAYLOAD_BYTES: usize = 256 * 1024;
/// In-flight entries per queue. One queue exists per CPU and the kernel routes
/// a request to the queue of the CPU that issued it, so every possible CPU
/// needs its own queue; the per-queue depth is therefore kept small.
const DEFAULT_DEPTH: u32 = 4;

/// Number of queues the kernel creates: `num_possible_cpus()`.
fn possible_cpus() -> usize {
    // SAFETY: `sysconf` has no side effects and `_SC_NPROCESSORS_CONF` is a
    // constant query.
    let conf = unsafe { libc::sysconf(libc::_SC_NPROCESSORS_CONF) };
    if conf > 0 {
        conf as usize
    } else {
        thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1)
    }
}

/// Ring geometry. Each ring costs `depth * (288 + payload)` bytes.
///
/// Overridable through `CENSORFS_URING_RINGS`, `CENSORFS_URING_DEPTH` and
/// `CENSORFS_URING_PAYLOAD_KIB`.
pub(crate) struct UringConfig {
    pub(crate) rings: usize,
    pub(crate) depth: u32,
    pub(crate) payload_bytes: usize,
}

impl UringConfig {
    pub(crate) fn from_env() -> Self {
        let rings = env_usize("CENSORFS_URING_RINGS").unwrap_or_else(possible_cpus);
        let depth = env_usize("CENSORFS_URING_DEPTH").unwrap_or(DEFAULT_DEPTH as usize);
        let payload_kib = env_usize("CENSORFS_URING_PAYLOAD_KIB").unwrap_or(DEFAULT_PAYLOAD_BYTES / 1024);
        UringConfig {
            rings: rings.clamp(1, 4096),
            depth: depth.clamp(1, 4096) as u32,
            payload_bytes: payload_kib.max(8) * 1024,
        }
    }
}

fn env_usize(name: &str) -> Option<usize> {
    std::env::var(name)
        .ok()
        .and_then(|value| value.trim().parse().ok())
}

/// Whether the daemon should try to use io_uring (`CENSORFS_FUSE_URING`).
///
/// Off unless explicitly enabled: the K2 matrix still shows a 4KiB random-read
/// regression at eight threads, so the ring transport stays opt-in until it is
/// closed.
pub(crate) fn enabled_by_env() -> bool {
    std::env::var("CENSORFS_FUSE_URING")
        .map(|value| value.trim() != "0")
        .unwrap_or(false)
}

/// Payload buffer size each ring entry reserves, from the environment.
pub(crate) fn payload_bytes_from_env() -> usize {
    UringConfig::from_env().payload_bytes
}

/// Running io_uring queues. Dropping (or shutting down) the pool stops and
/// joins every queue thread.
pub(crate) struct UringPool {
    handles: Vec<JoinHandle<()>>,
    stop: Arc<AtomicBool>,
}

impl fmt::Debug for UringPool {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UringPool")
            .field("queues", &self.handles.len())
            .finish()
    }
}

impl UringPool {
    pub(crate) fn shutdown(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        for handle in self.handles.drain(..) {
            let _ = handle.join();
        }
    }
}

impl Drop for UringPool {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Create `cfg.rings` io_uring queues serving FUSE requests.
///
/// Ring `i` registers entries for `qid == i`. The kernel routes every request
/// to the queue of the CPU that issued it and does **not** fall back to
/// `/dev/fuse` for a queue without entries, so the ring count has to cover
/// every possible CPU; a request on an uncovered CPU would wait forever.
pub(crate) fn start<FS: Filesystem + Send + Sync + 'static>(
    session: Weak<Session<FS>>,
    fuse_fd: RawFd,
    cfg: &UringConfig,
) -> io::Result<UringPool> {
    let stop = Arc::new(AtomicBool::new(false));
    let mut handles = Vec::with_capacity(cfg.rings);
    let mut last_error = None;

    for index in 0..cfg.rings {
        let qid = index as u16;
        let ring = match sys::Ring::create(cfg.depth, fuse_fd) {
            Ok(ring) => Arc::new(Mutex::new(ring)),
            Err(err) => {
                last_error = Some(err);
                break;
            }
        };
        let ring_for_thread = Arc::clone(&ring);
        let session = session.clone();
        let stop = Arc::clone(&stop);
        let depth = cfg.depth;
        let payload = cfg.payload_bytes;
        let handle = match thread::Builder::new()
            .name(format!("fuse-uring-{qid}"))
            .spawn(move || queue::run::<FS>(session, ring_for_thread, qid, depth, payload, stop))
        {
            Ok(handle) => handle,
            Err(err) => {
                last_error = Some(err);
                break;
            }
        };
        handles.push(handle);
    }

    if handles.is_empty() {
        let err = last_error.unwrap_or_else(|| io::Error::other("no io_uring queue started"));
        return Err(err);
    }
    if let Some(err) = last_error {
        warn!("FUSE io_uring: only {} of {} queues started: {}", handles.len(), cfg.rings, err);
    }

    Ok(UringPool { handles, stop })
}
