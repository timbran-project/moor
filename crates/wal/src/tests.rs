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

use std::{
    collections::BTreeMap,
    io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use crate::{
    Wal, WalConfig, WalError,
    format::{RECORD_HEADER_LEN, SEGMENT_HEADER_LEN, segment_file_name},
    fs::{WalFile, WalFs},
};

mod regressions;

/// In-memory filesystem with programmable short writes, write errors, and sync errors.
#[derive(Clone, Default)]
struct MemWalFs {
    inner: Arc<Mutex<MemFsState>>,
}

#[derive(Default)]
struct MemInode {
    bytes: Vec<u8>,
    synced: Vec<u8>,
}

#[derive(Default)]
struct MemFsState {
    files: BTreeMap<PathBuf, Arc<Mutex<MemInode>>>,
    synced_entries: BTreeMap<PathBuf, Arc<Mutex<MemInode>>>,
    locked: bool,
    max_write_chunk: Option<usize>,
    fail_write_after: Option<usize>,
    fail_sync_after: Option<usize>,
    fail_dir_sync: bool,
    read_calls: usize,
    write_calls: usize,
    sync_calls: usize,
}

impl MemWalFs {
    fn snapshot_files(&self) -> BTreeMap<PathBuf, Vec<u8>> {
        self.inner
            .lock()
            .unwrap()
            .files
            .iter()
            .map(|(k, v)| (k.clone(), v.lock().unwrap().bytes.clone()))
            .collect()
    }

    /// Open a fresh filesystem image with only synced directory entries and synced file bytes.
    fn power_loss(&self) -> Self {
        let state = self.inner.lock().unwrap();
        Self::from_files(
            state
                .synced_entries
                .iter()
                .map(|(path, inode)| (path.clone(), inode.lock().unwrap().synced.clone()))
                .collect(),
        )
    }

    fn from_files(files: BTreeMap<PathBuf, Vec<u8>>) -> Self {
        let files: BTreeMap<_, _> = files
            .into_iter()
            .map(|(path, bytes)| {
                let inode = MemInode {
                    synced: bytes.clone(),
                    bytes,
                };
                (path, Arc::new(Mutex::new(inode)))
            })
            .collect();
        Self {
            inner: Arc::new(Mutex::new(MemFsState {
                synced_entries: files.clone(),
                files,
                ..MemFsState::default()
            })),
        }
    }

    fn set_max_write_chunk(&self, chunk: Option<usize>) {
        self.inner.lock().unwrap().max_write_chunk = chunk;
    }

    fn fail_next_write(&self) {
        let mut s = self.inner.lock().unwrap();
        s.fail_write_after = Some(s.write_calls);
    }

    fn fail_next_sync(&self) {
        let mut s = self.inner.lock().unwrap();
        s.fail_sync_after = Some(s.sync_calls);
    }

    fn fail_next_dir_sync(&self) {
        self.inner.lock().unwrap().fail_dir_sync = true;
    }

    fn take_read_calls(&self) -> usize {
        let mut s = self.inner.lock().unwrap();
        let n = s.read_calls;
        s.read_calls = 0;
        n
    }
}

struct MemDirLock {
    inner: Arc<Mutex<MemFsState>>,
}

impl Drop for MemDirLock {
    fn drop(&mut self) {
        self.inner.lock().unwrap().locked = false;
    }
}

struct MemWalFile {
    data: Arc<Mutex<MemInode>>,
    inner: Arc<Mutex<MemFsState>>,
}

impl WalFile for MemWalFile {
    fn file_len(&self) -> io::Result<u64> {
        Ok(self.data.lock().unwrap().bytes.len() as u64)
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        self.inner.lock().unwrap().read_calls += 1;
        let data = &self.data.lock().unwrap().bytes;
        let off = offset as usize;
        if off >= data.len() {
            return Ok(0);
        }
        let n = buf.len().min(data.len() - off);
        buf[..n].copy_from_slice(&data[off..off + n]);
        Ok(n)
    }

    fn write_at(&mut self, offset: u64, buf: &[u8]) -> io::Result<usize> {
        let to_write = {
            let mut s = self.inner.lock().unwrap();
            if s.fail_write_after == Some(s.write_calls) {
                s.write_calls += 1;
                return Err(io::Error::other("injected write error"));
            }
            s.write_calls += 1;
            match s.max_write_chunk {
                Some(limit) => buf.len().min(limit),
                None => buf.len(),
            }
        };
        let data = &mut self.data.lock().unwrap().bytes;
        let off = offset as usize;
        if off + to_write > data.len() {
            data.resize(off + to_write, 0);
        }
        data[off..off + to_write].copy_from_slice(&buf[..to_write]);
        Ok(to_write)
    }

    fn sync_data(&self) -> io::Result<()> {
        let mut s = self.inner.lock().unwrap();
        if s.fail_sync_after == Some(s.sync_calls) {
            s.sync_calls += 1;
            return Err(io::Error::other("injected sync error"));
        }
        s.sync_calls += 1;
        let MemInode { bytes, synced } = &mut *self.data.lock().unwrap();
        synced.clone_from(bytes);
        Ok(())
    }

    fn set_len(&mut self, len: u64) -> io::Result<()> {
        self.data.lock().unwrap().bytes.resize(len as usize, 0);
        Ok(())
    }
}

impl WalFs for MemWalFs {
    type File = MemWalFile;
    type DirLock = MemDirLock;

    fn create_dir_all(&self, _dir: &Path) -> io::Result<()> {
        Ok(())
    }

    fn lock_dir(&self, _dir: &Path) -> io::Result<Self::DirLock> {
        let mut s = self.inner.lock().unwrap();
        if s.locked {
            return Err(io::Error::new(io::ErrorKind::WouldBlock, "already locked"));
        }
        s.locked = true;
        Ok(MemDirLock {
            inner: self.inner.clone(),
        })
    }

    fn list_dir(&self, dir: &Path) -> io::Result<Vec<PathBuf>> {
        let s = self.inner.lock().unwrap();
        Ok(s.files
            .keys()
            .filter(|path| path.parent() == Some(dir))
            .cloned()
            .collect())
    }

    fn open_read_write(&self, path: &Path, create_new: bool) -> io::Result<Self::File> {
        let mut s = self.inner.lock().unwrap();
        let data = if create_new {
            if s.files.contains_key(path) {
                return Err(io::Error::new(io::ErrorKind::AlreadyExists, "exists"));
            }
            let buf = Arc::new(Mutex::new(MemInode::default()));
            s.files.insert(path.to_path_buf(), buf.clone());
            buf
        } else {
            s.files
                .get(path)
                .cloned()
                .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "missing"))?
        };
        Ok(MemWalFile {
            data,
            inner: self.inner.clone(),
        })
    }

    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        let mut s = self.inner.lock().unwrap();
        let data = s
            .files
            .remove(from)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "missing rename src"))?;
        s.files.insert(to.to_path_buf(), data);
        Ok(())
    }

    fn remove_file(&self, path: &Path) -> io::Result<()> {
        let mut s = self.inner.lock().unwrap();
        s.files.remove(path);
        Ok(())
    }

    fn sync_dir(&self, dir: &Path) -> io::Result<()> {
        let mut state = self.inner.lock().unwrap();
        if std::mem::take(&mut state.fail_dir_sync) {
            return Err(io::Error::other("injected directory sync error"));
        }
        let MemFsState {
            files,
            synced_entries,
            ..
        } = &mut *state;
        synced_entries.retain(|path, _| path.parent() != Some(dir));
        for (path, inode) in files.iter().filter(|(path, _)| path.parent() == Some(dir)) {
            synced_entries.insert(path.clone(), Arc::clone(inode));
        }
        Ok(())
    }
}

const LOG_ID: [u8; 16] = *b"0123456789abcdef";

#[test]
fn byte_by_byte_truncation_recovers_exact_durable_prefix() {
    let fs = MemWalFs::default();
    let dir = Path::new("/wal");
    let cfg = WalConfig {
        max_segment_bytes: 512,
        ..Default::default()
    };

    let (mut wal, report) =
        Wal::open_with_fs(dir, fs.clone(), cfg, LOG_ID, 0, |_, _| Ok(())).expect("fresh open");
    assert_eq!(report.last_version, 0);

    // Record boundaries: (version, payload, segment_path, end_offset_after_commit)
    let mut expected_records: Vec<(u64, Vec<u8>)> = Vec::new();
    let payloads: Vec<Vec<u8>> = vec![
        b"tiny".to_vec(),
        vec![0xAB; 180],
        vec![0xCD; 260], // rotates into segment 2
        b"small-in-seg-2".to_vec(),
        vec![0xEF; 111],
        vec![0x42; 95],
    ];

    let mut checkpoints: Vec<(u64, usize)> = Vec::new();
    for (i, payload) in payloads.iter().enumerate() {
        let v = (i + 1) as u64;
        wal.append_batch(&[(v, payload.as_slice())]).unwrap();
        expected_records.push((v, payload.clone()));
        let files = fs.snapshot_files();
        let last_file = files.iter().next_back().unwrap();
        checkpoints.push((v, last_file.1.len()));
    }
    drop(wal);

    let full_files = fs.snapshot_files();
    assert!(full_files.len() >= 2, "expected segment rotation");
    let (last_path, last_bytes) = full_files.iter().next_back().unwrap();
    let last_path = last_path.clone();
    let last_len = last_bytes.len();

    // Determine which records live in the final segment.
    let seg2_first_ver = crate::format::parse_segment_file_name(&last_path).unwrap();
    let mut record_end_offsets = Vec::new();
    let mut cursor = SEGMENT_HEADER_LEN;
    for (v, payload) in &expected_records {
        if *v >= seg2_first_ver {
            cursor += RECORD_HEADER_LEN + payload.len();
            record_end_offsets.push((*v, cursor));
        }
    }

    // Truncate the last segment at EVERY byte offset from SEGMENT_HEADER_LEN..=last_len.
    for cut in SEGMENT_HEADER_LEN..=last_len {
        let mut truncated_files = full_files.clone();
        truncated_files.get_mut(&last_path).unwrap().truncate(cut);
        let test_fs = MemWalFs::from_files(truncated_files);

        let mut replayed = Vec::new();
        let (mut reopened, rec) = Wal::open_with_fs(dir, test_fs, cfg, LOG_ID, 0, |v, bytes| {
            replayed.push((v, bytes.to_vec()));
            Ok(())
        })
        .unwrap_or_else(|e| panic!("recovery failed at cut={cut}: {e}"));

        // Expected recovered version: all records in earlier segments plus any record in the
        // final segment whose complete end_offset <= cut.
        let expected_v = record_end_offsets
            .iter()
            .filter(|(_, end)| *end <= cut)
            .map(|(v, _)| *v)
            .max()
            .unwrap_or(seg2_first_ver - 1);

        assert_eq!(rec.last_version, expected_v, "wrong version at cut={cut}");
        assert_eq!(
            replayed,
            expected_records[..expected_v as usize],
            "payload mismatch at cut={cut}"
        );

        // Verify we can continue appending immediately after truncation recovery.
        let next_v = expected_v + 1;
        reopened.append_batch(&[(next_v, b"after-cut")]).unwrap();
        assert_eq!(reopened.last_version(), next_v);
    }
}

#[test]
fn short_writes_complete_and_write_or_sync_errors_latch_fatally() {
    let fs = MemWalFs::default();
    fs.set_max_write_chunk(Some(7)); // force tiny 7-byte short writes
    let dir = Path::new("/wal");
    let cfg = WalConfig {
        max_segment_bytes: 1024,
        ..Default::default()
    };

    let (mut wal, _) = Wal::open_with_fs(dir, fs.clone(), cfg, LOG_ID, 0, |_, _| Ok(())).unwrap();
    wal.append_batch(&[(1, b"hello-short-write-1"), (2, b"hello-short-write-2")])
        .unwrap();

    // Inject a write failure: call fails AND permanently latches the WAL.
    fs.set_max_write_chunk(None);
    fs.fail_next_write();
    assert!(matches!(
        wal.append_batch(&[(3, b"should-fail")]),
        Err(WalError::Io(_))
    ));
    assert!(matches!(
        wal.append_batch(&[(3, b"still-latched")]),
        Err(WalError::Failed(_))
    ));
    drop(wal);

    // Reopening recovers versions 1 and 2 cleanly.
    let mut replayed = Vec::new();
    let (mut wal, rec) = Wal::open_with_fs(dir, fs.clone(), cfg, LOG_ID, 0, |v, p| {
        replayed.push((v, p.to_vec()));
        Ok(())
    })
    .unwrap();
    assert_eq!(rec.last_version, 2);
    assert_eq!(replayed.len(), 2);

    // Inject a sync failure: fails AND permanently latches.
    fs.fail_next_sync();
    assert!(matches!(
        wal.append_batch(&[(3, b"sync-fails")]),
        Err(WalError::Io(_))
    ));
    assert!(matches!(wal.trim_below(2), Err(WalError::Failed(_))));
}

#[test]
fn corruption_in_non_final_segment_or_below_applied_version_fails_open() {
    let fs = MemWalFs::default();
    let dir = Path::new("/wal");
    let cfg = WalConfig {
        max_segment_bytes: 200,
        ..Default::default()
    };

    let (mut wal, _) = Wal::open_with_fs(dir, fs.clone(), cfg, LOG_ID, 0, |_, _| Ok(())).unwrap();
    for v in 1..=6u64 {
        wal.append_batch(&[(v, &[v as u8; 80])]).unwrap();
    }
    drop(wal);

    // Flip 1 bit in the first (non-final) segment payload -> MUST fail open.
    let mut files = fs.snapshot_files();
    assert!(files.len() >= 2);
    let first_path = files.keys().next().unwrap().clone();
    files.get_mut(&first_path).unwrap()[SEGMENT_HEADER_LEN + RECORD_HEADER_LEN + 5] ^= 0x01;
    let bad_fs = MemWalFs::from_files(files);
    assert!(matches!(
        Wal::open_with_fs(dir, bad_fs, cfg, LOG_ID, 0, |_, _| Ok(())),
        Err(WalError::Corruption { .. })
    ));

    // Flip 1 bit in the final segment at a version <= store_applied_version -> MUST fail open.
    let mut files = fs.snapshot_files();
    let last_path = files.keys().next_back().unwrap().clone();
    files.get_mut(&last_path).unwrap()[SEGMENT_HEADER_LEN + RECORD_HEADER_LEN + 2] ^= 0x80;
    let bad_fs = MemWalFs::from_files(files);
    assert!(matches!(
        Wal::open_with_fs(dir, bad_fs, cfg, LOG_ID, 6, |_, _| Ok(())),
        Err(WalError::Corruption { .. })
    ));
}

#[test]
fn zeroed_header_ends_the_log_on_the_last_segment() {
    let fs = MemWalFs::default();
    let dir = Path::new("/wal");
    let cfg = WalConfig {
        max_segment_bytes: 1024,
        prealloc_step_bytes: 0,
    };

    let (mut wal, _) = Wal::open_with_fs(dir, fs.clone(), cfg, LOG_ID, 0, |_, _| Ok(())).unwrap();
    wal.append_batch(&[(1, b"first"), (2, b"second")]).unwrap();
    drop(wal);

    // Append 4096 zero bytes (simulating a pre-extended segment) -> accepted cleanly.
    let mut files = fs.snapshot_files();
    let seg_path = dir.join(segment_file_name(1));
    files.get_mut(&seg_path).unwrap().extend(vec![0u8; 4096]);
    let zero_tail_fs = MemWalFs::from_files(files.clone());
    let mut replayed = Vec::new();
    let (_, rec) = Wal::open_with_fs(dir, zero_tail_fs.clone(), cfg, LOG_ID, 0, |v, p| {
        replayed.push((v, p.to_vec()));
        Ok(())
    })
    .unwrap();
    assert_eq!(rec.last_version, 2);
    assert_eq!(
        zero_tail_fs.snapshot_files()[&seg_path].len(),
        files[&seg_path].len() - 4096
    );
    assert_eq!(replayed.len(), 2);

    // Bytes after the zeroed header were never synced (an unsynced record whose later block
    // reached the disk without its first one). They are dropped with the rest of the tail.
    *files.get_mut(&seg_path).unwrap().last_mut().unwrap() = 0x55;
    let torn_fs = MemWalFs::from_files(files);
    let mut replayed = Vec::new();
    let (mut wal, rec) = Wal::open_with_fs(dir, torn_fs.clone(), cfg, LOG_ID, 0, |v, p| {
        replayed.push((v, p.to_vec()));
        Ok(())
    })
    .unwrap();
    assert_eq!(rec.last_version, 2);
    assert_eq!(rec.truncated_tail_bytes, 4096);
    assert_eq!(replayed.len(), 2);

    // The log continues from the truncation point.
    wal.append_batch(&[(3, b"third")]).unwrap();
    drop(wal);
    let mut replayed = Vec::new();
    Wal::open_with_fs(dir, torn_fs, cfg, LOG_ID, 0, |v, p| {
        replayed.push((v, p.to_vec()));
        Ok(())
    })
    .unwrap();
    assert_eq!(replayed.len(), 3);
    assert_eq!(replayed[2], (3, b"third".to_vec()));
}

#[test]
fn zero_fill_ahead_keeps_small_appends_inside_written_space() {
    let fs = MemWalFs::default();
    let dir = Path::new("/wal");
    let cfg = WalConfig {
        max_segment_bytes: 64 * 1024,
        prealloc_step_bytes: 4096,
    };
    let seg_path = dir.join(segment_file_name(1));
    let seg_len = |fs: &MemWalFs| fs.snapshot_files()[&seg_path].len();

    let (mut wal, _) = Wal::open_with_fs(dir, fs.clone(), cfg, LOG_ID, 0, |_, _| Ok(())).unwrap();
    let payload = [0xABu8; 100];

    // The first small append fills the rest of the first step with zeros.
    wal.append_batch(&[(1, &payload)]).unwrap();
    assert_eq!(seg_len(&fs), 4096);

    // Appends inside the step do not change the file length.
    let mut version = 1u64;
    while SEGMENT_HEADER_LEN + (version as usize + 1) * (RECORD_HEADER_LEN + payload.len()) <= 4096
    {
        version += 1;
        wal.append_batch(&[(version, &payload)]).unwrap();
        assert_eq!(seg_len(&fs), 4096);
    }

    // The append that crosses the step extends the file to the next one.
    version += 1;
    wal.append_batch(&[(version, &payload)]).unwrap();
    assert_eq!(seg_len(&fs), 8192);

    // A batch that is large next to the step extends the file itself and is not padded.
    let big = vec![0xCDu8; 8192];
    version += 1;
    wal.append_batch(&[(version, &big)]).unwrap();
    let after_big = seg_len(&fs);
    assert_eq!(after_big as u64, wal.total_bytes());
    drop(wal);

    // Recovery reads every record and drops the zero-filled tail; appending still works.
    let mut replayed = 0u64;
    let (mut wal, rec) = Wal::open_with_fs(dir, fs.clone(), cfg, LOG_ID, 0, |v, _| {
        replayed += 1;
        assert_eq!(v, replayed);
        Ok(())
    })
    .unwrap();
    assert_eq!(rec.last_version, version);
    assert_eq!(replayed, version);
    wal.append_batch(&[(version + 1, &payload)]).unwrap();

    drop(wal);

    // A segment that is sealed and trimmed leaves nothing behind.
    let small_cfg_fs = MemWalFs::default();
    let (mut wal2, _) =
        Wal::open_with_fs(dir, small_cfg_fs.clone(), cfg, LOG_ID, 0, |_, _| Ok(())).unwrap();
    wal2.append_batch(&[(1, &payload)]).unwrap();
    assert_eq!(seg_len(&small_cfg_fs), 4096);
    wal2.trim_below(1).unwrap();
    assert!(!small_cfg_fs.snapshot_files().contains_key(&seg_path));
}

#[test]
fn os_wal_lock_trim_tmp_cleanup_and_reopen() {
    let tmp = tempfile::tempdir().unwrap();
    let wal_dir = tmp.path().join("wal");
    std::fs::create_dir_all(&wal_dir).unwrap();
    // Plant a leftover .tmp segment file to verify cleanup on open.
    std::fs::write(wal_dir.join("00000000000000000001.wal.tmp"), b"stale").unwrap();

    let cfg = WalConfig {
        max_segment_bytes: 256,
        ..Default::default()
    };
    let (mut wal, rec) = Wal::open(&wal_dir, cfg, LOG_ID, 0, |_, _| Ok(())).unwrap();
    assert_eq!(rec.last_version, 0);
    assert!(!wal_dir.join("00000000000000000001.wal.tmp").exists());

    // Second concurrent open on the same directory must fail on LOCK.
    assert!(Wal::open(&wal_dir, cfg, LOG_ID, 0, |_, _| Ok(())).is_err());

    for v in 1..=10u64 {
        wal.append_batch(&[(v, &[v as u8; 100])]).unwrap();
    }
    assert!(wal.segment_count() >= 3);

    // Trim through version 7 -> deletes earlier segments, retains >= 8.
    let deleted = wal.trim_below(7).unwrap();
    assert!(deleted >= 1);
    drop(wal);

    // Reopen with store_applied_version = 7 -> replays exactly 8, 9, 10.
    let mut replayed = Vec::new();
    let (wal, rec) = Wal::open(&wal_dir, cfg, LOG_ID, 7, |v, p| {
        replayed.push((v, p.to_vec()));
        Ok(())
    })
    .unwrap();
    assert_eq!(rec.last_version, 10);
    assert_eq!(rec.replayed_records, 3);
    assert_eq!(
        replayed.iter().map(|(v, _)| *v).collect::<Vec<_>>(),
        vec![8, 9, 10]
    );

    // Wrong log_id is rejected.
    drop(wal);
    let wrong_id = *b"fedcba9876543210";
    assert!(matches!(
        Wal::open(&wal_dir, cfg, wrong_id, 7, |_, _| Ok(())),
        Err(WalError::LogIdMismatch { .. })
    ));

    // Reopen with store_applied_version = 10 and trim everything -> clean empty WAL at 10.
    let (mut wal, _) = Wal::open(&wal_dir, cfg, LOG_ID, 10, |_, _| Ok(())).unwrap();
    wal.trim_below(10).unwrap();
    assert_eq!(wal.segment_count(), 0);
    wal.append_batch(&[(11, b"version-11")]).unwrap();
    drop(wal);

    let mut after_empty = Vec::new();
    let (_, rec) = Wal::open(&wal_dir, cfg, LOG_ID, 10, |v, p| {
        after_empty.push((v, p.to_vec()));
        Ok(())
    })
    .unwrap();
    assert_eq!(rec.last_version, 11);
    assert_eq!(after_empty, vec![(11, b"version-11".to_vec())]);
}

#[test]
fn crash_during_segment_rotation_windows_recovers_cleanly() {
    use crate::format::SegmentHeader;
    use crate::fs::write_all_at;

    let dir = Path::new("/wal-rotate-crash");
    let fs = MemWalFs::default();
    // Choose a threshold so 2 records fill segment 1 and seal it cleanly.
    let cfg = WalConfig {
        max_segment_bytes: (SEGMENT_HEADER_LEN + 2 * (RECORD_HEADER_LEN + 40)) as u64,
        ..Default::default()
    };

    // Window A: crash right after sealing segment 1 (SegmentEnd synced) and BEFORE segment 2 exists.
    {
        let (mut wal, _) =
            Wal::open_with_fs(dir, fs.clone(), cfg, LOG_ID, 0, |_, _| Ok(())).unwrap();
        wal.append_batch(&[(1, &[0x11; 40]), (2, &[0x22; 40])])
            .unwrap();
        // Segment 1 is now sealed; no segment 2 has been created yet.
        assert_eq!(wal.segment_count(), 1);
    }

    let mut replayed = Vec::new();
    let (mut wal, rec) = Wal::open_with_fs(dir, fs.clone(), cfg, LOG_ID, 0, |v, p| {
        replayed.push((v, p.to_vec()));
        Ok(())
    })
    .unwrap();
    assert_eq!(rec.last_version, 2);
    assert_eq!(rec.replayed_records, 2);
    assert_eq!(replayed, vec![(1, vec![0x11; 40]), (2, vec![0x22; 40])]);

    // Continuing after recovery creates segment 2 with contiguous prev_last_version=2, first_version=3.
    wal.append_batch(&[(3, &[0x33; 40])]).unwrap();
    assert_eq!(wal.segment_count(), 2);
    drop(wal);

    // Window B: crash mid-rotation with a sealed segment 1 + partial `.tmp` file for segment 2.
    let fs_b = MemWalFs::default();
    {
        let (mut wal, _) =
            Wal::open_with_fs(dir, fs_b.clone(), cfg, LOG_ID, 0, |_, _| Ok(())).unwrap();
        wal.append_batch(&[(1, &[0x11; 40]), (2, &[0x22; 40])])
            .unwrap();
    }
    // Simulate a half-written temp file for segment 3 left behind by a crash before rename.
    let tmp_seg = dir.join("00000000000000000003.wal.tmp");
    {
        let mut f = fs_b.open_read_write(&tmp_seg, true).unwrap();
        write_all_at(&mut f, 0, b"partial-seg-hdr").unwrap();
    }
    let mut replayed_b = Vec::new();
    let (mut wal_b, rec_b) = Wal::open_with_fs(dir, fs_b.clone(), cfg, LOG_ID, 0, |v, p| {
        replayed_b.push((v, p.to_vec()));
        Ok(())
    })
    .unwrap();
    assert_eq!(rec_b.last_version, 2);
    assert_eq!(replayed_b.len(), 2);
    // Temp file must have been cleaned up.
    assert!(!fs_b.list_dir(dir).unwrap().contains(&tmp_seg));
    wal_b.append_batch(&[(3, &[0x33; 40])]).unwrap();
    drop(wal_b);

    // Window C: crash immediately AFTER rename of a newly created empty segment 2 (64-byte header only)
    // before the first record of segment 2 is written.
    let fs_c = MemWalFs::default();
    {
        let (mut wal, _) =
            Wal::open_with_fs(dir, fs_c.clone(), cfg, LOG_ID, 0, |_, _| Ok(())).unwrap();
        wal.append_batch(&[(1, &[0x11; 40]), (2, &[0x22; 40])])
            .unwrap();
    }
    let empty_seg2 = dir.join(segment_file_name(3));
    {
        let mut f = fs_c.open_read_write(&empty_seg2, true).unwrap();
        let hdr = SegmentHeader::new(LOG_ID, 3, 2).encode();
        write_all_at(&mut f, 0, &hdr).unwrap();
        f.sync_data().unwrap();
    }
    let mut replayed_c = Vec::new();
    let (mut wal_c, rec_c) = Wal::open_with_fs(dir, fs_c.clone(), cfg, LOG_ID, 0, |v, p| {
        replayed_c.push((v, p.to_vec()));
        Ok(())
    })
    .unwrap();
    assert_eq!(rec_c.last_version, 2);
    assert_eq!(replayed_c.len(), 2);
    wal_c.append_batch(&[(3, &[0x33; 40])]).unwrap();
    drop(wal_c);

    // Final reopen verifies all 3 records across both segments are intact.
    let mut final_records = Vec::new();
    let (_, final_rec) = Wal::open_with_fs(dir, fs_c, cfg, LOG_ID, 0, |v, p| {
        final_records.push((v, p.to_vec()));
        Ok(())
    })
    .unwrap();
    assert_eq!(final_rec.last_version, 3);
    assert_eq!(final_records.len(), 3);
}

#[test]
fn record_header_supports_payloads_above_256_mib() {
    use crate::format::{HeaderDecode, MAX_RECORD_PAYLOAD_BYTES, RecordHeader, RecordKind};

    assert_eq!(MAX_RECORD_PAYLOAD_BYTES, u32::MAX);
    let large_len: u32 = 512 * 1024 * 1024; // 512 MiB (e.g. full-world single-tx import)
    let hdr = RecordHeader {
        kind: RecordKind::Commit,
        payload_len: large_len,
        version: 1,
        payload_crc32: 0xDEAD_BEEF,
    };
    let encoded = hdr.encode();
    assert_eq!(RecordHeader::decode(&encoded), HeaderDecode::Header(hdr));
}

#[test]
fn append_batch_unsynced_and_sync_batches_durability_and_latches_sync_errors() {
    let dir = Path::new("/wal-unsynced");
    let fs = MemWalFs::default();
    let cfg = WalConfig {
        max_segment_bytes: 4096,
        ..Default::default()
    };

    let (mut wal, _) = Wal::open_with_fs(dir, fs.clone(), cfg, LOG_ID, 0, |_, _| Ok(())).unwrap();
    wal.append_batch_unsynced(&[(1, b"first")]).unwrap();
    wal.append_batch_unsynced(&[(2, b"second")]).unwrap();
    wal.sync().unwrap();
    // Second sync with no new writes is a clean no-op.
    wal.sync().unwrap();

    // Inject sync failure: next sync must return Io and latch fatally.
    fs.fail_next_sync();
    wal.append_batch_unsynced(&[(3, b"third")]).unwrap();
    assert!(matches!(wal.sync(), Err(WalError::Io(_))));
    assert!(matches!(
        wal.append_batch_unsynced(&[(4, b"fourth")]),
        Err(WalError::Failed(_))
    ));
}

#[test]
fn buffered_recovery_reads_coalesce_small_records_and_read_large_directly() {
    let dir = Path::new("/wal-buf-recover");
    let fs = MemWalFs::default();
    let cfg = WalConfig {
        max_segment_bytes: 4 * 1024 * 1024,
        prealloc_step_bytes: 0,
    };

    let (mut wal, _) = Wal::open_with_fs(dir, fs.clone(), cfg, LOG_ID, 0, |_, _| Ok(())).unwrap();
    let small = vec![0xABu8; 150];
    for v in 1..=500u64 {
        wal.append_batch_unsynced(&[(v, small.as_slice())]).unwrap();
    }
    let large = vec![0xCDu8; 128 * 1024];
    wal.append_batch(&[(501, large.as_slice())]).unwrap();
    drop(wal);

    let _ = fs.take_read_calls();
    let mut replayed = Vec::new();
    let (_, report) = Wal::open_with_fs(dir, fs.clone(), cfg, LOG_ID, 0, |v, p| {
        replayed.push((v, p.len(), p[0]));
        Ok(())
    })
    .unwrap();
    let reads = fs.take_read_calls();

    assert_eq!(report.last_version, 501);
    assert_eq!(report.replayed_records, 501);
    assert_eq!(replayed.len(), 501);
    assert_eq!(replayed[0], (1, 150, 0xAB));
    assert_eq!(replayed[500], (501, 128 * 1024, 0xCD));
    // 500 small records (~87 KiB) + 1 large record (128 KiB) must read in a handful of buffered
    // reads rather than 1,002 individual per-header/per-payload reads.
    assert!(
        reads <= 16,
        "expected <= 16 buffered read calls for 501 records, got {reads}"
    );
}

#[test]
fn oversized_singleton_record_bypasses_write_buf_and_recovers() {
    let dir = Path::new("/wal-direct-large");
    let fs = MemWalFs::default();
    let cfg = WalConfig {
        max_segment_bytes: 4 * 1024 * 1024,
        prealloc_step_bytes: 0,
    };

    let (mut wal, _) = Wal::open_with_fs(dir, fs.clone(), cfg, LOG_ID, 0, |_, _| Ok(())).unwrap();
    let big: Vec<u8> = (0..(512 * 1024)).map(|i| (i % 251) as u8).collect();
    wal.append_batch(&[(1, big.as_slice())]).unwrap();

    // Direct write path must never copy the 512 KiB payload into `write_buf`.
    assert!(
        wal.write_buf_capacity() < 256 * 1024,
        "write_buf should not allocate for oversized singletons (cap={})",
        wal.write_buf_capacity()
    );
    drop(wal);

    let mut got = Vec::new();
    let (_, report) = Wal::open_with_fs(dir, fs, cfg, LOG_ID, 0, |v, p| {
        got.push((v, p.to_vec()));
        Ok(())
    })
    .unwrap();
    assert_eq!(report.last_version, 1);
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].0, 1);
    assert_eq!(got[0].1, big);
}

#[test]
fn progressive_preallocation_starts_small_and_grows_with_active_segment() {
    let dir = Path::new("/wal-prog-prealloc");
    let fs = MemWalFs::default();
    let cfg = WalConfig::default(); // max_segment=64 MiB, prealloc_step=1 MiB

    let (mut wal, _) = Wal::open_with_fs(dir, fs.clone(), cfg, LOG_ID, 0, |_, _| Ok(())).unwrap();
    let payload = [0x5Au8; 187];

    // First small append on a fresh segment preallocates only 64 KiB, not a full 1 MiB.
    wal.append_batch(&[(1, &payload)]).unwrap();
    assert_eq!(wal.total_bytes(), 64 * 1024);

    // Writing past 64 KiB steps up to 128 KiB, then 256 KiB past 128 KiB.
    let mut ver = 2u64;
    while wal.total_bytes() == 64 * 1024 {
        wal.append_batch_unsynced(&[(ver, &payload)]).unwrap();
        ver += 1;
    }
    assert_eq!(wal.total_bytes(), 128 * 1024);

    while wal.total_bytes() == 128 * 1024 {
        wal.append_batch_unsynced(&[(ver, &payload)]).unwrap();
        ver += 1;
    }
    assert_eq!(wal.total_bytes(), 256 * 1024);
    wal.sync().unwrap();
    drop(wal);

    // Reopen must replay every committed record cleanly with zero torn tail.
    let mut count = 0u64;
    let (_, report) = Wal::open_with_fs(dir, fs, cfg, LOG_ID, 0, |_, _| {
        count += 1;
        Ok(())
    })
    .unwrap();
    assert_eq!(report.last_version, ver - 1);
    assert_eq!(count, ver - 1);
    assert_eq!(report.truncated_tail_bytes, 0);
}
