use crate::error::{ErrorCode, Result, CensorFsError};
use std::fs::File;
#[cfg(not(target_os = "linux"))]
use std::fs::OpenOptions;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

#[derive(Debug)]
pub struct UpperDirectory {
    path: PathBuf,
    #[cfg(target_os = "linux")]
    directory: File,
}

impl UpperDirectory {
    pub fn open(path: impl Into<PathBuf>) -> Result<Self> {
        let path = path.into();
        std::fs::create_dir_all(&path)?;
        #[cfg(target_os = "linux")]
        let directory = File::open(&path)?;
        Ok(Self {
            path,
            #[cfg(target_os = "linux")]
            directory,
        })
    }

    pub fn write_new(&self, data: &[u8]) -> Result<(String, u64)> {
        for _ in 0..8 {
            let name = uuid::Uuid::new_v4().simple().to_string();
            match self.open_child(&name, true) {
                Ok(mut file) => {
                    file.write_all(data)?;
                    // No per-write fsync: ticket upper objects are ephemeral
                    // until harvest; `sync_private_state` fsyncs every overlay
                    // object at the freeze boundary, which is the durability
                    // point of a ticket.
                    return Ok((name, data.len() as u64));
                }
                Err(error) if error.code == ErrorCode::AlreadyExistsDifferent => continue,
                Err(error) => return Err(error),
            }
        }
        Err(CensorFsError::new(
            ErrorCode::AlreadyExistsDifferent,
            "could not allocate a unique upper object name",
        ))
    }

    /// Allocate an object name without touching the disk. Used by deferred
    /// file creation: the overlay entry and later journal frame reference the
    /// name, the content is written by [`Self::write_named`] at the
    /// materialization point (read-back / fsync / freeze).
    pub fn reserve_name(&self) -> String {
        uuid::Uuid::new_v4().simple().to_string()
    }

    /// Write content to a name reserved by [`Self::reserve_name`]. If the
    /// object already exists (e.g. the background flusher streamed part of
    /// it), the file is truncated and rewritten so the result is exactly
    /// `data`.
    pub fn write_named(&self, name: &str, data: &[u8]) -> Result<u64> {
        let mut file = match self.open_child(name, true) {
            Ok(file) => file,
            Err(error) if error.code == ErrorCode::AlreadyExistsDifferent => {
                let mut file = self.open_rw(name)?;
                file.set_len(0)?;
                file.write_all(data)?;
                return Ok(data.len() as u64);
            }
            Err(error) => return Err(error),
        };
        file.write_all(data)?;
        Ok(data.len() as u64)
    }

    /// Write only the tail `[offset..offset + data.len()]` of an object and
    /// pin the file length to `offset + data.len()`. Used at the final
    /// materialization of a streamed object so every byte is physically
    /// written exactly once (the background flusher wrote the head).
    pub fn write_named_at(&self, name: &str, offset: usize, data: &[u8]) -> Result<u64> {
        use std::io::Seek;
        let mut file = self.open_rw(name)?;
        let end = (offset + data.len()) as u64;
        if file.metadata()?.len() != end {
            file.set_len(end)?;
        }
        file.seek(std::io::SeekFrom::Start(offset as u64))?;
        file.write_all(data)?;
        Ok(end)
    }

    /// Write `data` at byte `offset` of an object, creating the file if
    /// missing. Background flusher streaming primitive: same-offset rewrites
    /// are idempotent, so a racing consumer can safely discard the progress.
    pub fn write_range(&self, name: &str, offset: usize, data: &[u8]) -> Result<()> {
        use std::os::unix::fs::FileExt;
        let file = match self.open_child(name, true) {
            Ok(file) => file,
            Err(error) if error.code == ErrorCode::AlreadyExistsDifferent => {
                self.open_rw(name)?
            }
            Err(error) => return Err(error),
        };
        file.write_all_at(data, offset as u64)?;
        Ok(())
    }

    /// Write several dirty ranges of one object under a single open and pin
    /// the length. `payload` holds the ranges concatenated in `runs` order.
    /// Used by the synchronous materialization of a batched write-through:
    /// one open and one `set_len` cover every accumulated 4KiB granule.
    pub fn write_runs(
        &self,
        name: &str,
        runs: &[(usize, usize)],
        payload: &[u8],
        len: u64,
    ) -> Result<()> {
        use std::os::unix::fs::FileExt;
        let file = match self.open_child(name, true) {
            Ok(file) => file,
            Err(error) if error.code == ErrorCode::AlreadyExistsDifferent => {
                self.open_rw(name)?
            }
            Err(error) => return Err(error),
        };
        let mut offset = 0usize;
        for &(from, to) in runs {
            let span = to - from;
            if span > 0 {
                file.write_all_at(&payload[offset..offset + span], from as u64)?;
                offset += span;
            }
        }
        file.set_len(len)?;
        Ok(())
    }

    /// Pin an object's length, creating it when missing. Materialization uses
    /// this after writing the dirty ranges: holes inside the written span are
    /// zero-filled by the filesystem, matching the buffer's sparse content.
    pub fn set_len(&self, name: &str, len: u64) -> Result<()> {
        let file = match self.open_child(name, true) {
            Ok(file) => file,
            Err(error) if error.code == ErrorCode::AlreadyExistsDifferent => {
                self.open_rw(name)?
            }
            Err(error) => return Err(error),
        };
        file.set_len(len)?;
        Ok(())
    }

    /// fsync a single object file (no directory sync; the freeze boundary's
    /// `sync_names` covers the directory entry). The flusher uses this to
    /// start physical writes while the kernel is still delivering FUSE
    /// writeback pages, overlapping disk time with the write loop.
    pub fn sync_one(&self, name: &str) -> Result<()> {
        self.open_child(name, false)?.sync_all()?;
        Ok(())
    }

    /// Open an existing object for read-write without O_EXCL.
    fn open_rw(&self, name: &str) -> Result<File> {
        Self::validate_name(name)?;
        #[cfg(target_os = "linux")]
        {
            use std::ffi::CString;
            use std::os::fd::{AsRawFd, FromRawFd};

            let name = CString::new(name).unwrap();
            #[repr(C)]
            struct OpenHow {
                flags: u64,
                mode: u64,
                resolve: u64,
            }
            const RESOLVE_BENEATH: u64 = 0x08;
            const RESOLVE_NO_XDEV: u64 = 0x01;
            const RESOLVE_NO_MAGICLINKS: u64 = 0x02;
            const RESOLVE_NO_SYMLINKS: u64 = 0x04;
            let how = OpenHow {
                flags: (libc::O_RDWR | libc::O_CLOEXEC) as u64,
                mode: 0,
                resolve: RESOLVE_BENEATH
                    | RESOLVE_NO_MAGICLINKS
                    | RESOLVE_NO_XDEV
                    | RESOLVE_NO_SYMLINKS,
            };
            let descriptor = unsafe {
                libc::syscall(
                    libc::SYS_openat2,
                    self.directory.as_raw_fd(),
                    name.as_ptr(),
                    &how,
                    std::mem::size_of::<OpenHow>(),
                ) as libc::c_int
            };
            if descriptor < 0 {
                return Err(std::io::Error::last_os_error().into());
            }
            Ok(unsafe { File::from_raw_fd(descriptor) })
        }
        #[cfg(not(target_os = "linux"))]
        {
            OpenOptions::new()
                .read(true)
                .write(true)
                .open(self.path.join(name))
                .map_err(|error| error.into())
        }
    }

    pub fn read(&self, name: &str) -> Result<Vec<u8>> {
        let mut file = self.open_child(name, false)?;
        let mut data = Vec::new();
        file.read_to_end(&mut data)?;
        Ok(data)
    }

    pub fn sync_names<'a>(&self, names: impl IntoIterator<Item = &'a str>) -> Result<()> {
        for name in names {
            #[cfg(target_os = "linux")]
            self.open_child(name, false)?.sync_all()?;
            #[cfg(not(target_os = "linux"))]
            {
                Self::validate_name(name)?;
                OpenOptions::new()
                    .read(true)
                    .write(true)
                    .open(self.path.join(name))?
                    .sync_all()?;
            }
        }
        #[cfg(target_os = "linux")]
        self.directory.sync_all()?;
        Ok(())
    }

    /// Parallel variant of [`Self::sync_names`]: each object is an
    /// independent file, so the freeze boundary flushes them concurrently
    /// instead of queueing N serial device waits. The directory fsync runs
    /// once after all objects complete (ordering hygiene; a crash before the
    /// boundary discards the ticket, so no strict ordering is required).
    pub fn sync_names_parallel<'a>(
        &self,
        names: impl IntoIterator<Item = &'a str>,
        max_threads: usize,
    ) -> Result<()> {
        let names: Vec<&str> = names.into_iter().collect();
        let threads = max_threads.max(1).min(names.len().max(1));
        if threads <= 1 {
            return self.sync_names(names);
        }
        let chunk = names.len().div_ceil(threads);
        std::thread::scope(|scope| {
            let handles: Vec<_> = names
                .chunks(chunk)
                .map(|group| {
                    scope.spawn(move || -> Result<()> {
                        for name in group {
                            #[cfg(target_os = "linux")]
                            self.open_child(name, false)?.sync_all()?;
                            #[cfg(not(target_os = "linux"))]
                            {
                                Self::validate_name(name)?;
                                OpenOptions::new()
                                    .read(true)
                                    .write(true)
                                    .open(self.path.join(name))?
                                    .sync_all()?;
                            }
                        }
                        Ok(())
                    })
                })
                .collect();
            let mut first_error = None;
            for handle in handles {
                match handle.join() {
                    Ok(Ok(())) => {}
                    Ok(Err(error)) => {
                        first_error.get_or_insert(error);
                    }
                    Err(_) => {
                        first_error.get_or_insert(CensorFsError::new(
                            ErrorCode::IoError,
                            "object sync worker panicked",
                        ));
                    }
                }
            }
            match first_error {
                Some(error) => Err(error),
                None => {
                    #[cfg(target_os = "linux")]
                    self.directory.sync_all()?;
                    Ok(())
                }
            }
        })
    }

    fn validate_name(name: &str) -> Result<()> {
        if name.len() != 32 || !name.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err(CensorFsError::corrupt(
                "upper object has an invalid storage name",
            ));
        }
        Ok(())
    }

    #[cfg(target_os = "linux")]
    fn open_child(&self, name: &str, create: bool) -> Result<File> {
        use std::ffi::CString;
        use std::os::fd::{AsRawFd, FromRawFd};

        Self::validate_name(name)?;
        let name = CString::new(name).unwrap();
        #[repr(C)]
        struct OpenHow {
            flags: u64,
            mode: u64,
            resolve: u64,
        }
        const RESOLVE_NO_XDEV: u64 = 0x01;
        const RESOLVE_NO_MAGICLINKS: u64 = 0x02;
        const RESOLVE_NO_SYMLINKS: u64 = 0x04;
        const RESOLVE_BENEATH: u64 = 0x08;
        let flags = if create {
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_CLOEXEC
        } else {
            libc::O_RDONLY | libc::O_CLOEXEC
        };
        let how = OpenHow {
            flags: flags as u64,
            mode: if create { 0o600 } else { 0 },
            resolve: RESOLVE_BENEATH
                | RESOLVE_NO_MAGICLINKS
                | RESOLVE_NO_XDEV
                | RESOLVE_NO_SYMLINKS,
        };
        let descriptor = unsafe {
            libc::syscall(
                libc::SYS_openat2,
                self.directory.as_raw_fd(),
                name.as_ptr(),
                &how,
                std::mem::size_of::<OpenHow>(),
            ) as libc::c_int
        };
        if descriptor < 0 {
            let error = std::io::Error::last_os_error();
            return match error.raw_os_error() {
                Some(libc::EEXIST) => Err(CensorFsError::new(
                    ErrorCode::AlreadyExistsDifferent,
                    error.to_string(),
                )),
                Some(libc::ENOSYS) => Err(CensorFsError::new(
                    ErrorCode::Unsupported,
                    "openat2 is required",
                )),
                _ => Err(error.into()),
            };
        }
        Ok(unsafe { File::from_raw_fd(descriptor) })
    }

    #[cfg(not(target_os = "linux"))]
    fn open_child(&self, name: &str, create: bool) -> Result<File> {
        Self::validate_name(name)?;
        let mut options = OpenOptions::new();
        options.read(!create).write(create);
        if create {
            options.create_new(true);
        }
        options.open(self.path.join(name)).map_err(|error| {
            if error.kind() == std::io::ErrorKind::AlreadyExists {
                CensorFsError::new(ErrorCode::AlreadyExistsDifferent, error.to_string())
            } else {
                error.into()
            }
        })
    }

    pub fn path_for_diagnostics(&self) -> &Path {
        &self.path
    }
}
