// Copyright (C) 2026 Ryan Daum <ryan.daum@gmail.com> This program is free
// software: you can redistribute it and/or modify it under the terms of the GNU
// Affero General Public License as published by the Free Software Foundation,
// version 3.
//
// This program is distributed in the hope that it will be useful, but WITHOUT
// ANY WARRANTY; without even the implied warranty of MERCHANTABILITY or FITNESS
// FOR A PARTICULAR PURPOSE. See the GNU Affero General Public License for more
// details.
//
// You should have received a copy of the GNU Affero General Public License along
// with this program. If not, see <https://www.gnu.org/licenses/>.

//! File-system abstraction for `moor-wal` enabling deterministic fault injection.

use std::{
    fs::{self, File, OpenOptions},
    io,
    os::fd::AsRawFd,
    path::{Path, PathBuf},
};

/// Single WAL segment file interface.
///
/// `write_at` intentionally returns `usize` (possibly fewer bytes than `buf.len()`) so
/// fault-injection tests can exercise short-write retry loops.
pub trait WalFile: Send + 'static {
    fn file_len(&self) -> io::Result<u64>;
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize>;
    fn write_at(&mut self, offset: u64, buf: &[u8]) -> io::Result<usize>;
    fn sync_data(&self) -> io::Result<()>;
    fn set_len(&mut self, len: u64) -> io::Result<()>;
}

/// Directory-level file-system operations used by `Wal`.
pub trait WalFs: Send + Sync + 'static {
    type File: WalFile;
    type DirLock: Send + 'static;

    fn create_dir_all(&self, dir: &Path) -> io::Result<()>;
    fn lock_dir(&self, dir: &Path) -> io::Result<Self::DirLock>;
    fn list_dir(&self, dir: &Path) -> io::Result<Vec<PathBuf>>;
    fn open_read_write(&self, path: &Path, create_new: bool) -> io::Result<Self::File>;
    fn rename(&self, from: &Path, to: &Path) -> io::Result<()>;
    fn remove_file(&self, path: &Path) -> io::Result<()>;
    fn sync_dir(&self, dir: &Path) -> io::Result<()>;
}

/// Write every byte of `data` at `offset`, retrying on `Interrupted` and short writes.
pub fn write_all_at<F: WalFile>(file: &mut F, mut offset: u64, mut data: &[u8]) -> io::Result<()> {
    while !data.is_empty() {
        match file.write_at(offset, data) {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    format!("WAL short write returned 0 bytes at offset {offset}"),
                ));
            }
            Ok(n) => {
                offset = offset.saturating_add(n as u64);
                data = &data[n..];
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        }
    }
    Ok(())
}

/// Read up to `buf.len()` bytes starting at `offset`, returning the actual count read
/// (`< buf.len()` only on EOF).
pub fn read_exact_or_eof<F: WalFile>(
    file: &F,
    mut offset: u64,
    buf: &mut [u8],
) -> io::Result<usize> {
    let mut done = 0usize;
    while done < buf.len() {
        match file.read_at(offset, &mut buf[done..]) {
            Ok(0) => break,
            Ok(n) => {
                offset = offset.saturating_add(n as u64);
                done += n;
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        }
    }
    Ok(done)
}

/// Production OS file-system implementation using positional `pread`/`pwrite`, `fdatasync`,
/// directory `fsync`, and advisory `flock`.
#[derive(Clone, Copy, Debug, Default)]
pub struct OsWalFs;

pub struct OsWalFile {
    file: File,
}

pub struct OsDirLock {
    _file: File,
}

impl WalFile for OsWalFile {
    fn file_len(&self) -> io::Result<u64> {
        Ok(self.file.metadata()?.len())
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        let fd = self.file.as_raw_fd();
        let off = libc::off_t::try_from(offset)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "offset overflow"))?;
        let n = unsafe { libc::pread(fd, buf.as_mut_ptr().cast::<libc::c_void>(), buf.len(), off) };
        if n < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(n as usize)
        }
    }

    fn write_at(&mut self, offset: u64, buf: &[u8]) -> io::Result<usize> {
        let fd = self.file.as_raw_fd();
        let off = libc::off_t::try_from(offset)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "offset overflow"))?;
        let n = unsafe { libc::pwrite(fd, buf.as_ptr().cast::<libc::c_void>(), buf.len(), off) };
        if n < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(n as usize)
        }
    }

    fn sync_data(&self) -> io::Result<()> {
        let fd = self.file.as_raw_fd();
        #[cfg(any(target_os = "linux", target_os = "android"))]
        let ret = unsafe { libc::fdatasync(fd) };
        #[cfg(not(any(target_os = "linux", target_os = "android")))]
        let ret = unsafe { libc::fsync(fd) };
        if ret != 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }

    fn set_len(&mut self, len: u64) -> io::Result<()> {
        self.file.set_len(len)
    }
}

impl WalFs for OsWalFs {
    type File = OsWalFile;
    type DirLock = OsDirLock;

    fn create_dir_all(&self, dir: &Path) -> io::Result<()> {
        fs::create_dir_all(dir)
    }

    fn lock_dir(&self, dir: &Path) -> io::Result<Self::DirLock> {
        let lock_path = dir.join("LOCK");
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)?;
        let ret = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if ret != 0 {
            let err = io::Error::last_os_error();
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                format!("WAL directory {} is already locked: {err}", dir.display()),
            ));
        }
        Ok(OsDirLock { _file: file })
    }

    fn list_dir(&self, dir: &Path) -> io::Result<Vec<PathBuf>> {
        let mut entries = Vec::new();
        for entry in fs::read_dir(dir)? {
            entries.push(entry?.path());
        }
        Ok(entries)
    }

    fn open_read_write(&self, path: &Path, create_new: bool) -> io::Result<Self::File> {
        let mut opts = OpenOptions::new();
        opts.read(true).write(true);
        if create_new {
            opts.create_new(true);
        }
        let file = opts.open(path)?;
        Ok(OsWalFile { file })
    }

    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        fs::rename(from, to)
    }

    fn remove_file(&self, path: &Path) -> io::Result<()> {
        fs::remove_file(path)
    }

    fn sync_dir(&self, dir: &Path) -> io::Result<()> {
        let file = File::open(dir)?;
        let ret = unsafe { libc::fsync(file.as_raw_fd()) };
        if ret != 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }
}
