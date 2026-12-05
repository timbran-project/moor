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

//! File-system abstraction for `AlvarStore`, enabling deterministic fault injection and
//! crash testing alongside production OS I/O.

use std::{
    fs::{self, File, OpenOptions},
    io,
    os::fd::AsRawFd,
    path::{Path, PathBuf},
};

/// Single segment or manifest file interface.
///
/// `read_at` takes `&self` and `StoreFile: Sync` so concurrent readers can execute lock-free
/// positional `pread` on shared `Arc<F>` handles even while GC unlinks the underlying path.
pub trait StoreFile: Send + Sync + 'static {
    fn file_len(&self) -> io::Result<u64>;
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize>;
    fn write_at(&mut self, offset: u64, buf: &[u8]) -> io::Result<usize>;
    fn sync_data(&self) -> io::Result<()>;
    /// Optional advisory writeback hint (Linux `sync_file_range(SYNC_FILE_RANGE_WRITE)`) to
    /// stream dirty pages to disk while writing large segments before the final `sync_data`.
    fn hint_flush_range(&self, _offset: u64, _len: u64) {}
}

/// Directory-level file-system operations used by `AlvarStore`.
pub trait StoreFs: Send + Sync + Clone + 'static {
    type File: StoreFile;
    type DirLock: Send + Sync + 'static;

    fn create_dir_all(&self, dir: &Path) -> io::Result<()>;
    fn lock_dir(&self, dir: &Path) -> io::Result<Self::DirLock>;
    fn list_dir(&self, dir: &Path) -> io::Result<Vec<PathBuf>>;
    fn open_read_only(&self, path: &Path) -> io::Result<Self::File>;
    fn open_create_new(&self, path: &Path) -> io::Result<Self::File>;
    fn rename(&self, from: &Path, to: &Path) -> io::Result<()>;
    fn hard_link(&self, from: &Path, to: &Path) -> io::Result<()>;
    fn remove_file(&self, path: &Path) -> io::Result<()>;
    fn sync_dir(&self, dir: &Path) -> io::Result<()>;
    fn exists(&self, path: &Path) -> bool;
}

/// Write every byte of `data` at `offset`, retrying on `Interrupted` and short writes.
pub fn write_all_at<F: StoreFile>(
    file: &mut F,
    mut offset: u64,
    mut data: &[u8],
) -> io::Result<()> {
    while !data.is_empty() {
        match file.write_at(offset, data) {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    format!("segment store short write returned 0 bytes at offset {offset}"),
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

/// Read exactly `buf.len()` bytes starting at `offset`, failing with `UnexpectedEof` if short.
pub fn read_exact_at<F: StoreFile>(file: &F, mut offset: u64, buf: &mut [u8]) -> io::Result<()> {
    let mut done = 0usize;
    while done < buf.len() {
        match file.read_at(offset, &mut buf[done..]) {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    format!(
                        "unexpected EOF reading segment file at offset {offset} ({done}/{} bytes)",
                        buf.len()
                    ),
                ));
            }
            Ok(n) => {
                offset = offset.saturating_add(n as u64);
                done += n;
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        }
    }
    Ok(())
}

/// Production OS file-system implementation using `pread`/`pwrite`, `fdatasync`, `fsync(dir)`,
/// `hard_link`, and advisory `flock`.
#[derive(Clone, Copy, Debug, Default)]
pub struct OsStoreFs;

pub struct OsStoreFile {
    file: File,
}

pub struct OsStoreDirLock {
    _file: File,
}

impl StoreFile for OsStoreFile {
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

    #[cfg(target_os = "linux")]
    fn hint_flush_range(&self, offset: u64, len: u64) {
        if len == 0 {
            return;
        }
        let Ok(off) = libc::off64_t::try_from(offset) else {
            return;
        };
        let Ok(nbytes) = libc::off64_t::try_from(len) else {
            return;
        };
        unsafe {
            let _ = libc::sync_file_range(
                self.file.as_raw_fd(),
                off,
                nbytes,
                libc::SYNC_FILE_RANGE_WRITE,
            );
        }
    }
}

impl StoreFs for OsStoreFs {
    type File = OsStoreFile;
    type DirLock = OsStoreDirLock;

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
                format!(
                    "segment store directory {} is already locked: {err}",
                    dir.display()
                ),
            ));
        }
        Ok(OsStoreDirLock { _file: file })
    }

    fn list_dir(&self, dir: &Path) -> io::Result<Vec<PathBuf>> {
        let mut entries = Vec::new();
        for entry in fs::read_dir(dir)? {
            entries.push(entry?.path());
        }
        Ok(entries)
    }

    fn open_read_only(&self, path: &Path) -> io::Result<Self::File> {
        let file = OpenOptions::new().read(true).open(path)?;
        Ok(OsStoreFile { file })
    }

    fn open_create_new(&self, path: &Path) -> io::Result<Self::File> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(path)?;
        Ok(OsStoreFile { file })
    }

    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        fs::rename(from, to)
    }

    fn hard_link(&self, from: &Path, to: &Path) -> io::Result<()> {
        fs::hard_link(from, to)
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

    fn exists(&self, path: &Path) -> bool {
        path.exists()
    }
}

#[cfg(test)]
pub(crate) mod mem_fs {
    use std::{
        collections::{BTreeMap, BTreeSet, VecDeque},
        io,
        path::{Path, PathBuf},
        sync::Arc,
    };

    use parking_lot::Mutex;

    use super::{StoreFile, StoreFs};

    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub(crate) enum FaultOp {
        OpenReadOnly,
        Read,
        Write,
        SyncData,
        Rename,
        SyncDir,
        Remove,
    }

    #[derive(Clone, Debug)]
    pub(crate) struct FaultSpec {
        pub op: FaultOp,
        pub countdown: usize,
        pub path_suffix: Option<String>,
        pub kind: io::ErrorKind,
    }

    #[derive(Default)]
    struct MemInode {
        dirty: Vec<u8>,
        synced: Vec<u8>,
    }

    #[derive(Default)]
    struct MemFsInner {
        dirs: BTreeSet<PathBuf>,
        /// Live directory entries visible to the running process (includes unsynced creates/renames).
        pending_files: BTreeMap<PathBuf, Arc<Mutex<MemInode>>>,
        /// Directory entries persisted by `sync_dir`, surviving `clone_for_crash_recovery`.
        durable_files: BTreeMap<PathBuf, Arc<Mutex<MemInode>>>,
        locked_dirs: BTreeSet<PathBuf>,
        faults: VecDeque<FaultSpec>,
        fault_hit: bool,
        short_write_limit: Option<usize>,
        read_calls: usize,
    }

    impl MemFsInner {
        fn check_fault(&mut self, op: FaultOp, path: &Path) -> io::Result<()> {
            if let Some(f) = self.faults.front_mut()
                && f.op == op
                && f.path_suffix
                    .as_deref()
                    .is_none_or(|suf| path.to_string_lossy().ends_with(suf))
            {
                if f.countdown == 0 {
                    let kind = f.kind;
                    self.faults.pop_front();
                    self.fault_hit = true;
                    return Err(io::Error::new(
                        kind,
                        format!("injected {op:?} fault on {}", path.display()),
                    ));
                }
                f.countdown -= 1;
            }
            Ok(())
        }
    }

    /// In-memory filesystem modeling Unix inode semantics (open FDs survive unlink; hard links
    /// share inodes) and real power-loss durability: unsynced file writes and unsynced directory
    /// operations are dropped by [`MemStoreFs::clone_for_crash_recovery`].
    #[derive(Clone, Default)]
    pub(crate) struct MemStoreFs {
        inner: Arc<Mutex<MemFsInner>>,
    }

    pub(crate) struct MemStoreFile {
        path: PathBuf,
        inode: Arc<Mutex<MemInode>>,
        fs: Arc<Mutex<MemFsInner>>,
    }

    pub(crate) struct MemDirLock {
        dir: PathBuf,
        fs: Arc<Mutex<MemFsInner>>,
    }

    impl Drop for MemDirLock {
        fn drop(&mut self) {
            self.fs.lock().locked_dirs.remove(&self.dir);
        }
    }

    impl MemStoreFs {
        pub(crate) fn new() -> Self {
            Self::default()
        }

        pub(crate) fn inject_fault(&self, op: FaultOp, countdown: usize, kind: io::ErrorKind) {
            self.inject_fault_sequence([FaultSpec {
                op,
                countdown,
                path_suffix: None,
                kind,
            }]);
        }

        pub(crate) fn inject_fault_on_suffix(
            &self,
            op: FaultOp,
            suffix: &str,
            kind: io::ErrorKind,
        ) {
            self.inject_fault_sequence([FaultSpec {
                op,
                countdown: 0,
                path_suffix: Some(suffix.to_string()),
                kind,
            }]);
        }

        /// Arm each fault only after the preceding one has fired.
        pub(crate) fn inject_fault_sequence(&self, faults: impl IntoIterator<Item = FaultSpec>) {
            let mut guard = self.inner.lock();
            guard.fault_hit = false;
            guard.faults = faults.into_iter().collect();
        }

        pub(crate) fn take_fault_hit(&self) -> bool {
            let mut guard = self.inner.lock();
            let hit = guard.fault_hit;
            guard.fault_hit = false;
            hit
        }

        pub(crate) fn clear_fault(&self) {
            self.inner.lock().faults.clear();
        }

        pub(crate) fn set_short_write_limit(&self, limit: Option<usize>) {
            self.inner.lock().short_write_limit = limit;
        }

        pub(crate) fn take_read_calls(&self) -> usize {
            let mut guard = self.inner.lock();
            let n = guard.read_calls;
            guard.read_calls = 0;
            n
        }

        pub(crate) fn corrupt_byte(&self, path: &Path, offset: usize) -> bool {
            let guard = self.inner.lock();
            if let Some(inode) = guard.pending_files.get(path) {
                let mut data = inode.lock();
                if offset < data.dirty.len() {
                    data.dirty[offset] ^= 0xFF;
                }
                if offset < data.synced.len() {
                    data.synced[offset] ^= 0xFF;
                    return true;
                }
            }
            false
        }

        pub(crate) fn read_raw(&self, path: &Path) -> Option<Vec<u8>> {
            let guard = self.inner.lock();
            guard
                .pending_files
                .get(path)
                .map(|inode| inode.lock().dirty.clone())
        }

        /// Simulate sudden power loss: drop all unsynced directory entries (not covered by
        /// `sync_dir`) and all unsynced file bytes (not covered by `sync_data`).
        pub(crate) fn clone_for_crash_recovery(&self) -> Self {
            let guard = self.inner.lock();
            let mut new_inner = MemFsInner {
                dirs: guard.dirs.clone(),
                ..Default::default()
            };
            let mut inode_map: std::collections::HashMap<usize, Arc<Mutex<MemInode>>> =
                std::collections::HashMap::new();
            for (path, inode) in &guard.durable_files {
                let ptr = Arc::as_ptr(inode) as usize;
                let cloned = inode_map
                    .entry(ptr)
                    .or_insert_with(|| {
                        let synced = inode.lock().synced.clone();
                        Arc::new(Mutex::new(MemInode {
                            dirty: synced.clone(),
                            synced,
                        }))
                    })
                    .clone();
                new_inner.pending_files.insert(path.clone(), cloned.clone());
                new_inner.durable_files.insert(path.clone(), cloned);
            }
            Self {
                inner: Arc::new(Mutex::new(new_inner)),
            }
        }

        pub(crate) fn file_count_in(&self, dir: &Path) -> usize {
            self.inner
                .lock()
                .pending_files
                .keys()
                .filter(|p| p.parent() == Some(dir))
                .count()
        }
    }

    impl StoreFile for MemStoreFile {
        fn file_len(&self) -> io::Result<u64> {
            Ok(self.inode.lock().dirty.len() as u64)
        }

        fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
            {
                let mut guard = self.fs.lock();
                guard.read_calls += 1;
                guard.check_fault(FaultOp::Read, &self.path)?;
            }
            let data = self.inode.lock();
            let off = offset as usize;
            if off >= data.dirty.len() {
                return Ok(0);
            }
            let n = buf.len().min(data.dirty.len() - off);
            buf[..n].copy_from_slice(&data.dirty[off..off + n]);
            Ok(n)
        }

        fn write_at(&mut self, offset: u64, buf: &[u8]) -> io::Result<usize> {
            let short_limit = {
                let mut guard = self.fs.lock();
                guard.check_fault(FaultOp::Write, &self.path)?;
                guard.short_write_limit
            };
            let n = short_limit.map_or(buf.len(), |lim| buf.len().min(lim.max(1)));
            let mut data = self.inode.lock();
            let off = offset as usize;
            let end = off + n;
            if end > data.dirty.len() {
                data.dirty.resize(end, 0);
            }
            data.dirty[off..end].copy_from_slice(&buf[..n]);
            Ok(n)
        }

        fn sync_data(&self) -> io::Result<()> {
            self.fs.lock().check_fault(FaultOp::SyncData, &self.path)?;
            let mut data = self.inode.lock();
            data.synced = data.dirty.clone();
            Ok(())
        }
    }

    impl StoreFs for MemStoreFs {
        type File = MemStoreFile;
        type DirLock = MemDirLock;

        fn create_dir_all(&self, dir: &Path) -> io::Result<()> {
            let mut guard = self.inner.lock();
            let mut cur = PathBuf::new();
            for comp in dir.components() {
                cur.push(comp);
                guard.dirs.insert(cur.clone());
            }
            Ok(())
        }

        fn lock_dir(&self, dir: &Path) -> io::Result<Self::DirLock> {
            let mut guard = self.inner.lock();
            if !guard.locked_dirs.insert(dir.to_path_buf()) {
                return Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    format!("directory {} already locked", dir.display()),
                ));
            }
            Ok(MemDirLock {
                dir: dir.to_path_buf(),
                fs: Arc::clone(&self.inner),
            })
        }

        fn list_dir(&self, dir: &Path) -> io::Result<Vec<PathBuf>> {
            let guard = self.inner.lock();
            if !guard.dirs.contains(dir) {
                return Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("directory {} not found", dir.display()),
                ));
            }
            Ok(guard
                .pending_files
                .keys()
                .filter(|p| p.parent() == Some(dir))
                .cloned()
                .collect())
        }

        fn open_read_only(&self, path: &Path) -> io::Result<Self::File> {
            let mut guard = self.inner.lock();
            guard.check_fault(FaultOp::OpenReadOnly, path)?;
            let inode = guard.pending_files.get(path).cloned().ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("file {} not found", path.display()),
                )
            })?;
            Ok(MemStoreFile {
                path: path.to_path_buf(),
                inode,
                fs: Arc::clone(&self.inner),
            })
        }

        fn open_create_new(&self, path: &Path) -> io::Result<Self::File> {
            let mut guard = self.inner.lock();
            if guard.pending_files.contains_key(path) {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    format!("file {} already exists", path.display()),
                ));
            }
            let inode = Arc::new(Mutex::new(MemInode::default()));
            guard
                .pending_files
                .insert(path.to_path_buf(), Arc::clone(&inode));
            Ok(MemStoreFile {
                path: path.to_path_buf(),
                inode,
                fs: Arc::clone(&self.inner),
            })
        }

        fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
            let mut guard = self.inner.lock();
            guard.check_fault(FaultOp::Rename, to)?;
            let inode = guard.pending_files.remove(from).ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("rename source {} not found", from.display()),
                )
            })?;
            guard.pending_files.insert(to.to_path_buf(), inode);
            Ok(())
        }

        fn hard_link(&self, from: &Path, to: &Path) -> io::Result<()> {
            let mut guard = self.inner.lock();
            let inode = guard.pending_files.get(from).cloned().ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("hard_link source {} not found", from.display()),
                )
            })?;
            if guard.pending_files.contains_key(to) {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    format!("hard_link target {} already exists", to.display()),
                ));
            }
            guard.pending_files.insert(to.to_path_buf(), inode);
            Ok(())
        }

        fn remove_file(&self, path: &Path) -> io::Result<()> {
            let mut guard = self.inner.lock();
            guard.check_fault(FaultOp::Remove, path)?;
            guard.pending_files.remove(path).ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("remove target {} not found", path.display()),
                )
            })?;
            Ok(())
        }

        fn sync_dir(&self, dir: &Path) -> io::Result<()> {
            let mut guard = self.inner.lock();
            guard.check_fault(FaultOp::SyncDir, dir)?;
            guard.durable_files.retain(|p, _| p.parent() != Some(dir));
            let entries: Vec<(PathBuf, Arc<Mutex<MemInode>>)> = guard
                .pending_files
                .iter()
                .filter(|(p, _)| p.parent() == Some(dir))
                .map(|(p, inode)| (p.clone(), Arc::clone(inode)))
                .collect();
            for (p, inode) in entries {
                guard.durable_files.insert(p, inode);
            }
            Ok(())
        }

        fn exists(&self, path: &Path) -> bool {
            self.inner.lock().pending_files.contains_key(path)
        }
    }
}
