use std::fs::{File, OpenOptions};
use std::io;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::io::{AsRawFd, RawFd};
use std::path::Path;

use crate::runtime::RuntimeError;

/// Exclusive advisory `flock(2)` guard opened with `O_CLOEXEC`.
#[derive(Debug)]
pub struct FileLock {
    file: Option<File>,
}

impl FileLock {
    /// Attempt to acquire an exclusive non-blocking lock on `path`.
    pub fn try_acquire(path: &Path) -> Result<Self, RuntimeError> {
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .mode(0o600)
            .custom_flags(libc::O_CLOEXEC)
            .open(path)
            .map_err(|source| RuntimeError::Io {
                path: path.to_path_buf(),
                source,
            })?;
        lock_nonblocking(file.as_raw_fd(), path)?;
        Ok(Self { file: Some(file) })
    }

    /// Wrap an already-open file descriptor (for example `layout::MigrationOutcome::new_run_lock`),
    /// ensuring `FD_CLOEXEC` is set and an exclusive non-blocking `flock` is held.
    pub fn from_file(file: File) -> Result<Self, RuntimeError> {
        let fd = file.as_raw_fd();
        set_cloexec(fd)?;
        lock_nonblocking(fd, Path::new("<inherited-lock>"))?;
        Ok(Self { file: Some(file) })
    }
}

impl AsRawFd for FileLock {
    fn as_raw_fd(&self) -> RawFd {
        self.file.as_ref().map_or(-1, AsRawFd::as_raw_fd)
    }
}

impl Drop for FileLock {
    fn drop(&mut self) {
        if let Some(ref file) = self.file {
            // SAFETY: `file` owns a valid open file descriptor until `drop` returns.
            unsafe {
                libc::flock(file.as_raw_fd(), libc::LOCK_UN);
            }
        }
    }
}

fn lock_nonblocking(fd: RawFd, path: &Path) -> Result<(), RuntimeError> {
    // SAFETY: `fd` is a valid open file descriptor owned by the caller.
    let rc = unsafe { libc::flock(fd, libc::LOCK_EX | libc::LOCK_NB) };
    if rc != 0 {
        let err = io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::EWOULDBLOCK) || err.raw_os_error() == Some(libc::EAGAIN)
        {
            return Err(RuntimeError::LockBusy(path.to_path_buf()));
        }
        return Err(RuntimeError::Io {
            path: path.to_path_buf(),
            source: err,
        });
    }
    Ok(())
}

pub(crate) fn set_cloexec(fd: RawFd) -> Result<(), RuntimeError> {
    // SAFETY: `fd` is a valid open file descriptor owned by the caller.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    if flags < 0 {
        return Err(RuntimeError::Io {
            path: Path::new("<fd>").to_path_buf(),
            source: io::Error::last_os_error(),
        });
    }
    // SAFETY: `fd` is a valid open file descriptor and `flags` came from `F_GETFD`.
    let rc = unsafe { libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) };
    if rc < 0 {
        return Err(RuntimeError::Io {
            path: Path::new("<fd>").to_path_buf(),
            source: io::Error::last_os_error(),
        });
    }
    Ok(())
}
