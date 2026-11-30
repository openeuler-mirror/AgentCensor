//! Minimal raw io_uring bindings for the FUSE ring transport.
//!
//! Only the three syscalls needed to drive FUSE-over-io_uring are wrapped:
//! `io_uring_setup`, `io_uring_enter` and `io_uring_register`. Ring memory is
//! mapped directly, so neither liburing nor an external crate is required.

use libc::c_long;
use std::io;
use std::mem::size_of;
use std::os::fd::RawFd;
use std::ptr;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

// --- io_uring uapi constants (linux/io_uring.h) -------------------------------

const IORING_OFF_SQ_RING: libc::off_t = 0;
const IORING_OFF_CQ_RING: libc::off_t = 0x800_0000;
const IORING_OFF_SQES: libc::off_t = 0x1000_0000;

// linux/io_uring.h: SQE128 = 1 << 10, CQE32 = 1 << 11 (bit 5 is ATTACH_WQ,
// which the kernel rejects when no workqueue fd is supplied).
const IORING_SETUP_CQE32: u32 = 1 << 11;
const IORING_SETUP_SQE128: u32 = 1 << 10;

const IORING_ENTER_GETEVENTS: u32 = 1;
const IORING_ENTER_EXT_ARG: u32 = 1 << 3;
const IORING_REGISTER_FILES: u32 = 2;

const IORING_OP_URING_CMD: u8 = 46;
const IOSQE_FIXED_FILE: u8 = 1;

/// A 128 byte SQE carries the 64 byte base SQE followed by an 80 byte command
/// area (`sqe->cmd[0]`), which is where `fuse_uring_cmd_req` lives.
const SQE_CMD_OFF: usize = 48;
const SQE_SIZE: usize = 128;
const CQE_SIZE: usize = 32; // IORING_SETUP_CQE32

#[repr(C)]
#[derive(Debug, Default, Clone, Copy)]
struct SqOffsets {
    head: u32,
    tail: u32,
    ring_mask: u32,
    ring_entries: u32,
    flags: u32,
    dropped: u32,
    array: u32,
    resv1: u32,
    user_addr: u64,
}

#[repr(C)]
#[derive(Debug, Default, Clone, Copy)]
struct CqOffsets {
    head: u32,
    tail: u32,
    ring_mask: u32,
    ring_entries: u32,
    overflow: u32,
    cqes: u32,
    flags: u32,
    resv1: u32,
    user_addr: u64,
}

#[repr(C)]
#[derive(Debug, Default, Clone, Copy)]
struct IoUringParams {
    sq_entries: u32,
    cq_entries: u32,
    flags: u32,
    sq_thread_cpu: u32,
    sq_thread_idle: u32,
    features: u32,
    wq_fd: u32,
    resv: [u32; 3],
    sq_off: SqOffsets,
    cq_off: CqOffsets,
}

const _: () = assert!(size_of::<IoUringParams>() == 120);

/// A 128 byte submission queue entry. Fields are written through byte offsets
/// because the same slots are unions in the C definition.
#[repr(C, align(8))]
#[derive(Clone, Copy)]
struct Sqe([u8; SQE_SIZE]);

impl Sqe {
    fn zero(&mut self) {
        self.0 = [0; SQE_SIZE];
    }

    fn set_u8(&mut self, off: usize, value: u8) {
        self.0[off] = value;
    }

    fn set_u32(&mut self, off: usize, value: u32) {
        self.0[off..off + 4].copy_from_slice(&value.to_ne_bytes());
    }

    fn set_u64(&mut self, off: usize, value: u64) {
        self.0[off..off + 8].copy_from_slice(&value.to_ne_bytes());
    }

    fn cmd_area_mut(&mut self) -> &mut [u8; SQE_SIZE - SQE_CMD_OFF] {
        (&mut self.0[SQE_CMD_OFF..]).try_into().unwrap()
    }
}

#[repr(C)]
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct Cqe {
    pub(crate) user_data: u64,
    pub(crate) res: i32,
    pub(crate) flags: u32,
    big_cqe: [u64; 2],
}

const _: () = assert!(size_of::<Cqe>() == CQE_SIZE);

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct GetEventsArg {
    sigmask: u64,
    sigmask_sz: u32,
    pad: u32,
    ts: u64,
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct Timespec {
    tv_sec: i64,
    tv_nsec: i64,
}

fn sys_enter(fd: RawFd, to_submit: u32, min_complete: u32, flags: u32, arg: u64, arg_sz: usize) -> io::Result<i32> {
    let ret = unsafe {
        libc::syscall(
            libc::SYS_io_uring_enter,
            fd as c_long,
            to_submit as c_long,
            min_complete as c_long,
            flags as c_long,
            arg as c_long,
            arg_sz as c_long,
        )
    };
    if ret < 0 {
        // `libc::syscall` returns -1 on failure; the real error is in `errno`.
        Err(io::Error::last_os_error())
    } else {
        Ok(ret as i32)
    }
}

fn sys_register(fd: RawFd, opcode: u32, arg: u64, nr_args: u32) -> io::Result<()> {
    let ret = unsafe {
        libc::syscall(
            libc::SYS_io_uring_register,
            fd as c_long,
            opcode as c_long,
            arg as c_long,
            nr_args as c_long,
        )
    };
    if ret < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

fn mmap_ring(len: usize, fd: RawFd, off: libc::off_t) -> io::Result<*mut u8> {
    let p = unsafe {
        libc::mmap(
            ptr::null_mut(),
            len,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_SHARED | libc::MAP_POPULATE,
            fd,
            off,
        )
    };
    if p.is_null() || p as isize == -1 {
        Err(io::Error::last_os_error())
    } else {
        Ok(p as *mut u8)
    }
}

/// A single io_uring instance (one ring = one FUSE qid).
pub(crate) struct Ring {
    fd: RawFd,
    sq_base: *mut u8,
    cq_base: *mut u8,
    sqes_base: *mut u8,
    sq_ring_sz: usize,
    cq_ring_sz: usize,
    sqes_sz: usize,
    sq_entries: u32,
    sq_head: *mut u32,
    sq_tail: *mut u32,
    sq_mask: u32,
    sq_array: *mut u32,
    cq_head: *mut u32,
    cq_tail: *mut u32,
    cq_mask: u32,
    cqes: *mut u8,
    /// Commands written into the SQ ring but not yet handed to the kernel.
    /// The following `wait` submits them together with the blocking wait, so a
    /// request costs one `io_uring_enter` instead of two.
    pending: u32,
}

// Safety: every field is either an integer or a pointer into memory owned by
// this `Ring`. All callers use it through a `Mutex` on one queue thread.
unsafe impl Send for Ring {}

impl Ring {
    /// Create a ring with `entries` submission slots, register `fuse_fd` as
    /// fixed file 0 and map SQ/CQ/SQE memory.
    pub(crate) fn create(entries: u32, fuse_fd: RawFd) -> io::Result<Ring> {
        // 128 byte SQEs (needed for the 80 byte command area) require 32 byte
        // CQEs; the kernel rejects SQE128 without CQE32.
        let mut params = IoUringParams {
            flags: IORING_SETUP_SQE128 | IORING_SETUP_CQE32,
            ..IoUringParams::default()
        };
        let ret = unsafe {
            libc::syscall(
                libc::SYS_io_uring_setup,
                entries as c_long,
                &mut params as *mut IoUringParams as c_long,
            )
        };
        if ret < 0 {
            return Err(io::Error::from_raw_os_error((-ret) as i32));
        }
        let fd = ret as RawFd;

        let sq_ring_sz = params.sq_off.array as usize + params.sq_entries as usize * size_of::<u32>();
        let cq_ring_sz = params.cq_off.cqes as usize + params.cq_entries as usize * CQE_SIZE;
        let sqes_sz = params.sq_entries as usize * SQE_SIZE;

        let sq_base = mmap_ring(sq_ring_sz, fd, IORING_OFF_SQ_RING)?;
        let cq_base = match mmap_ring(cq_ring_sz, fd, IORING_OFF_CQ_RING) {
            Ok(p) => p,
            Err(err) => {
                unsafe { libc::munmap(sq_base as *mut libc::c_void, sq_ring_sz) };
                unsafe { libc::close(fd) };
                return Err(err);
            }
        };
        let sqes_base = match mmap_ring(sqes_sz, fd, IORING_OFF_SQES) {
            Ok(p) => p,
            Err(err) => {
                unsafe { libc::munmap(sq_base as *mut libc::c_void, sq_ring_sz) };
                unsafe { libc::munmap(cq_base as *mut libc::c_void, cq_ring_sz) };
                unsafe { libc::close(fd) };
                return Err(err);
            }
        };

        let mut fds = [fuse_fd];
        if let Err(err) = sys_register(
            fd,
            IORING_REGISTER_FILES,
            fds.as_mut_ptr() as u64,
            fds.len() as u32,
        ) {
            unsafe { libc::munmap(sq_base as *mut libc::c_void, sq_ring_sz) };
            unsafe { libc::munmap(cq_base as *mut libc::c_void, cq_ring_sz) };
            unsafe { libc::munmap(sqes_base as *mut libc::c_void, sqes_sz) };
            unsafe { libc::close(fd) };
            return Err(err);
        }

        // The kernel may clamp/round the requested depth; use what it reported.
        let mut ring = Ring {
            fd,
            sq_base,
            cq_base,
            sqes_base,
            sq_ring_sz,
            cq_ring_sz,
            sqes_sz,
            sq_entries: params.sq_entries,
            sq_head: ptr::null_mut(),
            sq_tail: ptr::null_mut(),
            sq_mask: 0,
            sq_array: ptr::null_mut(),
            cq_head: ptr::null_mut(),
            cq_tail: ptr::null_mut(),
            cq_mask: 0,
            cqes: ptr::null_mut(),
            pending: 0,
        };
        // SAFETY: every offset comes from the `io_uring_params` the kernel filled
        // in, so each pointer stays inside the mapping it was derived from.
        unsafe {
            ring.sq_head = sq_base.add(params.sq_off.head as usize) as *mut u32;
            ring.sq_tail = sq_base.add(params.sq_off.tail as usize) as *mut u32;
            ring.sq_mask = (sq_base.add(params.sq_off.ring_mask as usize) as *const u32).read();
            ring.sq_array = sq_base.add(params.sq_off.array as usize) as *mut u32;
            ring.cq_head = cq_base.add(params.cq_off.head as usize) as *mut u32;
            ring.cq_tail = cq_base.add(params.cq_off.tail as usize) as *mut u32;
            ring.cq_mask = (cq_base.add(params.cq_off.ring_mask as usize) as *const u32).read();
            ring.cqes = cq_base.add(params.cq_off.cqes as usize);
        }
        Ok(ring)
    }

    /// Queue one `IORING_OP_URING_CMD` with `cmd_bytes` in the SQE command area.
    pub(crate) fn push_cmd(
        &mut self,
        cmd_op: u32,
        user_data: u64,
        addr: u64,
        len: u32,
        cmd_bytes: &[u8],
    ) -> io::Result<()> {
        debug_assert!(cmd_bytes.len() <= SQE_SIZE - SQE_CMD_OFF);
        let head = unsafe { AtomicU32::from_ptr(self.sq_head) }.load(Ordering::Acquire);
        let tail = unsafe { AtomicU32::from_ptr(self.sq_tail) }.load(Ordering::Relaxed);
        if tail.wrapping_sub(head) >= self.sq_entries {
            return Err(io::Error::other("io_uring submission queue full"));
        }
        let index = tail & self.sq_mask;
        let sqe = unsafe { &mut *(self.sqes_base.add(index as usize * SQE_SIZE) as *mut Sqe) };
        sqe.zero();
        sqe.set_u8(0, IORING_OP_URING_CMD);
        sqe.set_u8(1, IOSQE_FIXED_FILE);
        sqe.set_u32(4, 0); // fd: fixed file index 0 == /dev/fuse
        sqe.set_u32(8, cmd_op);
        sqe.set_u64(16, addr);
        sqe.set_u32(24, len);
        sqe.set_u64(32, user_data);
        sqe.cmd_area_mut()[..cmd_bytes.len()].copy_from_slice(cmd_bytes);
        unsafe { self.sq_array.add(index as usize).write(index) };
        unsafe { AtomicU32::from_ptr(self.sq_tail) }.store(tail.wrapping_add(1), Ordering::Release);
        self.pending += 1;
        Ok(())
    }

    /// Hand every pushed command to the kernel without waiting.
    pub(crate) fn flush_submit(&mut self) -> io::Result<()> {
        if self.pending == 0 {
            return Ok(());
        }
        let count = self.pending;
        self.pending = 0;
        sys_enter(self.fd, count, 0, 0, 0, 0).map(|_| ())
    }

    /// Wait for one completion, optionally with a timeout. `Ok(None)` means the
    /// timeout elapsed (or waiting was interrupted).
    ///
    /// Pending commands (for example a just pushed `COMMIT_AND_FETCH`) are
    /// submitted by the same syscall, so steady-state serving costs a single
    /// `io_uring_enter` per request.
    pub(crate) fn wait(
        &mut self,
        spin: Duration,
        timeout: Option<Duration>,
    ) -> io::Result<Option<Cqe>> {
        if let Some(cqe) = self.peek_cqe() {
            self.flush_submit()?;
            return Ok(Some(cqe));
        }
        // Deliver whatever is pending (the reply of the request just served)
        // before waiting: the kernel cannot answer the caller or hand over the
        // next request until the commit reaches it.
        self.flush_submit()?;

        // Busy-poll the shared CQ ring for a short window, mirroring the
        // `/dev/fuse` spin-poll: back-to-back requests then skip the sleep and
        // wake-up latency (~10-20µs) that dominates a single-threaded round trip.
        if !spin.is_zero() {
            let deadline = Instant::now() + spin;
            loop {
                if let Some(cqe) = self.peek_cqe() {
                    return Ok(Some(cqe));
                }
                if Instant::now() >= deadline {
                    break;
                }
                std::hint::spin_loop();
            }
        }

        let to_submit = self.pending;
        self.pending = 0;
        let ts = timeout.map(|d| Timespec {
            tv_sec: d.as_secs() as i64,
            tv_nsec: d.subsec_nanos() as i64,
        });
        // `get_events` and `ts` are stack locals that must outlive the syscall.
        let get_events = GetEventsArg {
            sigmask: 0,
            sigmask_sz: 0,
            pad: 0,
            ts: match &ts {
                Some(ts) => ts as *const Timespec as u64,
                None => 0,
            },
        };
        let (arg, arg_sz) = match &ts {
            Some(_) => (&get_events as *const GetEventsArg as u64, size_of::<GetEventsArg>()),
            None => (0, 0),
        };
        let flags = IORING_ENTER_GETEVENTS | if ts.is_some() { IORING_ENTER_EXT_ARG } else { 0 };
        match sys_enter(self.fd, to_submit, 1, flags, arg, arg_sz) {
            Ok(_) => {}
            Err(err) => match err.raw_os_error() {
                Some(libc::ETIME) | Some(libc::EINTR) | Some(libc::EAGAIN) => return Ok(None),
                _ => return Err(err),
            },
        }
        Ok(self.peek_cqe())
    }

    fn peek_cqe(&mut self) -> Option<Cqe> {
        let head = unsafe { AtomicU32::from_ptr(self.cq_head) }.load(Ordering::Relaxed);
        let tail = unsafe { AtomicU32::from_ptr(self.cq_tail) }.load(Ordering::Acquire);
        if head == tail {
            return None;
        }
        let index = head & self.cq_mask;
        let cqe = unsafe {
            ptr::read_unaligned(self.cqes.add(index as usize * CQE_SIZE) as *const Cqe)
        };
        unsafe { AtomicU32::from_ptr(self.cq_head) }.store(head.wrapping_add(1), Ordering::Release);
        Some(cqe)
    }
}

impl Drop for Ring {
    fn drop(&mut self) {
        unsafe {
            libc::munmap(self.sqes_base as *mut libc::c_void, self.sqes_sz);
            libc::munmap(self.cq_base as *mut libc::c_void, self.cq_ring_sz);
            libc::munmap(self.sq_base as *mut libc::c_void, self.sq_ring_sz);
            libc::close(self.fd);
        }
    }
}
