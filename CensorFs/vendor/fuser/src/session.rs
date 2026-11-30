//! Filesystem session
//!
//! A session runs a filesystem implementation while it is being mounted to a specific mount
//! point. A session begins by mounting the filesystem and ends by unmounting it. While the
//! filesystem is mounted, the session loop receives, dispatches and replies to kernel requests
//! for filesystem operations under its mount point.

use libc::{EAGAIN, EINTR, ENODEV, ENOENT};
use log::{info, warn};
use nix::unistd::geteuid;
use std::sync::atomic::{AtomicBool, Ordering};
use std::fmt;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::{io, ops::DerefMut};

use crate::ll::fuse_abi as abi;
use crate::request::Request;
use crate::Filesystem;
use crate::MountOption;
use crate::{channel::Channel, mnt::Mount};
#[cfg(feature = "abi-7-11")]
use crate::{channel::ChannelSender, notify::Notifier};
use crate::channel::SessionChannel;
#[cfg(all(feature = "abi-7-42", target_os = "linux"))]
use crate::uring::{UringConfig, UringPool};

/// Starts the io_uring transport; only available on sessions created by
/// [`Session::spawn_workers`], which is where the required `Sync` bound holds.
#[cfg(all(feature = "abi-7-42", target_os = "linux"))]
struct UringStarter(Box<dyn Fn(bool, bool) + Send + Sync>);

#[cfg(all(feature = "abi-7-42", target_os = "linux"))]
impl fmt::Debug for UringStarter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("UringStarter")
    }
}

/// The max size of write requests from the kernel. The absolute minimum is 4k,
/// FUSE recommends at least 128k, max 16M. The FUSE default is 16M on macOS
/// and 128k on other systems.
pub const MAX_WRITE_SIZE: usize = 16 * 1024 * 1024;

/// Size of the buffer for reading a request from the kernel. Since the kernel may send
/// up to MAX_WRITE_SIZE bytes in a write request, we use that value plus some extra space.
const BUFFER_SIZE: usize = MAX_WRITE_SIZE + 4096;

#[derive(Default, Debug, Eq, PartialEq)]
/// How requests should be filtered based on the calling UID.
pub enum SessionACL {
    /// Allow requests from any user. Corresponds to the `allow_other` mount option.
    All,
    /// Allow requests from root. Corresponds to the `allow_root` mount option.
    RootAndOwner,
    /// Allow requests from the owning UID. This is FUSE's default mode of operation.
    #[default]
    Owner,
}

/// The session data structure
#[derive(Debug)]
pub struct Session<FS: Filesystem> {
    /// Filesystem operation implementations
    pub(crate) filesystem: FS,
    /// Communication channel to the kernel driver
    pub(crate) ch: Channel,
    /// Handle to the mount.  Dropping this unmounts.
    mount: Arc<Mutex<Option<(PathBuf, Mount)>>>,
    /// Whether to restrict access to owner, root + owner, or unrestricted
    /// Used to implement allow_root and auto_unmount
    pub(crate) allowed: SessionACL,
    /// User that launched the fuser process
    pub(crate) session_owner: u32,
    /// FUSE protocol major version
    pub(crate) proto_major: u32,
    /// FUSE protocol minor version
    pub(crate) proto_minor: u32,
    /// True if the filesystem is initialized (init operation done)
    pub(crate) initialized: AtomicBool,
    /// True if the filesystem was destroyed (destroy operation done)
    pub(crate) destroyed: AtomicBool,
    /// `(kernel offered, negotiated)` for `FUSE_OVER_IO_URING`, recorded during INIT.
    #[cfg(all(feature = "abi-7-42", target_os = "linux"))]
    pub(crate) uring_init: std::sync::OnceLock<(bool, bool)>,
    /// Starts the ring transport once the INIT reply has been sent.
    #[cfg(all(feature = "abi-7-42", target_os = "linux"))]
    uring_start: std::sync::OnceLock<UringStarter>,
    /// Guard so the ring transport is started at most once.
    #[cfg(all(feature = "abi-7-42", target_os = "linux"))]
    uring_started: AtomicBool,
    /// Running io_uring queues, if the ring transport could be enabled.
    #[cfg(all(feature = "abi-7-42", target_os = "linux"))]
    uring: Mutex<Option<UringPool>>,
}

impl<FS: Filesystem> AsFd for Session<FS> {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.ch.as_fd()
    }
}

impl<FS: Filesystem> Session<FS> {
    /// Create a new session by mounting the given filesystem to the given mountpoint
    pub fn new<P: AsRef<Path>>(
        filesystem: FS,
        mountpoint: P,
        options: &[MountOption],
    ) -> io::Result<Session<FS>> {
        let mountpoint = mountpoint.as_ref();
        info!("Mounting {}", mountpoint.display());
        // If AutoUnmount is requested, but not AllowRoot or AllowOther we enforce the ACL
        // ourself and implicitly set AllowOther because fusermount needs allow_root or allow_other
        // to handle the auto_unmount option
        let (file, mount) = if options.contains(&MountOption::AutoUnmount)
            && !(options.contains(&MountOption::AllowRoot)
                || options.contains(&MountOption::AllowOther))
        {
            warn!("Given auto_unmount without allow_root or allow_other; adding allow_other, with userspace permission handling");
            let mut modified_options = options.to_vec();
            modified_options.push(MountOption::AllowOther);
            Mount::new(mountpoint, &modified_options)?
        } else {
            Mount::new(mountpoint, options)?
        };

        let ch = Channel::new(file);
        let allowed = if options.contains(&MountOption::AllowRoot) {
            SessionACL::RootAndOwner
        } else if options.contains(&MountOption::AllowOther) {
            SessionACL::All
        } else {
            SessionACL::Owner
        };

        Ok(Session {
            filesystem,
            ch,
            mount: Arc::new(Mutex::new(Some((mountpoint.to_owned(), mount)))),
            allowed,
            session_owner: geteuid().as_raw(),
            proto_major: 0,
            proto_minor: 0,
            initialized: AtomicBool::new(false),
            destroyed: AtomicBool::new(false),
            #[cfg(all(feature = "abi-7-42", target_os = "linux"))]
            uring_init: std::sync::OnceLock::new(),
            #[cfg(all(feature = "abi-7-42", target_os = "linux"))]
            uring_start: std::sync::OnceLock::new(),
            #[cfg(all(feature = "abi-7-42", target_os = "linux"))]
            uring_started: AtomicBool::new(false),
            #[cfg(all(feature = "abi-7-42", target_os = "linux"))]
            uring: Mutex::new(None),
        })
    }

    /// Wrap an existing /dev/fuse file descriptor. This doesn't mount the
    /// filesystem anywhere; that must be done separately.
    pub fn from_fd(filesystem: FS, fd: OwnedFd, acl: SessionACL) -> Self {
        let ch = Channel::new(Arc::new(fd.into()));
        Session {
            filesystem,
            ch,
            mount: Arc::new(Mutex::new(None)),
            allowed: acl,
            session_owner: geteuid().as_raw(),
            proto_major: 0,
            proto_minor: 0,
            initialized: AtomicBool::new(false),
            destroyed: AtomicBool::new(false),
            #[cfg(all(feature = "abi-7-42", target_os = "linux"))]
            uring_init: std::sync::OnceLock::new(),
            #[cfg(all(feature = "abi-7-42", target_os = "linux"))]
            uring_start: std::sync::OnceLock::new(),
            #[cfg(all(feature = "abi-7-42", target_os = "linux"))]
            uring_started: AtomicBool::new(false),
            #[cfg(all(feature = "abi-7-42", target_os = "linux"))]
            uring: Mutex::new(None),
        }
    }

    /// Run the session loop that receives kernel requests and dispatches them to method
    /// calls into the filesystem. This read-dispatch-loop is non-concurrent to prevent
    /// having multiple buffers (which take up much memory), but the filesystem methods
    /// may run concurrent by spawning threads.
    pub fn run(&self) -> io::Result<()> {
        // Buffer for receiving requests from the kernel. Only one is allocated and
        // it is reused immediately after dispatching to conserve memory and allocations.
        let mut buffer = vec![0; BUFFER_SIZE];
        let buf = aligned_sub_buf(
            buffer.deref_mut(),
            std::mem::align_of::<abi::fuse_in_header>(),
        );
        // Spin-poll window (`CENSORFS_FUSE_SPIN`, zero-timeout poll count,
        // default 100 ≈ 50-100µs). After finishing a request the dispatch
        // thread briefly polls the connection before falling back to a
        // blocking read, so back-to-back request chains (create+flush,
        // writeback streams, readdir paging) skip the kernel wake-up latency
        // that otherwise dominates the per-round-trip cost (~100µs). When the
        // window lapses the thread blocks as before, so an idle daemon burns
        // no CPU.
        let spin_polls: u32 = std::env::var("CENSORFS_FUSE_SPIN")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(100);
        let trace_requests = std::env::var("CENSORFS_FUSE_TRACE").ok().as_deref() == Some("1");
        loop {
            if spin_polls > 0 {
                let mut poll_fd = libc::pollfd {
                    fd: self.ch.as_fd().as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                };
                let mut left = spin_polls;
                unsafe {
                    while libc::poll(&mut poll_fd, 1, 0) == 0 {
                        if left == 0 {
                            break;
                        }
                        left -= 1;
                        std::hint::spin_loop();
                    }
                }
            }
            // Read the next request from the given channel to kernel driver
            // The kernel driver makes sure that we get exactly one request per read
            match self.ch.receive(buf) {
                Ok(size) => {
                    let dispatch_start = if trace_requests { Some(std::time::Instant::now()) } else { None };
                    match Request::new(SessionChannel::Fuse(self.ch.sender()), &buf[..size]) {
                        // Dispatch request
                        Some(req) => req.dispatch(self),
                        // Quit loop on illegal request
                        None => break,
                    }
                    if let Some(start) = dispatch_start {
                        let elapsed = start.elapsed().as_secs_f64() * 1e6;
                        let opcode = u32::from_le_bytes(buf[4..8].try_into().unwrap());
                        eprintln!("fuse-dispatch opcode={} us={:.1}", opcode, elapsed);
                    }
                }
                Err(err) => match err.raw_os_error() {
                    // Operation interrupted. Accordingly to FUSE, this is safe to retry
                    Some(ENOENT) => continue,
                    // Interrupted system call, retry
                    Some(EINTR) => continue,
                    // Explicitly try again
                    Some(EAGAIN) => continue,
                    // Filesystem was unmounted, quit the loop
                    Some(ENODEV) => break,
                    // Unhandled error
                    _ => return Err(err),
                },
            }
        }
        Ok(())
    }

    /// Unmount the filesystem
    pub fn unmount(&mut self) {
        drop(std::mem::take(&mut *self.mount.lock().unwrap()));
    }

    /// Returns a thread-safe object that can be used to unmount the Filesystem
    pub fn unmount_callable(&mut self) -> SessionUnmounter {
        SessionUnmounter {
            mount: self.mount.clone(),
        }
    }

    /// Returns an object that can be used to send notifications to the kernel
    #[cfg(feature = "abi-7-11")]
    pub fn notifier(&self) -> Notifier {
        Notifier::new(self.ch.sender())
    }

    /// Start the io_uring transport after the INIT reply has been sent.
    ///
    /// Called once per request by the dispatch loop; the first call after INIT
    /// does the work, later calls return after a single atomic read.
    #[cfg(all(feature = "abi-7-42", target_os = "linux"))]
    pub(crate) fn finish_init(&self) {
        let Some(&(offered, accepted)) = self.uring_init.get() else {
            return;
        };
        if self.uring_started.swap(true, Ordering::SeqCst) {
            return;
        }
        let Some(starter) = self.uring_start.get() else {
            warn!("FUSE over io_uring unavailable: session does not use concurrent dispatch");
            return;
        };
        (starter.0)(offered, accepted);
    }
}

#[derive(Debug)]
/// A thread-safe object that can be used to unmount a Filesystem
pub struct SessionUnmounter {
    mount: Arc<Mutex<Option<(PathBuf, Mount)>>>,
}

impl SessionUnmounter {
    /// Unmount the filesystem
    pub fn unmount(&mut self) -> io::Result<()> {
        drop(std::mem::take(&mut *self.mount.lock().unwrap()));
        Ok(())
    }
}

fn aligned_sub_buf(buf: &mut [u8], alignment: usize) -> &mut [u8] {
    let off = alignment - (buf.as_ptr() as usize) % alignment;
    if off == alignment {
        buf
    } else {
        &mut buf[off..]
    }
}

impl<FS: 'static + Filesystem + Send> Session<FS> {
    /// Run the session loop in a background thread
    pub fn spawn(self) -> io::Result<BackgroundSession> {
        BackgroundSession::new(self)
    }
}

impl<FS: Filesystem + Send + Sync + 'static> Session<FS> {
    /// Run `threads` dispatch loops over the same FUSE connection. The
    /// kernel delivers one request per read from any of the duplicated
    /// readers, so requests are processed concurrently; replies are matched
    /// by unique id and safe to write from any thread.
    pub fn spawn_workers(self, threads: usize) -> io::Result<BackgroundSession> {
        BackgroundSession::new_workers(self, threads.max(1))
    }

    /// Bring up the ring transport for a negotiated `FUSE_OVER_IO_URING`.
    #[cfg(all(feature = "abi-7-42", target_os = "linux"))]
    fn start_uring(se: &Arc<Session<FS>>, offered: bool, accepted: bool) {
        // The daemon has no logger installed, so the transport decision is also
        // written to stderr: it happens once per mount and is the only signal
        // telling an operator whether requests moved to the rings.
        fn report(message: &str) {
            info!("{}", message);
            eprintln!("{}", message);
        }

        if !crate::uring::enabled_by_env() {
            report("FUSE over io_uring disabled (set CENSORFS_FUSE_URING=1 to enable); using /dev/fuse");
            return;
        }
        if !offered {
            report("FUSE over io_uring not offered by kernel (enable_uring is off); using /dev/fuse");
            return;
        }
        if !accepted {
            report("FUSE over io_uring was not negotiated; using /dev/fuse");
            return;
        }

        let cfg = UringConfig::from_env();
        match crate::uring::start(Arc::downgrade(se), se.ch.as_fd().as_raw_fd(), &cfg) {
            Ok(pool) => {
                report(&format!(
                    "FUSE over io_uring enabled: rings={} depth={} payload={}KiB",
                    cfg.rings,
                    cfg.depth,
                    cfg.payload_bytes / 1024
                ));
                *se.uring.lock().unwrap() = Some(pool);
            }
            Err(err) => report(&format!(
                "FUSE over io_uring setup failed ({}); using /dev/fuse",
                err
            )),
        }
    }
}

impl<FS: Filesystem> Drop for Session<FS> {
    fn drop(&mut self) {
        #[cfg(all(feature = "abi-7-42", target_os = "linux"))]
        if let Ok(slot) = self.uring.get_mut() {
            if let Some(mut pool) = slot.take() {
                pool.shutdown();
            }
        }

        if !self.destroyed.swap(true, Ordering::SeqCst) {
            self.filesystem.destroy();
        }

        if let Some((mountpoint, _mount)) = std::mem::take(&mut *self.mount.lock().unwrap()) {
            info!("unmounting session at {}", mountpoint.display());
        }
    }
}

/// The background session data structure
pub struct BackgroundSession {
    /// Thread guard of the background session
    pub guard: JoinHandle<io::Result<()>>,
    /// Object for creating Notifiers for client use
    #[cfg(feature = "abi-7-11")]
    sender: ChannelSender,
    /// Ensures the filesystem is unmounted when the session ends
    _mount: Option<Mount>,
}

impl BackgroundSession {
    /// Create a new background session for the given session by running its
    /// session loop in a background thread. If the returned handle is dropped,
    /// the filesystem is unmounted and the given session ends.
    pub fn new<FS: Filesystem + Send + 'static>(se: Session<FS>) -> io::Result<BackgroundSession> {
        #[cfg(feature = "abi-7-11")]
        let sender = se.ch.sender();
        // Take the fuse_session, so that we can unmount it
        let mount = std::mem::take(&mut *se.mount.lock().unwrap()).map(|(_, mount)| mount);
        let guard = thread::spawn(move || se.run());
        Ok(BackgroundSession {
            guard,
            #[cfg(feature = "abi-7-11")]
            sender,
            _mount: mount,
        })
    }
    /// Like [`BackgroundSession::new`], but runs `threads` concurrent
    /// dispatch loops over the shared FUSE connection.
    pub fn new_workers<FS: Filesystem + Send + Sync + 'static>(
        se: Session<FS>,
        threads: usize,
    ) -> io::Result<BackgroundSession> {
        #[cfg(feature = "abi-7-11")]
        let sender = se.ch.sender();
        let mount = std::mem::take(&mut *se.mount.lock().unwrap()).map(|(_, mount)| mount);
        let se = Arc::new(se);
        #[cfg(all(feature = "abi-7-42", target_os = "linux"))]
        {
            let weak = Arc::downgrade(&se);
            let starter = UringStarter(Box::new(move |offered: bool, accepted: bool| {
                if let Some(session) = weak.upgrade() {
                    Session::<FS>::start_uring(&session, offered, accepted);
                }
            }));
            let _ = se.uring_start.set(starter);
        }
        let guard = thread::spawn(move || {
            let mut handles = Vec::with_capacity(threads.saturating_sub(1));
            for _ in 1..threads {
                let se = Arc::clone(&se);
                handles.push(thread::spawn(move || se.run()));
            }
            let primary = se.run();
            for handle in handles {
                let _ = handle.join();
            }
            primary
        });
        Ok(BackgroundSession {
            guard,
            #[cfg(feature = "abi-7-11")]
            sender,
            _mount: mount,
        })
    }
    /// Unmount the filesystem and join the background thread.
    pub fn join(self) {
        let Self {
            guard,
            #[cfg(feature = "abi-7-11")]
                sender: _,
            _mount,
        } = self;
        drop(_mount);
        guard.join().unwrap().unwrap();
    }

    /// Returns an object that can be used to send notifications to the kernel
    #[cfg(feature = "abi-7-11")]
    pub fn notifier(&self) -> Notifier {
        Notifier::new(self.sender.clone())
    }
}

// replace with #[derive(Debug)] if Debug ever gets implemented for
// thread_scoped::JoinGuard
impl fmt::Debug for BackgroundSession {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> Result<(), fmt::Error> {
        write!(f, "BackgroundSession {{ guard: JoinGuard<()> }}",)
    }
}
