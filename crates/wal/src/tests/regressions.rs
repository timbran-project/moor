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

use std::{fs, path::Path};

use super::{LOG_ID, MemWalFs};
use crate::{
    RecoveryReport, Wal, WalConfig, WalError,
    format::{RECORD_HEADER_LEN, SEGMENT_HEADER_LEN, SegmentHeader, segment_file_name},
    fs::{WalFile, WalFs, write_all_at},
};

const DIR: &str = "/wal";
// The seal is appended once the last record reaches the rotation threshold.
const ONE_RECORD: u64 = (SEGMENT_HEADER_LEN + RECORD_HEADER_LEN + 1) as u64;
const TWO_RECORDS: u64 = ONE_RECORD + (RECORD_HEADER_LEN + 1) as u64;
const THREE_RECORDS: u64 = TWO_RECORDS + (RECORD_HEADER_LEN + 1) as u64;

fn unpadded(max_segment_bytes: u64) -> WalConfig {
    WalConfig {
        max_segment_bytes,
        prealloc_step_bytes: 0,
    }
}

fn open(
    fs: &MemWalFs,
    config: WalConfig,
    applied: u64,
) -> Result<(Wal<MemWalFs>, RecoveryReport), WalError> {
    Wal::open_with_fs(DIR, fs.clone(), config, LOG_ID, applied, |_, _| Ok(()))
}

fn replay(fs: MemWalFs, config: WalConfig, applied: u64) -> Result<Vec<(u64, Vec<u8>)>, WalError> {
    let mut records = Vec::new();
    Wal::open_with_fs(DIR, fs, config, LOG_ID, applied, |version, payload| {
        records.push((version, payload.to_vec()));
        Ok(())
    })?;
    Ok(records)
}

#[test]
fn power_loss_restores_synced_file_contents_and_directory_entries_independently() {
    let fs = MemWalFs::default();
    let dir = Path::new(DIR);
    let temp = dir.join("file.tmp");
    let published = dir.join("file");
    let mut file = fs.open_read_write(&temp, true).unwrap();
    write_all_at(&mut file, 0, b"old").unwrap();
    file.sync_data().unwrap();
    assert!(fs.power_loss().snapshot_files().is_empty());
    fs.sync_dir(dir).unwrap();
    fs.rename(&temp, &published).unwrap();
    write_all_at(&mut file, 0, b"new").unwrap();
    let image = fs.power_loss().snapshot_files();
    assert_eq!(image[&temp], b"old");
    assert!(!image.contains_key(&published));
    fs.sync_dir(dir).unwrap();
    let image = fs.power_loss().snapshot_files();
    assert!(!image.contains_key(&temp));
    assert_eq!(image[&published], b"old");
    file.sync_data().unwrap();
    assert_eq!(fs.power_loss().snapshot_files()[&published], b"new");
}

#[test]
fn replayed_active_record_is_durable_when_open_returns() {
    let fs = MemWalFs::default();
    let config = unpadded(4096);
    let (mut wal, _) = open(&fs, config, 0).unwrap();
    wal.append_batch_unsynced(&[(1, b"a")]).unwrap();
    drop(wal); // Process restart: the next process sees dirty file bytes.
    let (recovered, report) = open(&fs, config, 0).unwrap();
    assert_eq!(report.replayed_records, 1);
    assert_eq!(recovered.last_version(), 1); // Published as durable by WalCoordinator.
    assert_eq!(
        replay(fs.power_loss(), config, 0).unwrap(),
        [(1, b"a".to_vec())]
    );
}

#[test]
fn durable_append_after_restart_preserves_a_previously_unsynced_seal() {
    let fs = MemWalFs::default();
    let config = unpadded(TWO_RECORDS);
    let (mut wal, _) = open(&fs, config, 0).unwrap();
    wal.append_batch(&[(1, b"a")]).unwrap();
    fs.fail_next_sync();
    // Version 2 fills the segment. The seal is visible but its sync fails.
    assert!(matches!(
        wal.append_batch(&[(2, b"b")]),
        Err(WalError::Io(_))
    ));
    drop(wal);
    let (mut recovered, report) = open(&fs, config, 0).unwrap();
    assert_eq!(report.last_version, 2);
    recovered.append_batch(&[(3, b"c")]).unwrap();
    assert_eq!(
        replay(fs.power_loss(), config, 0)
            .expect("acknowledged append must have a recoverable prefix"),
        [(1, b"a".to_vec()), (2, b"b".to_vec()), (3, b"c".to_vec())]
    );
}

#[test]
fn durable_append_after_restart_preserves_the_recovered_segment_name() {
    let fs = MemWalFs::default();
    let config = unpadded(4096);
    let (mut wal, _) = open(&fs, config, 0).unwrap();
    fs.fail_next_dir_sync();
    assert!(matches!(
        wal.append_batch(&[(1, b"a")]),
        Err(WalError::Io(_))
    ));
    drop(wal);
    let path = Path::new(DIR).join(segment_file_name(1));
    assert!(fs.snapshot_files().contains_key(&path));
    assert!(!fs.power_loss().snapshot_files().contains_key(&path));
    let (mut recovered, _) = open(&fs, config, 0).unwrap();
    recovered.append_batch(&[(1, b"a")]).unwrap();
    assert_eq!(
        replay(fs.power_loss(), config, 0).unwrap(),
        [(1, b"a".to_vec())]
    );
}

// Corrupt only the middle payload. The third record and any seal retain their original checksums.
fn damage_second_payload(dir: &Path, config: WalConfig) -> Vec<u8> {
    let (mut wal, _) = Wal::open(dir, config, LOG_ID, 0, |_, _| Ok(())).unwrap();
    wal.append_batch(&[(1, b"a"), (2, b"b"), (3, b"c")])
        .unwrap();
    drop(wal);
    let path = dir.join(segment_file_name(1));
    let mut bytes = fs::read(&path).unwrap();
    bytes[ONE_RECORD as usize + RECORD_HEADER_LEN] ^= 1;
    fs::write(path, &bytes).unwrap();
    bytes
}

#[test]
fn failed_open_at_checkpoint_preserves_the_wal_for_retry() {
    let dir = tempfile::tempdir().unwrap();
    let config = unpadded(4096);
    let damaged = damage_second_payload(dir.path(), config);
    for _ in 0..2 {
        let result = Wal::open(dir.path(), config, LOG_ID, 2, |_, _| Ok(()));
        assert!(matches!(result, Err(WalError::Corruption { .. })));
        assert_eq!(
            fs::read(dir.path().join(segment_file_name(1))).unwrap(),
            damaged,
            "failed open modified the WAL"
        );
    }
}

#[test]
fn interior_corruption_in_final_sealed_segment_preserves_later_commits() {
    let dir = tempfile::tempdir().unwrap();
    let config = unpadded(THREE_RECORDS);
    let damaged = damage_second_payload(dir.path(), config);
    assert_eq!(damaged.len(), THREE_RECORDS as usize + RECORD_HEADER_LEN);
    let result = Wal::open(dir.path(), config, LOG_ID, 0, |_, _| Ok(()));
    assert!(
        matches!(result, Err(WalError::Corruption { .. })),
        "recovery accepted a truncated history from a sealed segment"
    );
    assert_eq!(
        fs::read(dir.path().join(segment_file_name(1))).unwrap(),
        damaged
    );
}

fn check_append_after_newer_checkpoint(config: WalConfig) {
    let dir = tempfile::tempdir().unwrap();
    let (mut wal, _) = Wal::open(dir.path(), config, LOG_ID, 0, |_, _| Ok(())).unwrap();
    wal.append_batch(&[(1, b"a")]).unwrap();
    drop(wal);
    // Rejecting mismatched restore inputs up front is safe. An accepted append must replay.
    let (mut wal, _) = match Wal::open(dir.path(), config, LOG_ID, 2, |_, _| Ok(())) {
        Err(WalError::Version(_) | WalError::Corruption { .. }) => return,
        result => result.unwrap(),
    };
    wal.append_batch(&[(3, b"c")]).unwrap();
    drop(wal);
    let mut records = Vec::new();
    Wal::open(dir.path(), config, LOG_ID, 2, |version, payload| {
        records.push((version, payload.to_vec()));
        Ok(())
    })
    .expect("the append acknowledged against checkpoint 2 must reopen");
    assert_eq!(records, [(3, b"c".to_vec())]);
}

#[test]
fn append_after_checkpoint_ahead_of_active_segment_is_recoverable() {
    check_append_after_newer_checkpoint(unpadded(4096));
}

#[test]
fn append_after_checkpoint_ahead_of_sealed_segment_is_recoverable() {
    check_append_after_newer_checkpoint(unpadded(ONE_RECORD));
}

#[test]
fn partially_persisted_trim_replays_the_unapplied_suffix() {
    let fs = MemWalFs::default();
    let config = unpadded(ONE_RECORD);
    let (mut wal, _) = open(&fs, config, 0).unwrap();
    for version in 1..=5 {
        wal.append_batch(&[(version, &[version as u8])]).unwrap();
    }
    let before = fs.power_loss().snapshot_files();
    let path = |v| Path::new(DIR).join(segment_file_name(v));
    // A gap above the checkpoint still makes replay unsafe.
    let mut missing_unapplied = before.clone();
    missing_unapplied.remove(&path(4)).unwrap();
    assert!(matches!(
        replay(MemWalFs::from_files(missing_unapplied), config, 3),
        Err(WalError::Corruption { .. })
    ));

    assert_eq!(wal.trim_below(3).unwrap(), 3);
    for mask in 0..8 {
        // Crash before directory sync: any subset of the three eligible unlinks can persist.
        let mut image = before.clone();
        for version in 1..=3 {
            if mask & (1 << (version - 1)) != 0 {
                image.remove(&path(version)).unwrap();
            }
        }
        let records = replay(MemWalFs::from_files(image), config, 3).unwrap_or_else(|err| {
            panic!("replay failed with persisted unlink mask {mask:03b}: {err}")
        });
        assert_eq!(records, [(4, vec![4]), (5, vec![5])]);
    }
}

#[test]
fn trimming_a_fully_applied_active_segment_can_proceed_without_data_writes() {
    let fs = MemWalFs::default();
    let config = unpadded(4096);
    let (mut wal, _) = open(&fs, config, 0).unwrap();
    wal.append_batch(&[(1, b"a")]).unwrap();
    fs.set_max_write_chunk(Some(0));
    let deleted = wal.trim_below(1);
    fs.set_max_write_chunk(None);
    assert_eq!(
        deleted.expect("trim must reclaim the applied segment when writes cannot progress"),
        1
    );
    assert_eq!(wal.segment_count(), 0);
    assert!(fs.power_loss().snapshot_files().is_empty());
    wal.append_batch(&[(2, b"b")]).unwrap();
    assert_eq!(
        replay(fs.power_loss(), config, 1).unwrap(),
        [(2, b"b".to_vec())]
    );
}

#[test]
fn group_commit_rotates_small_records_so_applied_segments_can_be_trimmed() {
    let fs = MemWalFs::default();
    let config = unpadded(256);
    let (mut wal, _) = open(&fs, config, 0).unwrap();
    let payload = [7; 32];
    let batch: Vec<_> = (1..=16).map(|v| (v, payload.as_slice())).collect();
    wal.append_batch(&batch).unwrap();
    let files = fs.snapshot_files();
    assert!(
        files
            .values()
            .all(|bytes| bytes.len() as u64 <= config.max_segment_bytes + RECORD_HEADER_LEN as u64),
        "small records produced an oversized segment in a group commit"
    );
    assert!(wal.trim_below(15).unwrap() > 0);
    assert_eq!(
        replay(fs.power_loss(), config, 15).unwrap(),
        [(16, payload.to_vec())]
    );
}

#[test]
fn wal_disk_bytes_include_preallocated_space() {
    let fs = MemWalFs::default();
    let (mut wal, _) = open(&fs, WalConfig::default(), 0).unwrap();
    wal.append_batch(&[(1, b"a")]).unwrap();
    let segment_bytes =
        fs.snapshot_files()[&Path::new(DIR).join(segment_file_name(1))].len() as u64;
    assert!(segment_bytes > ONE_RECORD);
    assert_eq!(
        wal.total_bytes(),
        segment_bytes,
        "disk usage omitted preallocated space"
    );
}

#[test]
fn clean_preallocation_is_not_reported_as_a_torn_tail() {
    let fs = MemWalFs::default();
    let config = WalConfig::default();
    let (mut wal, _) = open(&fs, config, 0).unwrap();
    wal.append_batch(&[(1, b"a")]).unwrap();
    drop(wal);
    let (_, report) = open(&fs, config, 0).unwrap();
    assert_eq!(report.replayed_records, 1);
    assert_eq!(
        report.truncated_tail_bytes, 0,
        "a clean padded segment triggered the torn-tail warning"
    );
}

#[test]
fn interior_corruption_in_active_segment_preserves_later_commits() {
    let config = unpadded(4096);

    // 1. Damaged payload on v2 while v3 remains intact.
    {
        let dir = tempfile::tempdir().unwrap();
        let damaged = damage_second_payload(dir.path(), config);
        let result = Wal::open(dir.path(), config, LOG_ID, 0, |_, _| Ok(()));
        assert!(
            matches!(result, Err(WalError::Corruption { .. })),
            "recovery silently truncated intact v3 after damaged v2 payload"
        );
        assert_eq!(
            fs::read(dir.path().join(segment_file_name(1))).unwrap(),
            damaged
        );
    }

    // 2. Damaged record header on v2 while v3 remains intact.
    {
        let dir = tempfile::tempdir().unwrap();
        let (mut wal, _) = Wal::open(dir.path(), config, LOG_ID, 0, |_, _| Ok(())).unwrap();
        wal.append_batch(&[(1, b"a"), (2, b"b"), (3, b"c")])
            .unwrap();
        drop(wal);
        let path = dir.path().join(segment_file_name(1));
        let mut bytes = fs::read(&path).unwrap();
        bytes[ONE_RECORD as usize] ^= 1;
        fs::write(&path, &bytes).unwrap();
        let result = Wal::open(dir.path(), config, LOG_ID, 0, |_, _| Ok(()));
        assert!(
            matches!(result, Err(WalError::Corruption { .. })),
            "recovery silently truncated intact v3 after damaged v2 header"
        );
        assert_eq!(fs::read(&path).unwrap(), bytes);
    }

    // 3. Zeroed record header on v2 while v3 remains intact.
    {
        let dir = tempfile::tempdir().unwrap();
        let (mut wal, _) = Wal::open(dir.path(), config, LOG_ID, 0, |_, _| Ok(())).unwrap();
        wal.append_batch(&[(1, b"a"), (2, b"b"), (3, b"c")])
            .unwrap();
        drop(wal);
        let path = dir.path().join(segment_file_name(1));
        let mut bytes = fs::read(&path).unwrap();
        let start = ONE_RECORD as usize;
        bytes[start..start + RECORD_HEADER_LEN].fill(0);
        fs::write(&path, &bytes).unwrap();
        let result = Wal::open(dir.path(), config, LOG_ID, 0, |_, _| Ok(()));
        assert!(
            matches!(result, Err(WalError::Corruption { .. })),
            "recovery silently truncated intact v3 after zeroed v2 header"
        );
        assert_eq!(fs::read(&path).unwrap(), bytes);
    }
}

#[test]
fn interior_corruption_in_padded_sealed_segment_preserves_later_commits() {
    let dir = tempfile::tempdir().unwrap();
    let config = unpadded(THREE_RECORDS);
    let mut damaged = damage_second_payload(dir.path(), config);
    // Append legal zero padding after the SegmentEnd seal.
    damaged.extend_from_slice(&[0u8; 128]);
    let path = dir.path().join(segment_file_name(1));
    fs::write(&path, &damaged).unwrap();

    let result = Wal::open(dir.path(), config, LOG_ID, 0, |_, _| Ok(()));
    assert!(
        matches!(result, Err(WalError::Corruption { .. })),
        "recovery silently truncated a padded sealed segment with interior damage"
    );
    assert_eq!(fs::read(&path).unwrap(), damaged);
}

#[test]
fn empty_segment_with_version_gap_is_rejected_without_reusing_it() {
    let config = unpadded(4096);
    let hdr = SegmentHeader::new(LOG_ID, 3, 2).encode().to_vec();
    let seg3_path = Path::new(DIR).join(segment_file_name(3));

    // At checkpoint 0, an empty segment starting at version 3 leaves a gap and must not be reused.
    let fs = MemWalFs::from_files([(seg3_path.clone(), hdr.clone())].into_iter().collect());
    assert!(matches!(
        open(&fs, config, 0),
        Err(WalError::Corruption { .. })
    ));

    // At checkpoint 2, the same empty segment matches the next append (version 3) and is reusable.
    let fs_ok = MemWalFs::from_files([(seg3_path.clone(), hdr.clone())].into_iter().collect());
    let (mut wal, report) = open(&fs_ok, config, 2).unwrap();
    assert_eq!(report.last_version, 2);
    wal.append_batch(&[(3, b"c")]).unwrap();
    drop(wal);
    assert_eq!(replay(fs_ok, config, 2).unwrap(), [(3, b"c".to_vec())]);

    // At checkpoint 5, an empty stale segment starting at version 3 is removed so v6 succeeds.
    let fs_stale = MemWalFs::from_files([(seg3_path, hdr)].into_iter().collect());
    let (mut wal, report) = open(&fs_stale, config, 5).unwrap();
    assert_eq!(report.last_version, 5);
    wal.append_batch(&[(6, b"f")]).unwrap();
    drop(wal);
    assert_eq!(replay(fs_stale, config, 5).unwrap(), [(6, b"f".to_vec())]);
}

#[test]
fn short_zero_padding_on_stale_segment_is_not_treated_as_torn_tail() {
    let config = WalConfig {
        max_segment_bytes: ONE_RECORD + 7,
        prealloc_step_bytes: 4096,
    };
    let fs = MemWalFs::default();
    let (mut wal, _) = open(&fs, config, 0).unwrap();
    wal.append_batch(&[(1, b"a")]).unwrap();
    drop(wal);

    let seg_path = Path::new(DIR).join(segment_file_name(1));
    assert_eq!(fs.snapshot_files()[&seg_path].len() as u64, ONE_RECORD + 7);

    // Checkpoint is ahead of the clean, short-padded stale segment: recovery must succeed.
    let (mut recovered, report) = open(&fs, config, 2).unwrap();
    assert_eq!(report.truncated_tail_bytes, 0);
    recovered.append_batch(&[(3, b"c")]).unwrap();
    drop(recovered);
    assert_eq!(replay(fs, config, 2).unwrap(), [(3, b"c".to_vec())]);

    // Contrast: a non-zero byte in that 7-byte tail is still a torn header and fails open.
    let fs_torn = MemWalFs::default();
    let (mut wal, _) = open(&fs_torn, config, 0).unwrap();
    wal.append_batch(&[(1, b"a")]).unwrap();
    drop(wal);
    let mut files = fs_torn.snapshot_files();
    *files.get_mut(&seg_path).unwrap().last_mut().unwrap() = 0xFF;
    let fs_torn = MemWalFs::from_files(files);
    assert!(matches!(
        open(&fs_torn, config, 2),
        Err(WalError::Corruption { .. })
    ));
}
