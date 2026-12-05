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

use std::{io, path::Path, sync::mpsc, thread, time::Duration};

use super::{T_NAME, meta_for, test_config};
use crate::{
    AlvarCompression, AlvarConfig, AlvarStore, MANIFEST_0_NAME, MANIFEST_1_NAME, StoreFs,
    format::{Manifest, parse_segment_file_id, segment_file_name, segment_tmp_file_name},
    fs::mem_fs::{FaultOp, FaultSpec, MemStoreFs},
};

fn create_store(dir: &Path, config: AlvarConfig) -> (MemStoreFs, AlvarStore<MemStoreFs>) {
    let fs = MemStoreFs::new();
    let (store, fresh) = AlvarStore::open_with_fs(dir, fs.clone(), config).unwrap();
    assert!(fresh);
    (fs, store)
}

fn commit_put(store: &AlvarStore<MemStoreFs>, version: u64, key: &[u8], value: &[u8]) {
    let mut tx = store.begin_apply().unwrap();
    tx.put(T_NAME, key, value).unwrap();
    tx.commit_durable(version, &meta_for(version)).unwrap();
}

fn manifest(fs: &MemStoreFs, dir: &Path, name: &str) -> Manifest {
    Manifest::decode(&fs.read_raw(&dir.join(name)).unwrap()).unwrap()
}

#[test]
fn recovery_preserves_last_usable_generation_when_compacted_segment_is_corrupt() {
    let dir = Path::new("/db");
    let (fs, store) = create_store(dir, test_config());
    commit_put(&store, 1, b"a", b"first");
    commit_put(&store, 2, b"b", b"second");
    let original = manifest(&fs, dir, MANIFEST_1_NAME);

    // The manifests describe different layouts of the same applied version.
    fs.inject_fault_on_suffix(FaultOp::Rename, MANIFEST_1_NAME, io::ErrorKind::Other);
    assert!(store.compact().is_err());
    assert!(fs.take_fault_hit());
    drop(store);
    let fs = fs.clone_for_crash_recovery();
    let compacted = manifest(&fs, dir, MANIFEST_0_NAME);
    assert_eq!(compacted.applied_version, original.applied_version);
    assert_eq!(compacted.segments.len(), 1);
    assert_eq!(manifest(&fs, dir, MANIFEST_1_NAME), original);
    assert!(fs.corrupt_byte(
        &dir.join(segment_file_name(compacted.segments[0].seg_id)),
        0
    ));

    // Recovery may use the intact generation, or fail and leave it recoverable.
    match AlvarStore::open_with_fs(dir, fs.clone(), test_config()) {
        Ok((recovered, _)) => {
            assert_eq!(recovered.metadata().unwrap().applied_version, 2);
            assert_eq!(
                recovered.get(T_NAME, b"a").unwrap().as_deref(),
                Some(b"first".as_slice())
            );
            assert_eq!(
                recovered.get(T_NAME, b"b").unwrap().as_deref(),
                Some(b"second".as_slice())
            );
        }
        Err(_) => {
            assert_eq!(
                manifest(&fs, dir, MANIFEST_1_NAME),
                original,
                "failed open replaced the usable manifest"
            );
            for segment in original.segments {
                assert!(
                    fs.exists(&dir.join(segment_file_name(segment.seg_id))),
                    "failed open removed segment {}",
                    segment.seg_id
                );
            }
        }
    }
}

#[test]
fn uncertain_manifest_commit_preserves_referenced_segments_on_readback_error() {
    let dir = Path::new("/db");
    let (fs, store) = create_store(dir, test_config());
    commit_put(&store, 1, b"a", b"first");
    let mut tx = store.begin_apply().unwrap();
    tx.put(T_NAME, b"b", b"second").unwrap();
    fs.inject_fault_sequence([
        FaultSpec {
            op: FaultOp::SyncDir,
            countdown: 1, // Sync the segment directory, then fail the sync after MANIFEST.0 rename.
            path_suffix: None,
            kind: io::ErrorKind::Other,
        },
        FaultSpec {
            op: FaultOp::Read,
            countdown: 0,
            path_suffix: Some(MANIFEST_0_NAME.to_owned()),
            kind: io::ErrorKind::Other,
        },
    ]);
    assert!(tx.commit_durable(2, &meta_for(2)).is_err());
    assert!(fs.take_fault_hit());
    fs.clear_fault();
    drop(store);

    // Reopen the visible directory after the I/O error. The rename took effect.
    let published = manifest(&fs, dir, MANIFEST_0_NAME);
    assert_eq!(published.applied_version, 2);
    let (recovered, _) = AlvarStore::open_with_fs(dir, fs, test_config()).unwrap();
    assert_eq!(recovered.metadata().unwrap().applied_version, 2);
    assert_eq!(
        recovered.get(T_NAME, b"a").unwrap().as_deref(),
        Some(b"first".as_slice())
    );
    assert_eq!(
        recovered.get(T_NAME, b"b").unwrap().as_deref(),
        Some(b"second".as_slice())
    );
}

#[test]
fn missing_manifests_do_not_reinitialize_populated_directory() {
    let dir = Path::new("/db");
    let (fs, store) = create_store(dir, test_config());
    commit_put(&store, 1, b"a", b"first");
    let segment = dir.join(segment_file_name(
        manifest(&fs, dir, MANIFEST_0_NAME).segments[0].seg_id,
    ));
    let original = fs.read_raw(&segment).unwrap();
    drop(store);
    for name in [MANIFEST_0_NAME, MANIFEST_1_NAME] {
        fs.remove_file(&dir.join(name)).unwrap();
    }
    fs.sync_dir(dir).unwrap();

    let result = AlvarStore::open_with_fs(dir, fs.clone(), test_config());
    assert!(
        fs.exists(&segment),
        "open removed the only committed segment"
    );
    assert_eq!(fs.read_raw(&segment).unwrap(), original);
    assert!(
        result.is_err(),
        "missing manifests in a populated store must be reported"
    );
}

#[test]
fn successful_backup_after_partial_commit_must_reopen_at_returned_version() {
    let dir = Path::new("/db");
    let dest = Path::new("/backup");
    let (fs, store) = create_store(dir, test_config());
    commit_put(&store, 1, b"a", b"old");
    let mut tx = store.begin_apply().unwrap();
    tx.put(T_NAME, b"a", b"new").unwrap();
    fs.inject_fault_on_suffix(FaultOp::Rename, MANIFEST_1_NAME, io::ErrorKind::Other);
    assert!(tx.commit_durable(2, &meta_for(2)).is_err());
    assert!(fs.take_fault_hit());

    // Rejecting a backup from a store with an uncertain commit is also safe.
    if let Ok(version) = store.hardlink_backup(dest) {
        let (backup, fresh) =
            AlvarStore::open_with_fs(dest, fs.clone_for_crash_recovery(), test_config()).unwrap();
        assert!(!fresh);
        assert_eq!(backup.metadata().unwrap().applied_version, version);
        let expected = match version {
            1 => b"old",
            2 => b"new",
            other => panic!("unexpected backup version {other}"),
        };
        assert_eq!(
            backup.get(T_NAME, b"a").unwrap().as_deref(),
            Some(expected.as_slice())
        );
    }
}

#[test]
fn backup_success_requires_durable_destination_entries() {
    let dir = Path::new("/db");
    let dest = Path::new("/backup");
    let (fs, store) = create_store(dir, test_config());
    commit_put(&store, 1, b"a", b"saved");
    fs.inject_fault_on_suffix(FaultOp::SyncDir, "/backup", io::ErrorKind::Other);
    let result = store.hardlink_backup(dest);
    assert!(fs.take_fault_hit());
    if let Ok(version) = result {
        let (backup, fresh) =
            AlvarStore::open_with_fs(dest, fs.clone_for_crash_recovery(), test_config()).unwrap();
        assert!(
            !fresh,
            "backup reported success but no files survived the crash"
        );
        assert_eq!(version, 1);
        assert_eq!(backup.metadata().unwrap().applied_version, version);
        assert_eq!(
            backup.get(T_NAME, b"a").unwrap().as_deref(),
            Some(b"saved".as_slice())
        );
    }
}

#[test]
fn scan_all_returns_every_key_when_compaction_moves_the_remaining_segments() {
    let (_, store) = create_store(Path::new("/db"), test_config());
    commit_put(&store, 1, b"a", b"first");
    commit_put(&store, 2, b"b", b"second");
    let mut keys = Vec::new();
    thread::scope(|scope| {
        let (start, first_visit) = mpsc::sync_channel(0);
        let (done, compacted) = mpsc::channel();
        let compaction_store = &store;
        scope.spawn(move || {
            first_visit.recv().unwrap();
            compaction_store.compact().unwrap();
            let _ = done.send(());
        });
        store
            .scan_all(&mut |_, key, _| {
                keys.push(key.to_vec());
                if keys.len() == 1 {
                    start.send(()).unwrap();
                    // Let GC move the second key before scanning resumes. A store that
                    // serializes scans and GC can finish compaction after the scan returns.
                    let _ = compacted.recv_timeout(Duration::from_secs(5));
                }
                Ok(())
            })
            .unwrap();
    });
    keys.sort();
    assert_eq!(keys, [b"a".to_vec(), b"b".to_vec()]);
}

#[test]
fn failed_put_flush_aborts_the_apply_across_reopen() {
    let dir = Path::new("/db");
    let (fs, store) = create_store(dir, test_config());
    let mut tx = store.begin_apply().unwrap();
    // Open the large writer before injecting the fault so it hits the buffered records.
    tx.put(T_NAME, b"first", &[1; 512]).unwrap();
    fs.inject_fault(FaultOp::Write, 0, io::ErrorKind::StorageFull);
    assert!(tx.put(T_NAME, b"failed", &vec![2; 300 * 1024]).is_err());
    assert!(fs.take_fault_hit());
    let commit = tx.commit_durable(1, &meta_for(1));
    assert!(store.get(T_NAME, b"failed").unwrap().is_none());
    drop(store);

    let (recovered, _) =
        AlvarStore::open_with_fs(dir, fs.clone_for_crash_recovery(), test_config()).unwrap();
    assert!(
        recovered.get(T_NAME, b"failed").unwrap().is_none(),
        "the failed put appeared on reopen"
    );
    assert!(
        commit.is_err(),
        "apply with a failed flush was acknowledged"
    );
    assert_eq!(recovered.metadata().unwrap().applied_version, 0);
    assert!(recovered.get(T_NAME, b"first").unwrap().is_none());
}

#[test]
fn automatic_packing_respects_the_live_byte_budget() {
    let dir = Path::new("/db");
    let budget = 10 * 1024;
    let (fs, store) = create_store(
        dir,
        AlvarConfig {
            gc_min_budget_bytes: budget,
            pack_bucket_trigger: 8,
            compression: AlvarCompression::None,
            ..test_config()
        },
    );
    let value = [0; 4096];
    for id in 1u8..8 {
        commit_put(&store, u64::from(id), &[id], &value);
    }
    let before = manifest(&fs, dir, MANIFEST_0_NAME);
    assert_eq!(before.segments.len(), 7);
    commit_put(&store, 8, &[8], &value);
    let after = manifest(&fs, dir, MANIFEST_0_NAME);
    // Each retired input held one live value. No overwrites raised the adaptive budget.
    let retired = before
        .segments
        .iter()
        .filter(|s| !after.segments.contains(s))
        .count();
    let rewritten = retired as u64 * value.len() as u64;
    assert!(
        rewritten <= budget,
        "packing rewrote at least {rewritten} live bytes with a {budget}-byte budget"
    );
}

#[test]
fn failed_compaction_cleans_up_outputs_sealed_before_enospc() {
    let dir = Path::new("/db");
    let (fs, store) = create_store(
        dir,
        AlvarConfig {
            pack_bucket_trigger: 100,
            target_segment_bytes: 1024,
            ..test_config()
        },
    );
    for id in 1u8..=4 {
        commit_put(&store, u64::from(id), &[id], &[id; 600]);
    }
    // Each 600-byte value requires a separate output at this target size.
    let second_output = manifest(&fs, dir, MANIFEST_0_NAME).next_seg_id + 1;
    fs.inject_fault_on_suffix(
        FaultOp::SyncData,
        &segment_tmp_file_name(second_output),
        io::ErrorKind::StorageFull,
    );
    assert!(store.compact().is_err());
    assert!(fs.take_fault_hit());

    let committed = manifest(&fs, dir, MANIFEST_0_NAME);
    for path in fs.list_dir(dir).unwrap() {
        if let Some(id) = parse_segment_file_id(&path) {
            assert!(
                committed.segments.iter().any(|s| s.seg_id == id),
                "failed compaction stranded sealed segment {id}"
            );
        }
    }
}

#[test]
fn compact_retries_a_transient_failure_to_unlink_a_dead_segment() {
    let dir = Path::new("/db");
    let (fs, store) = create_store(dir, test_config());
    commit_put(&store, 1, b"a", b"old");
    let old_file = segment_file_name(manifest(&fs, dir, MANIFEST_0_NAME).segments[0].seg_id);
    fs.inject_fault_on_suffix(FaultOp::Remove, &old_file, io::ErrorKind::Other);
    commit_put(&store, 2, b"a", b"new");
    assert!(fs.take_fault_hit());

    store.compact().unwrap();
    assert!(
        !fs.exists(&dir.join(old_file)),
        "dead segment still occupies space after successful compaction"
    );
    assert_eq!(
        store.get(T_NAME, b"a").unwrap().as_deref(),
        Some(b"new".as_slice())
    );
}

#[test]
fn recovery_falls_back_when_compacted_segment_value_payload_is_corrupt() {
    let dir = Path::new("/db");
    let (fs, store) = create_store(dir, test_config());
    let val_a = b"intact-first-payload";
    let val_b = b"intact-second-payload";
    commit_put(&store, 1, b"a", val_a);
    commit_put(&store, 2, b"b", val_b);
    let original = manifest(&fs, dir, MANIFEST_1_NAME);

    // Interrupt compaction between MANIFEST.0 and MANIFEST.1 so both generations coexist.
    fs.inject_fault_on_suffix(FaultOp::Rename, MANIFEST_1_NAME, io::ErrorKind::Other);
    assert!(store.compact().is_err());
    assert!(fs.take_fault_hit());
    drop(store);
    let fs = fs.clone_for_crash_recovery();
    let compacted = manifest(&fs, dir, MANIFEST_0_NAME);
    assert_eq!(compacted.segments.len(), 1);
    assert_eq!(manifest(&fs, dir, MANIFEST_1_NAME), original);

    // Corrupt a byte inside the value payload while leaving header, footer, and index intact.
    let seg_path = dir.join(segment_file_name(compacted.segments[0].seg_id));
    let raw = fs.read_raw(&seg_path).unwrap();
    let payload_offset = raw
        .windows(val_a.len())
        .position(|w| w == val_a)
        .expect("value payload present in compacted segment");
    assert!(fs.corrupt_byte(&seg_path, payload_offset));

    let (recovered, _) = AlvarStore::open_with_fs(dir, fs, test_config()).unwrap();
    assert_eq!(recovered.metadata().unwrap().applied_version, 2);
    assert_eq!(
        recovered.get(T_NAME, b"a").unwrap().as_deref(),
        Some(val_a.as_slice())
    );
    assert_eq!(
        recovered.get(T_NAME, b"b").unwrap().as_deref(),
        Some(val_b.as_slice())
    );
}

#[test]
fn transient_read_error_does_not_roll_back_durable_manifest() {
    let dir = Path::new("/db");
    let (fs, store) = create_store(dir, test_config());
    commit_put(&store, 1, b"a", b"v1");
    let v1_manifest = manifest(&fs, dir, MANIFEST_1_NAME);

    // Leave MANIFEST.0 at v2 and MANIFEST.1 at v1.
    fs.inject_fault_on_suffix(FaultOp::Rename, MANIFEST_1_NAME, io::ErrorKind::Other);
    let mut tx = store.begin_apply().unwrap();
    tx.put(T_NAME, b"b", b"v2").unwrap();
    assert!(tx.commit_durable(2, &meta_for(2)).is_err());
    assert!(fs.take_fault_hit());
    drop(store);

    let fs = fs.clone_for_crash_recovery();
    let v2_manifest = manifest(&fs, dir, MANIFEST_0_NAME);
    assert_eq!(v2_manifest.applied_version, 2);
    assert_eq!(manifest(&fs, dir, MANIFEST_1_NAME), v1_manifest);
    let v2_seg_name = segment_file_name(
        v2_manifest
            .segments
            .iter()
            .find(|s| !v1_manifest.segments.contains(s))
            .expect("v2 segment")
            .seg_id,
    );

    // Inject a transient I/O error reading the v2 segment on open.
    fs.inject_fault_on_suffix(FaultOp::Read, &v2_seg_name, io::ErrorKind::Other);
    assert!(AlvarStore::open_with_fs(dir, fs.clone(), test_config()).is_err());
    assert!(fs.take_fault_hit());

    // Open must not have rolled back MANIFEST.0 or unlinked the v2 segment.
    assert_eq!(manifest(&fs, dir, MANIFEST_0_NAME), v2_manifest);
    assert!(fs.exists(&dir.join(&v2_seg_name)));

    // Retrying open recovers cleanly at v2 with all committed data intact.
    let (recovered, _) = AlvarStore::open_with_fs(dir, fs, test_config()).unwrap();
    assert_eq!(recovered.metadata().unwrap().applied_version, 2);
    assert_eq!(
        recovered.get(T_NAME, b"a").unwrap().as_deref(),
        Some(b"v1".as_slice())
    );
    assert_eq!(
        recovered.get(T_NAME, b"b").unwrap().as_deref(),
        Some(b"v2".as_slice())
    );
}

#[test]
fn failed_reopen_after_segment_rename_cleans_up_sealed_file() {
    let dir = Path::new("/db");
    let (fs, store) = create_store(dir, test_config());
    commit_put(&store, 1, b"a", b"first");
    let next_id = manifest(&fs, dir, MANIFEST_0_NAME).next_seg_id;
    let sealed_name = segment_file_name(next_id);

    fs.inject_fault_on_suffix(FaultOp::OpenReadOnly, &sealed_name, io::ErrorKind::Other);
    let mut tx = store.begin_apply().unwrap();
    tx.put(T_NAME, b"b", b"second").unwrap();
    assert!(tx.commit_durable(2, &meta_for(2)).is_err());
    assert!(fs.take_fault_hit());
    assert!(
        !fs.exists(&dir.join(&sealed_name)),
        "failed apply leaked sealed segment {sealed_name}"
    );

    // Even if immediate unlink also fails transiently, a subsequent compact retries cleanup.
    fs.inject_fault_sequence([
        FaultSpec {
            op: FaultOp::OpenReadOnly,
            countdown: 0,
            path_suffix: Some(sealed_name.clone()),
            kind: io::ErrorKind::Other,
        },
        FaultSpec {
            op: FaultOp::Remove,
            countdown: 0,
            path_suffix: Some(sealed_name.clone()),
            kind: io::ErrorKind::Other,
        },
        FaultSpec {
            op: FaultOp::Remove,
            countdown: 0,
            path_suffix: Some(sealed_name.clone()),
            kind: io::ErrorKind::Other,
        },
    ]);
    let mut tx = store.begin_apply().unwrap();
    tx.put(T_NAME, b"c", b"third").unwrap();
    assert!(tx.commit_durable(2, &meta_for(2)).is_err());
    assert!(fs.take_fault_hit());
    assert!(fs.exists(&dir.join(&sealed_name)));

    store.compact().unwrap();
    assert!(
        !fs.exists(&dir.join(&sealed_name)),
        "compact did not clean up deferred sealed segment {sealed_name}"
    );
}

#[test]
fn automatic_packing_does_not_stall_when_two_segments_exceed_single_cycle_budget() {
    let dir = Path::new("/db");
    let (fs, store) = create_store(
        dir,
        AlvarConfig {
            gc_min_budget_bytes: 16 * 1024,
            pack_bucket_trigger: 8,
            compression: AlvarCompression::None,
            ..test_config()
        },
    );
    let value = vec![0xAB; 9_000];
    for id in 1u64..=48 {
        commit_put(&store, id, &id.to_be_bytes(), &value);
    }

    let current = manifest(&fs, dir, MANIFEST_0_NAME);
    assert!(
        current.segments.len() < 24,
        "automatic packing stalled at {} segments after 48 commits",
        current.segments.len()
    );
    for id in 1u64..=48 {
        assert_eq!(
            store.get(T_NAME, &id.to_be_bytes()).unwrap().as_deref(),
            Some(value.as_slice())
        );
    }
}
