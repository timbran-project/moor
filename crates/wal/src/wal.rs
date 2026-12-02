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
    io,
    path::{Path, PathBuf},
};

use thiserror::Error;

use crate::{
    format::{
        HeaderDecode, RECORD_HEADER_LEN, RecordHeader, RecordKind, SEGMENT_HEADER_LEN,
        SegmentHeader, is_temp_segment_file, parse_segment_file_name, segment_file_name,
        segment_tmp_file_name,
    },
    fs::{OsWalFs, WalFile, WalFs, read_exact_or_eof, write_all_at},
};

pub const DEFAULT_MAX_SEGMENT_BYTES: u64 = 64 * 1024 * 1024; // 64 MiB
pub const DEFAULT_PREALLOC_STEP_BYTES: u64 = 1024 * 1024; // 1 MiB

/// Batches at least this large extend the file themselves, so zero-filling ahead of them would
/// only add writes.
const PREALLOC_MAX_BATCH_DIVISOR: u64 = 4;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct WalConfig {
    /// Target maximum byte size of a single segment before rotating.
    /// A single record larger than this still fits whole in one segment and rotates afterward.
    pub max_segment_bytes: u64,
    /// Zero-fill the active segment this far ahead of the write position, in steps of this size.
    ///
    /// A sync of a write into space that is already allocated and written does not have to
    /// update file metadata, which makes each sync faster and cheaper. `0` turns this off.
    /// The zero-filled tail never extends past `max_segment_bytes`.
    pub prealloc_step_bytes: u64,
}

impl Default for WalConfig {
    fn default() -> Self {
        Self {
            max_segment_bytes: DEFAULT_MAX_SEGMENT_BYTES,
            prealloc_step_bytes: DEFAULT_PREALLOC_STEP_BYTES,
        }
    }
}

#[derive(Debug, Error)]
pub enum WalError {
    #[error("WAL I/O error: {0}")]
    Io(#[from] io::Error),

    #[error("WAL corruption in {path}: {detail}")]
    Corruption { path: PathBuf, detail: String },

    #[error("WAL version error: {0}")]
    Version(String),

    #[error("WAL log_id mismatch in {path}")]
    LogIdMismatch { path: PathBuf },

    #[error("WAL is permanently failed after a previous I/O error: {0}")]
    Failed(String),

    #[error("WAL replay visitor failed at version {version}: {detail}")]
    Replay { version: u64, detail: String },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RecoveryReport {
    /// Highest valid commit version present in the WAL (or `store_applied_version` if empty).
    pub last_version: u64,
    /// Number of commit records replayed above `store_applied_version`.
    pub replayed_records: u64,
    /// Number of trailing bytes truncated from a torn tail on the final segment.
    pub truncated_tail_bytes: u64,
    /// Number of valid segments retained on disk after open.
    pub segment_count: usize,
}

struct SealedSegment {
    last_version: u64,
    path: PathBuf,
    size_bytes: u64,
}

struct ActiveSegment<F: WalFile> {
    last_version: u64,
    has_records: bool,
    path: PathBuf,
    file: F,
    write_offset: u64,
    /// End of the zero-filled region after `write_offset`. Equal to `write_offset` when there
    /// is none.
    zeroed_until: u64,
}

/// Single-appender, segment-based write-ahead log (bytes in, bytes out).
///
/// Designed to be owned exclusively by one writer thread. Every `append_batch` packs all
/// provided records into one contiguous buffer, writes it, and calls `sync_data()` once.
/// Any write or sync failure permanently latches `failed`, preventing further appends.
pub struct Wal<FS: WalFs = OsWalFs> {
    dir: PathBuf,
    fs: FS,
    _dir_lock: FS::DirLock,
    config: WalConfig,
    log_id: [u8; 16],
    last_version: u64,
    sealed_segments: Vec<SealedSegment>,
    active: Option<ActiveSegment<FS::File>>,
    write_buf: Vec<u8>,
    has_unsynced_writes: bool,
    failed: Option<String>,
}

impl Wal<OsWalFs> {
    /// Open or create a WAL in `dir` backed by the real OS filesystem.
    pub fn open<V>(
        dir: impl AsRef<Path>,
        config: WalConfig,
        expected_log_id: [u8; 16],
        store_applied_version: u64,
        visitor: V,
    ) -> Result<(Self, RecoveryReport), WalError>
    where
        V: FnMut(u64, &[u8]) -> Result<(), String>,
    {
        Self::open_with_fs(
            dir,
            OsWalFs,
            config,
            expected_log_id,
            store_applied_version,
            visitor,
        )
    }
}

impl<FS: WalFs> Wal<FS> {
    /// Open or create a WAL in `dir` using a custom [`WalFs`] (e.g. for fault injection).
    ///
    /// Scans all existing segments in version order, enforces strict contiguity and CRC32
    /// integrity, truncates a torn tail on the final segment only, and invokes `visitor` for
    /// every complete commit record with `version > store_applied_version`.
    pub fn open_with_fs<V>(
        dir: impl AsRef<Path>,
        fs: FS,
        config: WalConfig,
        expected_log_id: [u8; 16],
        store_applied_version: u64,
        mut visitor: V,
    ) -> Result<(Self, RecoveryReport), WalError>
    where
        V: FnMut(u64, &[u8]) -> Result<(), String>,
    {
        let dir = dir.as_ref().to_path_buf();
        fs.create_dir_all(&dir)?;
        let dir_lock = fs.lock_dir(&dir)?;

        let entries = fs.list_dir(&dir)?;
        let mut removed_tmp = false;
        let mut segment_files: Vec<(u64, PathBuf)> = Vec::new();
        for path in entries {
            if is_temp_segment_file(&path) {
                fs.remove_file(&path)?;
                removed_tmp = true;
            } else if let Some(first_ver) = parse_segment_file_name(&path) {
                segment_files.push((first_ver, path));
            }
        }
        if removed_tmp {
            fs.sync_dir(&dir)?;
        }
        segment_files.sort_by_key(|(first_ver, _)| *first_ver);

        let mut sealed_segments = Vec::new();
        let mut active: Option<ActiveSegment<FS::File>> = None;
        let mut last_version = store_applied_version;
        let mut expected_replay_version = store_applied_version + 1;
        let mut replayed_records = 0u64;
        let mut truncated_tail_bytes = 0u64;
        let mut prev_seg_last_version: Option<u64> = None;

        let total_segments = segment_files.len();
        for (idx, (filename_first_ver, path)) in segment_files.into_iter().enumerate() {
            let is_last = idx + 1 == total_segments;
            let mut file = fs.open_read_write(&path, false)?;
            let file_len = file.file_len()?;

            if file_len < SEGMENT_HEADER_LEN as u64 {
                return Err(WalError::Corruption {
                    path,
                    detail: format!(
                        "segment file shorter than {SEGMENT_HEADER_LEN}-byte header ({file_len} bytes)"
                    ),
                });
            }

            let mut hdr_bytes = [0u8; SEGMENT_HEADER_LEN];
            let read_n = read_exact_or_eof(&file, 0, &mut hdr_bytes)?;
            if read_n != SEGMENT_HEADER_LEN {
                return Err(WalError::Corruption {
                    path,
                    detail: "short read on segment header".to_string(),
                });
            }
            let seg_hdr =
                SegmentHeader::decode(&hdr_bytes).map_err(|detail| WalError::Corruption {
                    path: path.clone(),
                    detail,
                })?;
            if seg_hdr.log_id != expected_log_id {
                return Err(WalError::LogIdMismatch { path });
            }
            if seg_hdr.first_version != filename_first_ver {
                return Err(WalError::Corruption {
                    path,
                    detail: format!(
                        "segment filename first_version {filename_first_ver} != header first_version {}",
                        seg_hdr.first_version
                    ),
                });
            }
            if let Some(prev_last) = prev_seg_last_version
                && (seg_hdr.prev_last_version != prev_last
                    || seg_hdr.first_version != prev_last + 1)
            {
                return Err(WalError::Corruption {
                    path,
                    detail: format!(
                        "segment discontinuity: previous ended at {prev_last}, this starts at {} (prev_last={})",
                        seg_hdr.first_version, seg_hdr.prev_last_version
                    ),
                });
            }

            let mut offset = SEGMENT_HEADER_LEN as u64;
            let mut seg_last_version = seg_hdr.prev_last_version;
            let mut seg_has_records = false;
            let mut seg_sealed = false;

            while offset < file_len {
                let mut rec_hdr_bytes = [0u8; RECORD_HEADER_LEN];
                let n = read_exact_or_eof(&file, offset, &mut rec_hdr_bytes)?;
                if n < RECORD_HEADER_LEN {
                    if is_last {
                        // Torn header on final segment -> truncate tail cleanly.
                        truncated_tail_bytes += file_len - offset;
                        file.set_len(offset)?;
                        file.sync_data()?;
                        break;
                    }
                    return Err(WalError::Corruption {
                        path,
                        detail: format!("truncated record header at offset {offset}"),
                    });
                }

                match RecordHeader::decode(&rec_hdr_bytes) {
                    HeaderDecode::ZeroEnd => {
                        if !is_last {
                            return Err(WalError::Corruption {
                                path,
                                detail: format!(
                                    "unexpected zeroed header in non-final segment at offset {offset}"
                                ),
                            });
                        }
                        // A zeroed header ends the log. Everything before it was synced in
                        // order, so anything after it was never reported durable: it is either
                        // the zero-filled tail, or blocks of unsynced records that reached the
                        // disk without the blocks before them.
                        truncated_tail_bytes += file_len - offset;
                        file.set_len(offset)?;
                        file.sync_data()?;
                        break;
                    }
                    HeaderDecode::Corrupt => {
                        if is_last {
                            truncated_tail_bytes += file_len - offset;
                            file.set_len(offset)?;
                            file.sync_data()?;
                            break;
                        }
                        return Err(WalError::Corruption {
                            path,
                            detail: format!("corrupt record header at offset {offset}"),
                        });
                    }
                    HeaderDecode::Header(rec_hdr) => match rec_hdr.kind {
                        RecordKind::SegmentEnd => {
                            if rec_hdr.version != seg_last_version {
                                return Err(WalError::Corruption {
                                    path,
                                    detail: format!(
                                        "SegmentEnd version {} != last commit version {seg_last_version}",
                                        rec_hdr.version
                                    ),
                                });
                            }
                            offset += RECORD_HEADER_LEN as u64;
                            if offset < file_len {
                                if is_last {
                                    verify_all_zeros(&file, offset, file_len, &path)?;
                                    truncated_tail_bytes += file_len - offset;
                                    file.set_len(offset)?;
                                    file.sync_data()?;
                                } else {
                                    return Err(WalError::Corruption {
                                        path,
                                        detail: format!(
                                            "trailing bytes after SegmentEnd at offset {offset} (len {file_len})"
                                        ),
                                    });
                                }
                            }
                            seg_sealed = true;
                            break;
                        }
                        RecordKind::Commit => {
                            let expected_ver = if seg_has_records {
                                seg_last_version + 1
                            } else {
                                seg_hdr.first_version
                            };
                            if rec_hdr.version != expected_ver {
                                return Err(WalError::Corruption {
                                    path,
                                    detail: format!(
                                        "commit version {} != expected {expected_ver} at offset {offset}",
                                        rec_hdr.version
                                    ),
                                });
                            }

                            let payload_len = rec_hdr.payload_len as usize;
                            let payload_offset = offset + RECORD_HEADER_LEN as u64;
                            let end_offset = payload_offset + payload_len as u64;
                            if end_offset > file_len {
                                if is_last {
                                    truncated_tail_bytes += file_len - offset;
                                    file.set_len(offset)?;
                                    file.sync_data()?;
                                    break;
                                }
                                return Err(WalError::Corruption {
                                    path,
                                    detail: format!(
                                        "truncated payload at offset {offset} (need {payload_len} bytes, file ends at {file_len})"
                                    ),
                                });
                            }

                            let mut payload = vec![0u8; payload_len];
                            let read_payload =
                                read_exact_or_eof(&file, payload_offset, &mut payload)?;
                            if read_payload != payload_len {
                                if is_last {
                                    truncated_tail_bytes += file_len - offset;
                                    file.set_len(offset)?;
                                    file.sync_data()?;
                                    break;
                                }
                                return Err(WalError::Corruption {
                                    path,
                                    detail: format!("short read on payload at offset {offset}"),
                                });
                            }

                            let actual_crc = crc32fast::hash(&payload);
                            if actual_crc != rec_hdr.payload_crc32 {
                                if is_last {
                                    truncated_tail_bytes += file_len - offset;
                                    file.set_len(offset)?;
                                    file.sync_data()?;
                                    break;
                                }
                                return Err(WalError::Corruption {
                                    path,
                                    detail: format!(
                                        "payload checksum mismatch at version {} (expected {:#x}, got {actual_crc:#x})",
                                        rec_hdr.version, rec_hdr.payload_crc32
                                    ),
                                });
                            }

                            offset = end_offset;
                            seg_last_version = rec_hdr.version;
                            seg_has_records = true;
                            if rec_hdr.version > last_version {
                                last_version = rec_hdr.version;
                            }

                            if rec_hdr.version > store_applied_version {
                                if rec_hdr.version != expected_replay_version {
                                    return Err(WalError::Corruption {
                                        path,
                                        detail: format!(
                                            "gap between store applied_version {store_applied_version} and WAL record {} (expected {expected_replay_version})",
                                            rec_hdr.version
                                        ),
                                    });
                                }
                                visitor(rec_hdr.version, &payload).map_err(|detail| {
                                    WalError::Replay {
                                        version: rec_hdr.version,
                                        detail,
                                    }
                                })?;
                                expected_replay_version += 1;
                                replayed_records += 1;
                            }
                        }
                    },
                }
            }

            if seg_has_records {
                if is_last && truncated_tail_bytes > 0 && seg_last_version < store_applied_version {
                    return Err(WalError::Corruption {
                        path,
                        detail: format!(
                            "corrupt record at or below store_applied_version {store_applied_version} (last valid version {seg_last_version})"
                        ),
                    });
                }
                prev_seg_last_version = Some(seg_last_version);
            } else if is_last {
                if truncated_tail_bytes > 0 && seg_hdr.first_version <= store_applied_version {
                    return Err(WalError::Corruption {
                        path,
                        detail: format!(
                            "corrupt first record at version {} <= store_applied_version {store_applied_version}",
                            seg_hdr.first_version
                        ),
                    });
                }
                prev_seg_last_version = Some(seg_hdr.prev_last_version);
            } else {
                return Err(WalError::Corruption {
                    path,
                    detail: "empty non-final WAL segment".to_string(),
                });
            }

            if is_last && !seg_sealed {
                active = Some(ActiveSegment {
                    last_version: seg_last_version,
                    has_records: seg_has_records,
                    path,
                    file,
                    write_offset: offset,
                    zeroed_until: offset,
                });
            } else {
                sealed_segments.push(SealedSegment {
                    last_version: seg_last_version,
                    path,
                    size_bytes: offset,
                });
            }
        }

        let segment_count = sealed_segments.len() + usize::from(active.is_some());
        let report = RecoveryReport {
            last_version,
            replayed_records,
            truncated_tail_bytes,
            segment_count,
        };

        Ok((
            Self {
                dir,
                fs,
                _dir_lock: dir_lock,
                config,
                log_id: expected_log_id,
                last_version,
                sealed_segments,
                active,
                write_buf: Vec::new(),
                has_unsynced_writes: false,
                failed: None,
            },
            report,
        ))
    }

    pub fn last_version(&self) -> u64 {
        self.last_version
    }

    pub fn log_id(&self) -> [u8; 16] {
        self.log_id
    }

    pub fn segment_count(&self) -> usize {
        self.sealed_segments.len() + usize::from(self.active.is_some())
    }

    pub fn total_bytes(&self) -> u64 {
        let sealed: u64 = self.sealed_segments.iter().map(|s| s.size_bytes).sum();
        let active = self.active.as_ref().map_or(0, |a| a.write_offset);
        sealed.saturating_add(active)
    }

    /// Append a contiguous batch of `(version, payload)` commit records in one write + `sync_data`.
    ///
    /// Returns the total framed bytes written (including headers).
    /// Any write or sync error permanently latches the WAL into a failed state.
    pub fn append_batch(&mut self, records: &[(u64, &[u8])]) -> Result<u64, WalError> {
        let written = self.append_batch_unsynced(records)?;
        self.sync()?;
        Ok(written)
    }

    /// Append a contiguous batch of `(version, payload)` commit records to the active segment
    /// without calling `sync_data` on the active segment yet.
    ///
    /// Call [`Wal::sync`] before treating these records as durable or advancing any backing-store
    /// apply frontier. Any I/O error permanently latches the WAL into a failed state.
    pub fn append_batch_unsynced(&mut self, records: &[(u64, &[u8])]) -> Result<u64, WalError> {
        if let Some(ref msg) = self.failed {
            return Err(WalError::Failed(msg.clone()));
        }
        if records.is_empty() {
            return Ok(0);
        }

        // Validate contiguous monotonic versions before touching disk.
        let mut batch_bytes = 0usize;
        for (expected, &(version, payload)) in (self.last_version + 1..).zip(records.iter()) {
            if version != expected {
                return Err(WalError::Version(format!(
                    "expected next WAL version {expected}, got {version}"
                )));
            }
            // Validate payload size up front.
            let _ = RecordHeader::commit(version, payload).map_err(WalError::Version)?;
            batch_bytes = batch_bytes
                .checked_add(RECORD_HEADER_LEN + payload.len())
                .ok_or_else(|| WalError::Version("WAL batch byte size overflow".to_string()))?;
        }

        // Rotate BEFORE writing if the current segment already has records and adding this batch
        // would push it past `max_segment_bytes`.
        let should_rotate_before = self.active.as_ref().is_some_and(|a| {
            a.has_records
                && a.write_offset.saturating_add(batch_bytes as u64) > self.config.max_segment_bytes
        });
        if should_rotate_before {
            self.seal_active_segment()?;
        }

        if self.active.is_none() {
            let first_version = records[0].0;
            self.open_new_segment(first_version, self.last_version)?;
        }

        self.write_buf.clear();
        self.write_buf.reserve(batch_bytes);
        for &(version, payload) in records {
            let hdr = RecordHeader::commit(version, payload).map_err(WalError::Version)?;
            self.write_buf.extend_from_slice(&hdr.encode());
            self.write_buf.extend_from_slice(payload);
        }

        let active = self.active.as_mut().expect("active segment opened");
        if let Err(err) = write_all_at(&mut active.file, active.write_offset, &self.write_buf) {
            let msg = err.to_string();
            self.failed = Some(msg);
            return Err(WalError::Io(err));
        }

        let new_last = records.last().expect("non-empty").0;
        let batch_len = self.write_buf.len() as u64;
        active.write_offset += batch_len;
        active.zeroed_until = active.zeroed_until.max(active.write_offset);
        active.last_version = new_last;
        active.has_records = true;
        self.last_version = new_last;
        self.has_unsynced_writes = true;

        let written = self.write_buf.len() as u64;

        // If this write filled (or exceeded) max_segment_bytes, seal it now (which syncs it)
        // so future trims can unlink it immediately once applied.
        if active.write_offset >= self.config.max_segment_bytes {
            self.seal_active_segment()?;
            self.has_unsynced_writes = false;
        } else {
            self.zero_fill_ahead(batch_len)?;
        }

        Ok(written)
    }

    /// Flush any unsynced writes on the active segment via `sync_data`.
    ///
    /// Any sync error permanently latches the WAL into a failed state.
    pub fn sync(&mut self) -> Result<(), WalError> {
        if let Some(ref msg) = self.failed {
            return Err(WalError::Failed(msg.clone()));
        }
        if !self.has_unsynced_writes {
            return Ok(());
        }
        if let Some(ref active) = self.active
            && let Err(err) = active.file.sync_data()
        {
            let msg = err.to_string();
            self.failed = Some(msg);
            return Err(WalError::Io(err));
        }
        self.has_unsynced_writes = false;
        Ok(())
    }

    /// Delete all WAL segments whose highest commit version is `<= through_version`.
    ///
    /// Returns the number of deleted segment files.
    pub fn trim_below(&mut self, through_version: u64) -> Result<usize, WalError> {
        if let Some(ref msg) = self.failed {
            return Err(WalError::Failed(msg.clone()));
        }

        // If the active segment contains only records <= through_version and has records, seal it
        // so it can be reclaimed too (keeps disk usage flat after an apply catches up).
        if self
            .active
            .as_ref()
            .is_some_and(|a| a.has_records && a.last_version <= through_version)
        {
            self.seal_active_segment()?;
        }

        let mut deleted = 0usize;
        let mut keep = Vec::with_capacity(self.sealed_segments.len());
        for seg in self.sealed_segments.drain(..) {
            if seg.last_version <= through_version {
                if let Err(err) = self.fs.remove_file(&seg.path) {
                    let msg = err.to_string();
                    self.failed = Some(msg);
                    return Err(WalError::Io(err));
                }
                deleted += 1;
            } else {
                keep.push(seg);
            }
        }
        self.sealed_segments = keep;

        if deleted > 0
            && let Err(err) = self.fs.sync_dir(&self.dir)
        {
            let msg = err.to_string();
            self.failed = Some(msg);
            return Err(WalError::Io(err));
        }

        Ok(deleted)
    }

    /// Zero-fill the next step of the active segment once the write position has used up the
    /// previous one. The next `sync` makes the new length durable along with the records.
    fn zero_fill_ahead(&mut self, batch_len: u64) -> Result<(), WalError> {
        let step = self.config.prealloc_step_bytes;
        if step == 0 || batch_len >= step / PREALLOC_MAX_BATCH_DIVISOR {
            return Ok(());
        }
        let Some(active) = self.active.as_mut() else {
            return Ok(());
        };
        if active.write_offset < active.zeroed_until {
            return Ok(());
        }
        let target = (active.write_offset / step + 1)
            .saturating_mul(step)
            .min(self.config.max_segment_bytes);
        if target <= active.write_offset {
            return Ok(());
        }

        // One page per write. A larger write makes the page cache hold the range as one large
        // folio, and every later small write is then accounted to the process as a write of the
        // whole folio, which makes its I/O counters useless.
        static ZEROS: [u8; 4096] = [0u8; 4096];
        let mut offset = active.write_offset;
        while offset < target {
            let len = ((target - offset) as usize).min(ZEROS.len());
            if let Err(err) = write_all_at(&mut active.file, offset, &ZEROS[..len]) {
                self.failed = Some(err.to_string());
                return Err(WalError::Io(err));
            }
            offset += len as u64;
        }
        active.zeroed_until = target;
        self.has_unsynced_writes = true;
        Ok(())
    }

    fn seal_active_segment(&mut self) -> Result<(), WalError> {
        let Some(mut active) = self.active.take() else {
            return Ok(());
        };
        let end_hdr = RecordHeader::segment_end(active.last_version).encode();
        let res = write_all_at(&mut active.file, active.write_offset, &end_hdr).and_then(|()| {
            let final_len = active.write_offset + RECORD_HEADER_LEN as u64;
            active.file.set_len(final_len)?;
            active.file.sync_data()?;
            Ok(final_len)
        });
        match res {
            Ok(final_len) => {
                self.sealed_segments.push(SealedSegment {
                    last_version: active.last_version,
                    path: active.path,
                    size_bytes: final_len,
                });
                Ok(())
            }
            Err(err) => {
                let msg = err.to_string();
                self.failed = Some(msg);
                Err(WalError::Io(err))
            }
        }
    }

    fn open_new_segment(
        &mut self,
        first_version: u64,
        prev_last_version: u64,
    ) -> Result<(), WalError> {
        let tmp_path = self.dir.join(segment_tmp_file_name(first_version));
        let final_path = self.dir.join(segment_file_name(first_version));

        let create_res = (|| -> io::Result<FS::File> {
            let mut file = self.fs.open_read_write(&tmp_path, true)?;
            let hdr = SegmentHeader::new(self.log_id, first_version, prev_last_version).encode();
            write_all_at(&mut file, 0, &hdr)?;
            file.sync_data()?;
            self.fs.rename(&tmp_path, &final_path)?;
            self.fs.sync_dir(&self.dir)?;
            Ok(file)
        })();

        match create_res {
            Ok(file) => {
                self.active = Some(ActiveSegment {
                    last_version: prev_last_version,
                    has_records: false,
                    path: final_path,
                    file,
                    write_offset: SEGMENT_HEADER_LEN as u64,
                    zeroed_until: SEGMENT_HEADER_LEN as u64,
                });
                Ok(())
            }
            Err(err) => {
                let msg = err.to_string();
                self.failed = Some(msg);
                Err(WalError::Io(err))
            }
        }
    }
}

fn verify_all_zeros<F: WalFile>(
    file: &F,
    mut offset: u64,
    file_len: u64,
    path: &Path,
) -> Result<(), WalError> {
    let mut buf = [0u8; 4096];
    while offset < file_len {
        let to_read = ((file_len - offset) as usize).min(buf.len());
        let n = read_exact_or_eof(file, offset, &mut buf[..to_read])?;
        if n == 0 {
            break;
        }
        if buf[..n].iter().any(|&b| b != 0) {
            return Err(WalError::Corruption {
                path: path.to_path_buf(),
                detail: format!(
                    "non-zero bytes found after zeroed end-of-log header near offset {offset}"
                ),
            });
        }
        offset += n as u64;
    }
    Ok(())
}
