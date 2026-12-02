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
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    thread,
};

use ahash::AHashMap;
use rand::{Rng, RngExt, SeedableRng, rngs::StdRng};

use crate::{
    DatabaseRelation,
    engine::moor_db::SEQUENCE_COUNT,
    provider::{
        backing_store::{BackingApplyTx, BackingSnapshot, BackingStore},
        segment_store::{
            SEGMENTS_DIR_NAME, SegmentStore, SegmentStoreConfig,
            format::{MANIFEST_0_NAME, MANIFEST_1_NAME, segment_file_name},
            fs::{
                StoreFs,
                mem_fs::{FaultOp, MemStoreFs},
            },
        },
    },
};

fn test_config() -> SegmentStoreConfig {
    SegmentStoreConfig {
        tier_threshold_bytes: 256,
        target_segment_bytes: 32 * 1024,
        pack_size_bytes: 16 * 1024,
        pack_bucket_trigger: 8,
        gc_live_ratio: 0.50,
        gc_min_reclaim_small_bytes: 256,
        gc_min_reclaim_large_bytes: 512,
        gc_min_budget_bytes: 16 * 1024,
        gc_catchup_factor: 1.5,
        tombstone_prune_threshold: 8,
    }
}

fn collect_all(store: &SegmentStore<MemStoreFs>) -> AHashMap<(DatabaseRelation, Vec<u8>), Vec<u8>> {
    let mut out = AHashMap::new();
    store
        .scan_all(&mut |rel, k, v| {
            let prev = out.insert((rel, k.to_vec()), v.to_vec());
            assert!(prev.is_none(), "scan_all emitted duplicate key");
            Ok(())
        })
        .unwrap();
    out
}

#[test]
fn basic_put_get_overwrite_delete_scan_all_snapshot_and_reopen() {
    let fs = MemStoreFs::new();
    let db_dir = Path::new("/db");
    let cfg = test_config();

    let (store, fresh) = SegmentStore::open_with_fs(db_dir, fs.clone(), cfg.clone()).unwrap();
    assert!(fresh);
    let log_id = store.metadata().unwrap().log_id;

    // Apply small and large values across multiple relations.
    {
        let mut tx = store.begin_apply().unwrap();
        tx.put(DatabaseRelation::ObjectName, b"obj1", b"Room One")
            .unwrap();
        tx.put(
            DatabaseRelation::ObjectPropvalues,
            b"big1",
            &vec![b'A'; 1024],
        )
        .unwrap();
        tx.put(DatabaseRelation::ObjectFlags, b"obj1", b"\x01\x02")
            .unwrap();
        tx.commit_durable(1, &[10; SEQUENCE_COUNT]).unwrap();
    }

    assert_eq!(
        store
            .get(DatabaseRelation::ObjectName, b"obj1")
            .unwrap()
            .as_deref(),
        Some(b"Room One".as_slice())
    );
    assert_eq!(
        store
            .get(DatabaseRelation::ObjectPropvalues, b"big1")
            .unwrap()
            .as_deref(),
        Some(vec![b'A'; 1024].as_slice())
    );
    assert_eq!(store.metadata().unwrap().applied_version, 1);
    assert_eq!(store.metadata().unwrap().sequences, [10; SEQUENCE_COUNT]);

    // Take a snapshot before overwriting and compacting.
    let snap = store.snapshot().unwrap();

    // Overwrite and delete in version 2.
    {
        let mut tx = store.begin_apply().unwrap();
        tx.put(DatabaseRelation::ObjectName, b"obj1", b"Room Renamed")
            .unwrap();
        tx.put(
            DatabaseRelation::ObjectPropvalues,
            b"big1",
            &vec![b'B'; 2048],
        )
        .unwrap();
        tx.delete(DatabaseRelation::ObjectFlags, b"obj1").unwrap();
        tx.commit_durable(2, &[20; SEQUENCE_COUNT]).unwrap();
    }
    store.compact().unwrap();

    // Snapshot still sees version 1 even though old segments were unlinked by compact().
    assert_eq!(
        snap.get(DatabaseRelation::ObjectName, b"obj1")
            .unwrap()
            .as_deref(),
        Some(b"Room One".as_slice())
    );
    assert_eq!(
        snap.get(DatabaseRelation::ObjectFlags, b"obj1")
            .unwrap()
            .as_deref(),
        Some(b"\x01\x02".as_slice())
    );
    assert_eq!(
        snap.get(DatabaseRelation::ObjectPropvalues, b"big1")
            .unwrap()
            .as_deref(),
        Some(vec![b'A'; 1024].as_slice())
    );
    drop(snap);

    // Reopen and verify full state matches.
    drop(store);
    let (reopened, fresh2) = SegmentStore::open_with_fs(db_dir, fs, cfg).unwrap();
    assert!(!fresh2);
    let meta = reopened.metadata().unwrap();
    assert_eq!(meta.log_id, log_id);
    assert_eq!(meta.applied_version, 2);
    assert_eq!(meta.sequences, [20; SEQUENCE_COUNT]);

    let all = collect_all(&reopened);
    assert_eq!(all.len(), 2);
    assert_eq!(
        all.get(&(DatabaseRelation::ObjectName, b"obj1".to_vec())),
        Some(&b"Room Renamed".to_vec())
    );
    assert_eq!(
        all.get(&(DatabaseRelation::ObjectPropvalues, b"big1".to_vec())),
        Some(&vec![b'B'; 2048])
    );
}

#[test]
fn duplicate_key_in_single_apply_is_rejected() {
    let fs = MemStoreFs::new();
    let db_dir = Path::new("/db");
    let (store, _) = SegmentStore::open_with_fs(db_dir, fs, test_config()).unwrap();

    let mut tx = store.begin_apply().unwrap();
    tx.put(DatabaseRelation::ObjectPropvalues, b"k1", &vec![1u8; 512])
        .unwrap();
    let err = tx.delete(DatabaseRelation::ObjectPropvalues, b"k1");
    assert!(err.is_err(), "duplicate key in one apply must fail");
    drop(tx);

    // Store stays clean after aborted transaction.
    assert_eq!(store.metadata().unwrap().applied_version, 0);
    assert!(
        store
            .get(DatabaseRelation::ObjectPropvalues, b"k1")
            .unwrap()
            .is_none()
    );
}

#[test]
fn dual_manifest_recovers_from_single_corruption_and_fails_when_both_corrupt() {
    let fs = MemStoreFs::new();
    let db_dir = Path::new("/db");
    let seg_dir = db_dir.join(SEGMENTS_DIR_NAME);
    let cfg = test_config();

    let (store, _) = SegmentStore::open_with_fs(db_dir, fs.clone(), cfg.clone()).unwrap();
    {
        let mut tx = store.begin_apply().unwrap();
        tx.put(DatabaseRelation::ObjectName, b"a", b"alpha")
            .unwrap();
        tx.commit_durable(1, &[1; SEQUENCE_COUNT]).unwrap();
    }
    drop(store);

    // Corrupt MANIFEST.0: reopen must recover from MANIFEST.1 and repair MANIFEST.0.
    let m0_path = seg_dir.join(MANIFEST_0_NAME);
    let m1_path = seg_dir.join(MANIFEST_1_NAME);
    assert!(fs.corrupt_byte(&m0_path, 12));
    {
        let (reopened, _) = SegmentStore::open_with_fs(db_dir, fs.clone(), cfg.clone()).unwrap();
        assert_eq!(
            reopened
                .get(DatabaseRelation::ObjectName, b"a")
                .unwrap()
                .as_deref(),
            Some(b"alpha".as_slice())
        );
        // Repair must have made MANIFEST.0 valid again.
        assert_eq!(fs.read_raw(&m0_path), fs.read_raw(&m1_path));
    }

    // Corrupt MANIFEST.1: reopen must recover from MANIFEST.0 and repair MANIFEST.1.
    assert!(fs.corrupt_byte(&m1_path, 12));
    {
        let (reopened, _) = SegmentStore::open_with_fs(db_dir, fs.clone(), cfg.clone()).unwrap();
        assert_eq!(reopened.metadata().unwrap().applied_version, 1);
        assert_eq!(fs.read_raw(&m0_path), fs.read_raw(&m1_path));
    }

    // Corrupt BOTH manifests: reopen must fail open with an error.
    assert!(fs.corrupt_byte(&m0_path, 12));
    assert!(fs.corrupt_byte(&m1_path, 12));
    assert!(SegmentStore::open_with_fs(db_dir, fs, cfg).is_err());
}

#[test]
fn mem_fs_crash_drops_unsynced_writes_and_renames() {
    use crate::provider::segment_store::fs::StoreFile;

    let fs = MemStoreFs::new();
    let dir = Path::new("/dir");
    fs.create_dir_all(dir).unwrap();

    // Write + sync file A, sync dir -> survives crash.
    let a = dir.join("a.bin");
    {
        let mut f = fs.open_create_new(&a).unwrap();
        f.write_at(0, b"durable").unwrap();
        f.sync_data().unwrap();
    }
    fs.sync_dir(dir).unwrap();

    // Create synced file B and unsynced-bytes file C, then sync_dir.
    let b = dir.join("b.bin");
    {
        let mut f = fs.open_create_new(&b).unwrap();
        f.write_at(0, b"unsynced-file").unwrap();
        f.sync_data().unwrap();
    }
    let c = dir.join("c.bin");
    {
        let mut f = fs.open_create_new(&c).unwrap();
        f.write_at(0, b"unsynced-bytes").unwrap();
        // Deliberately omit f.sync_data()!
    }
    fs.sync_dir(dir).unwrap(); // c is in durable dir, but its bytes are unsynced.
    // Rename b -> d without sync_dir.
    let d = dir.join("d.bin");
    fs.rename(&b, &d).unwrap();

    let crashed = fs.clone_for_crash_recovery();
    assert_eq!(crashed.read_raw(&a).as_deref(), Some(b"durable".as_slice()));
    // c's directory entry was synced, but its unsynced write bytes were lost!
    assert_eq!(crashed.read_raw(&c).as_deref(), Some(b"".as_slice()));
    // Unsynced rename b -> d was lost; b was synced into dir before the rename.
    assert!(crashed.exists(&b));
    assert!(!crashed.exists(&d));
}

#[test]
fn crash_at_every_apply_and_gc_syscall_recovers_atomically() {
    let db_dir = Path::new("/db");
    let seg_dir = db_dir.join(SEGMENTS_DIR_NAME);
    let cfg = test_config();

    // Build a base DB with version 1 committed.
    let base_fs = MemStoreFs::new();
    {
        let (store, _) = SegmentStore::open_with_fs(db_dir, base_fs.clone(), cfg.clone()).unwrap();
        let mut tx = store.begin_apply().unwrap();
        tx.put(DatabaseRelation::ObjectName, b"k1", b"v1").unwrap();
        tx.put(
            DatabaseRelation::ObjectPropvalues,
            b"big",
            &vec![b'1'; 1024],
        )
        .unwrap();
        tx.commit_durable(1, &[1; SEQUENCE_COUNT]).unwrap();
    }

    // Dynamically sweep EVERY write/sync/rename/sync_dir syscall of version 2 apply,
    // continuing until the injected fault is no longer reached (covering BOTH MANIFEST.0
    // and MANIFEST.1 writes, renames, and directory syncs).
    for op in [
        FaultOp::Write,
        FaultOp::SyncData,
        FaultOp::Rename,
        FaultOp::SyncDir,
    ] {
        let mut countdown = 0usize;
        loop {
            let fs = base_fs.clone_for_crash_recovery();
            let (store, _) = SegmentStore::open_with_fs(db_dir, fs.clone(), cfg.clone()).unwrap();
            fs.inject_fault(op, countdown, io::ErrorKind::Other);

            let res = (|| -> Result<(), String> {
                let mut tx = store.begin_apply()?;
                tx.put(DatabaseRelation::ObjectName, b"k1", b"v2")?;
                tx.put(
                    DatabaseRelation::ObjectPropvalues,
                    b"big",
                    &vec![b'2'; 1024],
                )?;
                tx.commit_durable(2, &[2; SEQUENCE_COUNT])
            })();
            let hit = fs.take_fault_hit();
            fs.clear_fault();

            // Simulate sudden power loss (drops unsynced writes and unsynced renames).
            let crashed_fs = fs.clone_for_crash_recovery();
            drop(store);

            let (reopened, _) =
                SegmentStore::open_with_fs(db_dir, crashed_fs.clone(), cfg.clone()).unwrap();
            let ver = reopened.metadata().unwrap().applied_version;
            assert!(
                ver == 1 || ver == 2,
                "unexpected version {ver} after fault {op:?}#{countdown} (res={res:?})"
            );
            let k1 = reopened
                .get(DatabaseRelation::ObjectName, b"k1")
                .unwrap()
                .unwrap();
            let big = reopened
                .get(DatabaseRelation::ObjectPropvalues, b"big")
                .unwrap()
                .unwrap();
            if ver == 1 {
                assert_eq!(k1.as_ref(), b"v1");
                assert_eq!(big.as_ref(), vec![b'1'; 1024].as_slice());
            } else {
                assert_eq!(k1.as_ref(), b"v2");
                assert_eq!(big.as_ref(), vec![b'2'; 1024].as_slice());
            }

            // No leftover `.tmp` files remain after reopen.
            for p in crashed_fs.list_dir(&seg_dir).unwrap() {
                assert!(
                    !p.to_string_lossy().ends_with(".tmp"),
                    "leftover tmp file after recovery: {}",
                    p.display()
                );
            }

            if !hit {
                break;
            }
            countdown += 1;
            assert!(
                countdown < 100,
                "unexpectedly many {op:?} syscalls during apply"
            );
        }
        assert!(
            countdown > 0,
            "expected at least one {op:?} syscall during apply"
        );
    }

    // Dynamically sweep EVERY write/sync/rename/sync_dir syscall of a GC compact() pass.
    let gc_base_fs = MemStoreFs::new();
    {
        let (store, _) =
            SegmentStore::open_with_fs(db_dir, gc_base_fs.clone(), cfg.clone()).unwrap();
        for v in 1..=3u64 {
            let mut tx = store.begin_apply().unwrap();
            tx.put(
                DatabaseRelation::ObjectName,
                b"hot",
                format!("val-{v}").as_bytes(),
            )
            .unwrap();
            tx.put(
                DatabaseRelation::ObjectPropvalues,
                format!("keep-{v}").as_bytes(),
                &vec![v as u8; 512],
            )
            .unwrap();
            tx.commit_durable(v, &[v as i64; SEQUENCE_COUNT]).unwrap();
        }
    }
    for op in [
        FaultOp::Write,
        FaultOp::SyncData,
        FaultOp::Rename,
        FaultOp::SyncDir,
    ] {
        let mut countdown = 0usize;
        loop {
            let fs = gc_base_fs.clone_for_crash_recovery();
            let (store, _) = SegmentStore::open_with_fs(db_dir, fs.clone(), cfg.clone()).unwrap();
            fs.inject_fault(op, countdown, io::ErrorKind::Other);
            let _ = store.compact();
            let hit = fs.take_fault_hit();
            fs.clear_fault();

            let crashed_fs = fs.clone_for_crash_recovery();
            drop(store);
            let (reopened, _) =
                SegmentStore::open_with_fs(db_dir, crashed_fs.clone(), cfg.clone()).unwrap();
            assert_eq!(reopened.metadata().unwrap().applied_version, 3);
            assert_eq!(
                reopened
                    .get(DatabaseRelation::ObjectName, b"hot")
                    .unwrap()
                    .as_deref(),
                Some(b"val-3".as_slice())
            );
            for v in 1..=3u64 {
                assert_eq!(
                    reopened
                        .get(
                            DatabaseRelation::ObjectPropvalues,
                            format!("keep-{v}").as_bytes()
                        )
                        .unwrap()
                        .as_deref(),
                    Some(vec![v as u8; 512].as_slice())
                );
            }

            if !hit {
                break;
            }
            countdown += 1;
            assert!(
                countdown < 100,
                "unexpectedly many {op:?} syscalls during GC compact"
            );
        }
        assert!(
            countdown > 0,
            "expected at least one {op:?} syscall during GC compact"
        );
    }
}

#[test]
fn partial_manifest_failure_latches_fatal_and_recovers_cleanly() {
    let db_dir = Path::new("/db");
    let seg_dir = db_dir.join(SEGMENTS_DIR_NAME);
    let cfg = test_config();

    for (op, suffix) in [
        (FaultOp::SyncData, "MANIFEST.1.tmp"),
        (FaultOp::Rename, MANIFEST_1_NAME),
    ] {
        let fs = MemStoreFs::new();
        let (store, _) = SegmentStore::open_with_fs(db_dir, fs.clone(), cfg.clone()).unwrap();

        {
            let mut tx = store.begin_apply().unwrap();
            tx.put(DatabaseRelation::ObjectName, b"k1", b"v1").unwrap();
            tx.put(
                DatabaseRelation::ObjectPropvalues,
                b"big",
                &vec![b'1'; 1024],
            )
            .unwrap();
            tx.commit_durable(1, &[1; SEQUENCE_COUNT]).unwrap();
        }

        // Fail while writing MANIFEST.1 after MANIFEST.0 has already been synced and renamed.
        fs.inject_fault_on_suffix(op, suffix, io::ErrorKind::Other);
        let err = (|| -> Result<(), String> {
            let mut tx = store.begin_apply()?;
            tx.put(DatabaseRelation::ObjectName, b"k1", b"v2")?;
            tx.put(
                DatabaseRelation::ObjectPropvalues,
                b"big",
                &vec![b'2'; 1024],
            )?;
            tx.commit_durable(2, &[2; SEQUENCE_COUNT])
        })();
        assert!(
            err.is_err(),
            "expected failure on {op:?}({suffix}), got {err:?}"
        );
        assert!(fs.take_fault_hit(), "fault on {op:?}({suffix}) was not hit");
        fs.clear_fault();

        // Continued mutation against the live store MUST be refused so segment IDs are never
        // reused or overwritten on top of files referenced by on-disk MANIFEST.0.
        assert!(
            store.begin_apply().is_err(),
            "begin_apply must fail after fatal manifest commit error"
        );
        assert!(
            store.compact().is_err(),
            "compact must fail after fatal manifest commit error"
        );

        // Crash and reopen: MANIFEST.0 is durable at version 2 and all its segments are intact.
        let crashed_fs = fs.clone_for_crash_recovery();
        drop(store);
        let (reopened, _) =
            SegmentStore::open_with_fs(db_dir, crashed_fs.clone(), cfg.clone()).unwrap();
        assert_eq!(reopened.metadata().unwrap().applied_version, 2);
        assert_eq!(
            reopened
                .get(DatabaseRelation::ObjectName, b"k1")
                .unwrap()
                .as_deref(),
            Some(b"v2".as_slice())
        );
        assert_eq!(
            reopened
                .get(DatabaseRelation::ObjectPropvalues, b"big")
                .unwrap()
                .as_deref(),
            Some(vec![b'2'; 1024].as_slice())
        );
        // Reopen also repaired MANIFEST.1 so both copies match again.
        assert_eq!(
            crashed_fs.read_raw(&seg_dir.join(MANIFEST_0_NAME)),
            crashed_fs.read_raw(&seg_dir.join(MANIFEST_1_NAME))
        );

        // Fresh writes after reopen succeed normally.
        let mut tx = reopened.begin_apply().unwrap();
        tx.put(DatabaseRelation::ObjectName, b"k1", b"v3").unwrap();
        tx.commit_durable(3, &[3; SEQUENCE_COUNT]).unwrap();
        assert_eq!(reopened.metadata().unwrap().applied_version, 3);
    }
}

#[test]
fn concurrent_get_and_scan_during_gc_never_sees_missing_segment() {
    let fs = MemStoreFs::new();
    let db_dir = Path::new("/db");
    let cfg = test_config();
    let (store, _) = SegmentStore::open_with_fs(db_dir, fs, cfg).unwrap();
    let store = Arc::new(store);

    // Seed 24 live keys across small and large tiers.
    {
        let mut tx = store.begin_apply().unwrap();
        for i in 0..12usize {
            tx.put(
                DatabaseRelation::ObjectName,
                format!("small-{i}").as_bytes(),
                format!("v0-{i}").as_bytes(),
            )
            .unwrap();
            tx.put(
                DatabaseRelation::ObjectPropvalues,
                format!("large-{i}").as_bytes(),
                &vec![i as u8; 512],
            )
            .unwrap();
        }
        tx.commit_durable(1, &[1; SEQUENCE_COUNT]).unwrap();
    }

    let stop = Arc::new(AtomicBool::new(false));
    let total_reads = Arc::new(AtomicUsize::new(0));
    let mut readers = Vec::new();
    for _ in 0..2 {
        let store = Arc::clone(&store);
        let stop = Arc::clone(&stop);
        let total_reads = Arc::clone(&total_reads);
        readers.push(thread::spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                for i in 0..12usize {
                    let s = store
                        .get(
                            DatabaseRelation::ObjectName,
                            format!("small-{i}").as_bytes(),
                        )
                        .expect("concurrent get(small) must not fail during GC");
                    assert!(s.is_some(), "live small key vanished during GC");
                    let l = store
                        .get(
                            DatabaseRelation::ObjectPropvalues,
                            format!("large-{i}").as_bytes(),
                        )
                        .expect("concurrent get(large) must not fail during GC");
                    assert!(l.is_some(), "live large key vanished during GC");
                    total_reads.fetch_add(2, Ordering::Relaxed);
                }
                let mut scanned = 0usize;
                store
                    .scan_relation(DatabaseRelation::ObjectPropvalues, &mut |_, _| {
                        scanned += 1;
                        Ok(())
                    })
                    .expect("concurrent scan_relation must not fail during GC");
                assert_eq!(scanned, 12);
                total_reads.fetch_add(1, Ordering::Relaxed);
            }
        }));
    }

    // Repeatedly overwrite subsets of keys and force GC compaction while readers hammer the store.
    for v in 2..=45u64 {
        {
            let mut tx = store.begin_apply().unwrap();
            for i in 0..6usize {
                let idx = ((v as usize) + i) % 12;
                tx.put(
                    DatabaseRelation::ObjectName,
                    format!("small-{idx}").as_bytes(),
                    format!("v{v}-{idx}").as_bytes(),
                )
                .unwrap();
                tx.put(
                    DatabaseRelation::ObjectPropvalues,
                    format!("large-{idx}").as_bytes(),
                    &vec![(v % 251) as u8; 512],
                )
                .unwrap();
            }
            tx.commit_durable(v, &[v as i64; SEQUENCE_COUNT]).unwrap();
        }
        store.compact().unwrap();
    }

    stop.store(true, Ordering::Relaxed);
    for h in readers {
        h.join().unwrap();
    }
    assert!(
        total_reads.load(Ordering::Relaxed) > 100,
        "expected concurrent readers to execute many reads during GC"
    );
}

#[test]
fn enospc_during_gc_leaves_committed_state_intact() {
    let fs = MemStoreFs::new();
    let db_dir = Path::new("/db");
    let cfg = test_config();

    let (store, _) = SegmentStore::open_with_fs(db_dir, fs.clone(), cfg.clone()).unwrap();
    // Create fragmented segments with live + dead data.
    for v in 1..=4u64 {
        let mut tx = store.begin_apply().unwrap();
        tx.put(
            DatabaseRelation::ObjectPropvalues,
            b"hot",
            &vec![v as u8; 1024],
        )
        .unwrap();
        tx.put(
            DatabaseRelation::ObjectPropvalues,
            format!("cold-{v}").as_bytes(),
            &vec![b'C'; 512],
        )
        .unwrap();
        tx.commit_durable(v, &[v as i64; SEQUENCE_COUNT]).unwrap();
    }

    // Inject StorageFull during compact(): must fail cleanly without corrupting state.
    fs.inject_fault(FaultOp::Write, 1, io::ErrorKind::StorageFull);
    let compact_res = store.compact();
    assert!(compact_res.is_err(), "expected compact to report ENOSPC");
    fs.clear_fault();

    let crashed_fs = fs.clone_for_crash_recovery();
    drop(store);

    let (reopened, _) = SegmentStore::open_with_fs(db_dir, crashed_fs, cfg).unwrap();
    assert_eq!(reopened.metadata().unwrap().applied_version, 4);
    assert_eq!(
        reopened
            .get(DatabaseRelation::ObjectPropvalues, b"hot")
            .unwrap()
            .as_deref(),
        Some(vec![4u8; 1024].as_slice())
    );
    for v in 1..=4u64 {
        assert_eq!(
            reopened
                .get(
                    DatabaseRelation::ObjectPropvalues,
                    format!("cold-{v}").as_bytes()
                )
                .unwrap()
                .as_deref(),
            Some(vec![b'C'; 512].as_slice())
        );
    }
}

#[test]
fn four_bucket_packing_bounds_segments_in_both_small_and_large_tiers() {
    let fs = MemStoreFs::new();
    let db_dir = Path::new("/db");
    let cfg = test_config();

    let (store, _) = SegmentStore::open_with_fs(db_dir, fs.clone(), cfg.clone()).unwrap();
    // 40 single-key Small applies + 40 single-key Large applies (512 B > 256 B threshold).
    for v in 1..=40u64 {
        let mut tx = store.begin_apply().unwrap();
        tx.put(
            DatabaseRelation::ObjectName,
            format!("s-{v}").as_bytes(),
            b"small-live",
        )
        .unwrap();
        tx.put(
            DatabaseRelation::ObjectPropvalues,
            format!("l-{v}").as_bytes(),
            &vec![(v % 251) as u8; 512],
        )
        .unwrap();
        tx.commit_durable(v, &[v as i64; SEQUENCE_COUNT]).unwrap();
    }

    // Without packing across both tiers we would have 80 segment files; 4-bucket packing
    // must keep total segment count strictly bounded well below 80.
    assert!(
        store.segment_count() <= 24,
        "expected bounded segment count in both tiers, got {}",
        store.segment_count()
    );
    let (gc_cycles, _) = store.gc_stats();
    assert!(gc_cycles > 0);

    // Reopen and verify all 80 live entries survived packing.
    drop(store);
    let (reopened, _) = SegmentStore::open_with_fs(db_dir, fs, cfg).unwrap();
    let all = collect_all(&reopened);
    assert_eq!(all.len(), 80);
}

#[test]
fn tombstone_pruning_prevents_resurrection_and_does_not_thrash() {
    let fs = MemStoreFs::new();
    let db_dir = Path::new("/db");
    let cfg = SegmentStoreConfig {
        tier_threshold_bytes: 256,
        target_segment_bytes: 64 * 1024,
        pack_size_bytes: 32 * 1024,
        pack_bucket_trigger: 100, // disable packing so segments stay distinct for this test
        gc_live_ratio: 0.50,
        gc_min_reclaim_small_bytes: 100 * 1024, // prevent auto frag GC on cold seg-1
        gc_min_reclaim_large_bytes: 100 * 1024,
        gc_min_budget_bytes: 64 * 1024,
        gc_catchup_factor: 1.5,
        tombstone_prune_threshold: 4,
    };

    let (store, _) = SegmentStore::open_with_fs(db_dir, fs.clone(), cfg.clone()).unwrap();

    // seg-1: cold keys + key `victim_old` that will later be deleted.
    {
        let mut tx = store.begin_apply().unwrap();
        for i in 0..20 {
            tx.put(
                DatabaseRelation::ObjectName,
                format!("cold-{i}").as_bytes(),
                b"cold-value",
            )
            .unwrap();
        }
        tx.put(DatabaseRelation::ObjectName, b"victim_old", b"old-val")
            .unwrap();
        tx.commit_durable(1, &[1; SEQUENCE_COUNT]).unwrap();
    }

    // seg-2: temporary keys `tmp-0..tmp-5` that do NOT exist in seg-1.
    {
        let mut tx = store.begin_apply().unwrap();
        for i in 0..6 {
            tx.put(
                DatabaseRelation::ObjectName,
                format!("tmp-{i}").as_bytes(),
                b"temp-val",
            )
            .unwrap();
        }
        tx.commit_durable(2, &[2; SEQUENCE_COUNT]).unwrap();
    }

    // seg-3: delete `victim_old` (exists in seg-1 -> MUST be retained!) and `tmp-0..tmp-5`
    // (seg-2 becomes 100% dead and dropped for free -> tombstones for `tmp-*` have NO older Put
    // in seg-1, so index-assisted pruning MUST drop all 6 while keeping `victim_old`!).
    {
        let mut tx = store.begin_apply().unwrap();
        tx.delete(DatabaseRelation::ObjectName, b"victim_old")
            .unwrap();
        for i in 0..6 {
            tx.delete(DatabaseRelation::ObjectName, format!("tmp-{i}").as_bytes())
                .unwrap();
        }
        tx.commit_durable(3, &[3; SEQUENCE_COUNT]).unwrap();
    }

    let (_, prunes_after_3) = store.gc_stats();
    assert_eq!(prunes_after_3, 1, "expected exactly 1 tombstone prune pass");
    // Only `victim_old`'s tombstone should remain (6 `tmp-*` tombstones were pruned without
    // rewriting cold seg-1!).
    assert_eq!(
        store.total_tombstones(),
        1,
        "expected only victim_old tombstone retained"
    );
    // Cold seg-1 must still exist untouched on disk!
    assert!(fs.exists(&db_dir.join(SEGMENTS_DIR_NAME).join(segment_file_name(1))));

    // Subsequent unrelated applies must NOT re-trigger tombstone pruning every cycle.
    for v in 4..=8u64 {
        let mut tx = store.begin_apply().unwrap();
        tx.put(
            DatabaseRelation::ObjectName,
            format!("extra-{v}").as_bytes(),
            b"ok",
        )
        .unwrap();
        tx.commit_durable(v, &[v as i64; SEQUENCE_COUNT]).unwrap();
    }
    let (_, prunes_after_8) = store.gc_stats();
    assert_eq!(
        prunes_after_8, 1,
        "tombstone pruning must not re-fire on subsequent cycles without new deletes"
    );

    // Reopen and verify `victim_old` and `tmp-*` did NOT resurrect!
    drop(store);
    let (reopened, _) = SegmentStore::open_with_fs(db_dir, fs, cfg).unwrap();
    assert!(
        reopened
            .get(DatabaseRelation::ObjectName, b"victim_old")
            .unwrap()
            .is_none(),
        "victim_old must not resurrect on reopen"
    );
    for i in 0..6 {
        assert!(
            reopened
                .get(DatabaseRelation::ObjectName, format!("tmp-{i}").as_bytes())
                .unwrap()
                .is_none()
        );
    }
    for i in 0..20 {
        assert_eq!(
            reopened
                .get(DatabaseRelation::ObjectName, format!("cold-{i}").as_bytes())
                .unwrap()
                .as_deref(),
            Some(b"cold-value".as_slice())
        );
    }
}

#[test]
fn hardlink_backup_and_unlink_pin_isolate_from_gc() {
    let fs = MemStoreFs::new();
    let db_dir = Path::new("/db");
    let backup_db_dir = Path::new("/backup");
    let cfg = test_config();

    let (store, _) = SegmentStore::open_with_fs(db_dir, fs.clone(), cfg.clone()).unwrap();
    {
        let mut tx = store.begin_apply().unwrap();
        tx.put(DatabaseRelation::ObjectName, b"k", b"v1").unwrap();
        tx.put(DatabaseRelation::ObjectPropvalues, b"b", &vec![1u8; 1024])
            .unwrap();
        tx.commit_durable(1, &[1; SEQUENCE_COUNT]).unwrap();
    }

    // Take hardlink backup at version 1.
    let backup_ver = store
        .hardlink_backup(&backup_db_dir.join(SEGMENTS_DIR_NAME))
        .unwrap();
    assert_eq!(backup_ver, 1);

    // Pin unlinks, overwrite everything, compact: old segment files must remain on disk until unpin.
    let pin = store.pin_unlinks();
    let files_before = fs.file_count_in(&db_dir.join(SEGMENTS_DIR_NAME));
    {
        let mut tx = store.begin_apply().unwrap();
        tx.put(DatabaseRelation::ObjectName, b"k", b"v2").unwrap();
        tx.put(DatabaseRelation::ObjectPropvalues, b"b", &vec![2u8; 1024])
            .unwrap();
        tx.commit_durable(2, &[2; SEQUENCE_COUNT]).unwrap();
    }
    store.compact().unwrap();
    let files_while_pinned = fs.file_count_in(&db_dir.join(SEGMENTS_DIR_NAME));
    assert!(files_while_pinned >= files_before);
    drop(pin);
    let files_after_unpin = fs.file_count_in(&db_dir.join(SEGMENTS_DIR_NAME));
    assert!(files_after_unpin < files_while_pinned);

    // Backup directory opens cleanly at version 1 with intact data.
    let (backup_store, fresh) = SegmentStore::open_with_fs(backup_db_dir, fs, cfg).unwrap();
    assert!(!fresh);
    assert_eq!(backup_store.metadata().unwrap().applied_version, 1);
    assert_eq!(
        backup_store
            .get(DatabaseRelation::ObjectName, b"k")
            .unwrap()
            .as_deref(),
        Some(b"v1".as_slice())
    );
    assert_eq!(
        backup_store
            .get(DatabaseRelation::ObjectPropvalues, b"b")
            .unwrap()
            .as_deref(),
        Some(vec![1u8; 1024].as_slice())
    );
}

#[test]
fn randomized_put_overwrite_delete_gc_reopen_matches_model() {
    let db_dir = Path::new("/db");
    let cfg = test_config();
    let relations = [
        DatabaseRelation::ObjectName,
        DatabaseRelation::ObjectFlags,
        DatabaseRelation::ObjectPropvalues,
    ];
    let fault_ops = [
        FaultOp::Write,
        FaultOp::SyncData,
        FaultOp::Rename,
        FaultOp::SyncDir,
    ];
    let seeds = [
        0x5EED_C0DEu64,
        0xCAFE_BABEu64,
        0xDEAD_BEEFu64,
        0x1234_5678u64,
        0xA1B2_C3D4u64,
    ];

    let mut total_fault_recoveries = 0usize;
    let mut total_gc_cycles = 0u64;

    for seed in seeds {
        let mut fs = MemStoreFs::new();
        // Exercise short-write retry loops throughout.
        fs.set_short_write_limit(Some(97));
        let mut rng = StdRng::seed_from_u64(seed);
        let mut model: AHashMap<(DatabaseRelation, Vec<u8>), Vec<u8>> = AHashMap::new();
        let mut current_ver = 0u64;
        let mut store = SegmentStore::open_with_fs(db_dir, fs.clone(), cfg.clone())
            .unwrap()
            .0;

        for round in 1..=50u64 {
            let ops_in_tx = rng.random_range(1..=16);
            let mut chosen: AHashMap<(DatabaseRelation, Vec<u8>), Option<Vec<u8>>> =
                AHashMap::new();
            for _ in 0..ops_in_tx {
                let rel = relations[rng.random_range(0..relations.len())];
                let key = format!("key-{:02}", rng.random_range(0..80)).into_bytes();
                if rng.random_range(0..10) < 3 {
                    chosen.insert((rel, key), None);
                } else {
                    let len = if rel == DatabaseRelation::ObjectPropvalues && rng.random_bool(0.5) {
                        rng.random_range(300..900)
                    } else {
                        rng.random_range(4..120)
                    };
                    let mut val = vec![0u8; len];
                    rng.fill_bytes(&mut val[..]);
                    chosen.insert((rel, key), Some(val));
                }
            }

            let next_ver = current_ver + 1;
            let pre_model = model.clone();
            let mut post_model = model.clone();
            for ((rel, key), val_opt) in &chosen {
                match val_opt {
                    Some(val) => {
                        post_model.insert((*rel, key.clone()), val.clone());
                    }
                    None => {
                        post_model.remove(&(*rel, key.clone()));
                    }
                }
            }

            // Inject a fault on ~18% of apply rounds and verify power-loss crash recovery.
            let inject_apply_fault = rng.random_bool(0.18);
            if inject_apply_fault {
                let op = fault_ops[rng.random_range(0..fault_ops.len())];
                let countdown = rng.random_range(0..10);
                fs.inject_fault(op, countdown, io::ErrorKind::Other);
            }

            let apply_res = (|| -> Result<(), String> {
                let mut tx = store.begin_apply()?;
                for ((rel, key), val_opt) in &chosen {
                    match val_opt {
                        Some(val) => tx.put(*rel, key, val)?,
                        None => tx.delete(*rel, key)?,
                    }
                }
                tx.commit_durable(next_ver, &[next_ver as i64; SEQUENCE_COUNT])
            })();
            let hit = fs.take_fault_hit();
            fs.clear_fault();

            if apply_res.is_err() || hit {
                total_fault_recoveries += 1;
                // Simulate sudden power loss (drops unsynced writes and unsynced renames)
                // and reopen from durable state.
                let crashed_fs = fs.clone_for_crash_recovery();
                crashed_fs.set_short_write_limit(Some(97));
                drop(store);
                fs = crashed_fs;
                store = SegmentStore::open_with_fs(db_dir, fs.clone(), cfg.clone())
                    .unwrap()
                    .0;
                let recovered_ver = store.metadata().unwrap().applied_version;
                assert!(
                    recovered_ver == current_ver || recovered_ver == next_ver,
                    "seed {seed:#x} round {round}: unexpected recovered version {recovered_ver} (expected {current_ver} or {next_ver})"
                );
                if recovered_ver == next_ver {
                    current_ver = next_ver;
                    model = post_model;
                } else {
                    model = pre_model;
                }
                assert_eq!(
                    collect_all(&store),
                    model,
                    "seed {seed:#x} round {round}: mismatch after crash recovery at v{recovered_ver}"
                );
                continue;
            }

            current_ver = next_ver;
            model = post_model;

            // Periodically compact, occasionally with an injected fault + crash recovery.
            if round % 8 == 0 {
                let inject_gc_fault = rng.random_bool(0.35);
                if inject_gc_fault {
                    let op = fault_ops[rng.random_range(0..fault_ops.len())];
                    let countdown = rng.random_range(0..8);
                    fs.inject_fault(op, countdown, io::ErrorKind::Other);
                }
                let gc_res = store.compact();
                let gc_hit = fs.take_fault_hit();
                fs.clear_fault();

                if gc_res.is_err() || gc_hit {
                    total_fault_recoveries += 1;
                    let crashed_fs = fs.clone_for_crash_recovery();
                    crashed_fs.set_short_write_limit(Some(97));
                    drop(store);
                    fs = crashed_fs;
                    store = SegmentStore::open_with_fs(db_dir, fs.clone(), cfg.clone())
                        .unwrap()
                        .0;
                    assert_eq!(store.metadata().unwrap().applied_version, current_ver);
                    assert_eq!(
                        collect_all(&store),
                        model,
                        "seed {seed:#x} round {round}: mismatch after GC crash recovery"
                    );
                }
            }

            // Periodically crash-reopen cleanly to verify all synced metadata survives power loss.
            if round % 12 == 0 {
                total_gc_cycles += store.gc_stats().0;
                let crashed_fs = fs.clone_for_crash_recovery();
                crashed_fs.set_short_write_limit(Some(97));
                drop(store);
                fs = crashed_fs;
                store = SegmentStore::open_with_fs(db_dir, fs.clone(), cfg.clone())
                    .unwrap()
                    .0;
                assert_eq!(store.metadata().unwrap().applied_version, current_ver);
                assert_eq!(
                    collect_all(&store),
                    model,
                    "seed {seed:#x} round {round}: mismatch at clean reopen v{current_ver}"
                );
            }
        }

        total_gc_cycles += store.gc_stats().0;
        assert_eq!(collect_all(&store), model);
        for ((rel, key), expected) in &model {
            assert_eq!(
                store.get(*rel, key).unwrap().as_deref(),
                Some(expected.as_slice())
            );
        }
    }

    assert!(
        total_fault_recoveries >= 10,
        "expected randomized test to exercise fault recovery, got {total_fault_recoveries}"
    );
    assert!(
        total_gc_cycles > 0,
        "expected randomized test to run GC cycles"
    );
}

#[test]
fn coalesced_reads_batch_small_records_in_scan_and_gc() {
    let fs = MemStoreFs::new();
    let db_dir = Path::new("/db");
    let cfg = SegmentStoreConfig {
        tier_threshold_bytes: 4096,
        target_segment_bytes: 8 * 1024 * 1024,
        pack_size_bytes: 4 * 1024 * 1024,
        pack_bucket_trigger: 16,
        gc_live_ratio: 0.50,
        gc_min_reclaim_small_bytes: 4096,
        gc_min_reclaim_large_bytes: 4096,
        gc_min_budget_bytes: 8 * 1024 * 1024,
        gc_catchup_factor: 1.5,
        tombstone_prune_threshold: 1000,
    };

    let (store, _) = SegmentStore::open_with_fs(db_dir, fs.clone(), cfg).unwrap();

    // Write 400 x 1 KiB small records into one segment (~410 KiB total).
    {
        let mut tx = store.begin_apply().unwrap();
        for i in 0..400u32 {
            tx.put(
                DatabaseRelation::ObjectPropvalues,
                format!("k-{i:04}").as_bytes(),
                &vec![(i % 251) as u8; 1024],
            )
            .unwrap();
        }
        tx.commit_durable(1, &[1; SEQUENCE_COUNT]).unwrap();
    }

    // Overwrite every odd key so segment 1 is 50% live with 1 KiB gaps between every surviving key.
    {
        let mut tx = store.begin_apply().unwrap();
        for i in (1..400u32).step_by(2) {
            tx.put(
                DatabaseRelation::ObjectPropvalues,
                format!("k-{i:04}").as_bytes(),
                &vec![((i + 7) % 251) as u8; 1024],
            )
            .unwrap();
        }
        tx.commit_durable(2, &[2; SEQUENCE_COUNT]).unwrap();
    }

    // Full scan_all of 400 live records across 2 segments must coalesce into a handful of reads
    // (1 index + 1 coalesced data span per segment = 4 reads), NOT 400 per-record preads!
    let _ = fs.take_read_calls();
    let all = collect_all(&store);
    let scan_reads = fs.take_read_calls();
    assert_eq!(all.len(), 400);
    assert!(
        scan_reads <= 10,
        "expected coalesced scan_all reads <= 10 for 400 records, got {scan_reads}"
    );

    // Compacting 400 live records across 2 segments must also coalesce reads instead of 400 preads.
    let _ = fs.take_read_calls();
    store.compact().unwrap();
    let gc_reads = fs.take_read_calls();
    assert!(
        gc_reads <= 10,
        "expected coalesced GC reads <= 10 for 400 records, got {gc_reads}"
    );
    assert_eq!(collect_all(&store), all);
}
