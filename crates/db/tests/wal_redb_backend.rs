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

//! Integration and crash-recovery tests for the WAL + lazy chunked redb backend (`WalRedb`).

use std::{
    io::{BufRead, BufReader},
    path::Path,
    process::{Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::Duration,
};

use moor_common::{
    model::{
        CommitResult, ObjFlag, ObjectKind, PropFlag, TaskPermissions, VerbArgsSpec, VerbFlag,
        WorldStateSource, loader::SnapshotInterface,
    },
    util::BitEnum,
};
use moor_db::{
    Database, DatabaseBackend, DatabaseConfig, DatabaseOpenError, DatabaseRelation, RedbConfig,
    RedbDurability, TxDB, WalCommitAck, WalConfig,
};
use moor_var::{
    NOTHING, Obj, SYSTEM_OBJECT, Symbol, Var,
    program::{ProgramType, program::Program},
    v_int, v_list, v_str,
};

fn wizard() -> TaskPermissions {
    TaskPermissions::new(SYSTEM_OBJECT, BitEnum::new_with(ObjFlag::Wizard))
}

fn wal_redb_config(commit_ack: WalCommitAck) -> DatabaseConfig {
    DatabaseConfig {
        backend: DatabaseBackend::WalRedb,
        redb: RedbConfig {
            cache_size_bytes: 4 * 1024 * 1024,
            ..RedbConfig::default()
        },
        wal: WalConfig {
            commit_ack,
            segment_size_bytes: 256 * 1024,
            apply_interval_secs: 1,
            apply_wal_bytes: 64 * 1024,
            apply_dirty_keys: 64,
            ..WalConfig::default()
        },
        ..DatabaseConfig::default()
    }
}

fn populate_sample_world(db: &TxDB) -> (Obj, Obj) {
    let mut tx = db.new_world_state().unwrap();
    let parent = tx
        .create_object(
            &wizard(),
            &NOTHING,
            &SYSTEM_OBJECT,
            BitEnum::new_with(ObjFlag::Read) | ObjFlag::Write,
            ObjectKind::NextObjid,
        )
        .unwrap();
    tx.update_property(&wizard(), &parent, Symbol::mk("name"), &v_str("parent"))
        .unwrap();
    let child = tx
        .create_object(
            &wizard(),
            &parent,
            &SYSTEM_OBJECT,
            BitEnum::new_with(ObjFlag::Read) | ObjFlag::Write,
            ObjectKind::NextObjid,
        )
        .unwrap();
    tx.update_property(&wizard(), &child, Symbol::mk("name"), &v_str("child"))
        .unwrap();
    tx.move_object(&wizard(), &child, &parent).unwrap();
    tx.define_property(
        &wizard(),
        &parent,
        &parent,
        Symbol::mk("log"),
        &SYSTEM_OBJECT,
        BitEnum::new_with(PropFlag::Read) | PropFlag::Write,
        Some(v_list(&[v_int(1), v_int(2)])),
    )
    .unwrap();
    tx.define_property(
        &wizard(),
        &parent,
        &parent,
        Symbol::mk("blob"),
        &SYSTEM_OBJECT,
        BitEnum::new_with(PropFlag::Read) | PropFlag::Write,
        Some(v_str("initial")),
    )
    .unwrap();
    tx.update_property(
        &wizard(),
        &child,
        Symbol::mk("blob"),
        &v_str("child-override"),
    )
    .unwrap();
    tx.add_verb(
        &wizard(),
        &parent,
        vec![Symbol::mk("look")],
        &SYSTEM_OBJECT,
        BitEnum::new_with(VerbFlag::Exec),
        VerbArgsSpec::this_none_this(),
        ProgramType::MooR(Program::new()),
    )
    .unwrap();
    tx.set_object_metadata(&wizard(), &parent, Symbol::mk("meta_k"), v_str("meta_v"))
        .unwrap();
    assert!(matches!(tx.commit().unwrap(), CommitResult::Success { .. }));

    // Exercise suffix-only list appends across 20 commits.
    for i in 3..=22 {
        let mut tx = db.new_world_state().unwrap();
        let current = tx
            .retrieve_property(&wizard(), &parent, Symbol::mk("log"))
            .unwrap();
        let next = current.push(&v_int(i)).unwrap();
        tx.update_property(&wizard(), &parent, Symbol::mk("log"), &next)
            .unwrap();
        assert!(matches!(tx.commit().unwrap(), CommitResult::Success { .. }));
    }

    // Exercise chunked blob write (> 16 KiB inline threshold, spanning multiple 60 KiB chunks).
    let mut tx = db.new_world_state().unwrap();
    let big = "ABCD1234".repeat(32 * 1024); // 256 KiB
    tx.update_property(&wizard(), &parent, Symbol::mk("blob"), &v_str(&big))
        .unwrap();
    assert!(matches!(tx.commit().unwrap(), CommitResult::Success { .. }));

    (parent, child)
}

#[derive(Debug, PartialEq)]
struct ExportedObject {
    oid: Obj,
    name: String,
    owner: Obj,
    parent: Obj,
    location: Obj,
    flags: BitEnum<ObjFlag>,
    props: Vec<(Symbol, Option<Var>)>,
    meta: Vec<(Symbol, Var)>,
    verb_count: usize,
}

#[derive(Debug, PartialEq)]
struct ExportDump {
    objects: Vec<ExportedObject>,
}

fn dump_snapshot(snap: &dyn SnapshotInterface) -> ExportDump {
    let mut session = snap.begin_export(&[Symbol::mk("meta_k")]).unwrap();
    let mut objects = Vec::new();
    while let Some(obj) = session.next_object().unwrap() {
        let mut props: Vec<(Symbol, Option<Var>)> = obj
            .properties
            .into_iter()
            .map(|p| (p.definition.name(), p.value))
            .collect();
        props.sort_by_key(|(name, _)| name.as_string());
        let mut meta = obj.metadata;
        meta.sort_by_key(|(k, _)| k.as_string());
        objects.push(ExportedObject {
            oid: obj.oid,
            name: obj.name,
            owner: obj.owner,
            parent: obj.parent,
            location: obj.location,
            flags: obj.flags,
            props,
            meta,
            verb_count: obj.verbs.len(),
        });
    }
    ExportDump { objects }
}

#[test]
fn wal_redb_full_lifecycle_snapshot_equivalence_and_multi_restart() {
    // Populate identical Fjall reference DB to verify InMemorySnapshotLoader matches
    // KvSnapshotLoader identically.
    let fjall_dir = tempfile::tempdir().unwrap();
    let (fjall_db, _) = TxDB::try_open(Some(fjall_dir.path()), DatabaseConfig::default()).unwrap();
    let _ = populate_sample_world(&fjall_db);
    let fjall_snap = fjall_db.create_snapshot().unwrap();
    let fjall_dump = dump_snapshot(fjall_snap.as_ref());
    drop(fjall_snap);
    drop(fjall_db);

    for ack in [WalCommitAck::Async, WalCommitAck::Durable] {
        let tmpdir = tempfile::tempdir().unwrap();
        let path = tmpdir.path();

        let (db, fresh) = TxDB::try_open(Some(path), wal_redb_config(ack)).unwrap();
        assert!(fresh);

        let (parent, child) = populate_sample_world(&db);

        // Zero-disk InMemorySnapshotLoader must match KvSnapshotLoader identically.
        let wal_snap = db.create_snapshot().unwrap();
        let wal_dump = dump_snapshot(wal_snap.as_ref());
        assert_eq!(wal_dump, fjall_dump);

        // Overwrite chunked blob with a 1 MiB value while holding an earlier snapshot,
        // verifying snapshot isolation AND zero-disk export not blocking apply/compact.
        let mut tx = db.new_world_state().unwrap();
        let megabyte = "M00R_BIG".repeat(128 * 1024); // 1 MiB
        tx.update_property(&wizard(), &parent, Symbol::mk("blob"), &v_str(&megabyte))
            .unwrap();
        assert!(matches!(tx.commit().unwrap(), CommitResult::Success { .. }));

        // Held snapshot still sees the 256 KiB payload.
        let held_props = wal_snap.get_property_snapshots(&parent).unwrap();
        let held_blob = held_props
            .iter()
            .find(|p| p.definition.name() == Symbol::mk("blob"))
            .unwrap();
        assert_eq!(held_blob.value, Some(v_str(&"ABCD1234".repeat(32 * 1024))));

        // Compaction must succeed even while an in-memory snapshot is held (no redb read txn!).
        let results = db
            .compact_relations(&[DatabaseRelation::ObjectPropvalues])
            .unwrap();
        assert_eq!(results.len(), 1);
        assert!(
            results[0].error.is_none(),
            "compaction must not fail with held InMemorySnapshotLoader: {:?}",
            results[0].error
        );
        drop(wal_snap);

        // Clean shutdown #1 (applies to redb and trims WAL).
        drop(db);

        // Reopen #1: verify state and continue writing (testing persistent monotonic version
        // continuation & sequence continuation).
        let (reopened1, fresh1) = TxDB::try_open(Some(path), wal_redb_config(ack)).unwrap();
        assert!(!fresh1);
        {
            let tx = reopened1.new_world_state().unwrap();
            assert_eq!(tx.name_of(&wizard(), &parent).unwrap(), "parent");
            assert_eq!(tx.name_of(&wizard(), &child).unwrap(), "child");
            assert_eq!(tx.parent_of(&wizard(), &child).unwrap(), parent);
            assert_eq!(tx.location_of(&wizard(), &child).unwrap(), parent);
            let expected_list: Vec<_> = (1..=22).map(v_int).collect();
            assert_eq!(
                tx.retrieve_property(&wizard(), &parent, Symbol::mk("log"))
                    .unwrap(),
                v_list(&expected_list)
            );
            assert_eq!(
                tx.retrieve_property(&wizard(), &parent, Symbol::mk("blob"))
                    .unwrap(),
                v_str(&megabyte)
            );
        }

        // Shrink blob back to inline, append again, and allocate a new object ID.
        let mut tx = reopened1.new_world_state().unwrap();
        let third = tx
            .create_object(
                &wizard(),
                &NOTHING,
                &SYSTEM_OBJECT,
                BitEnum::new_with(ObjFlag::Read),
                ObjectKind::NextObjid,
            )
            .unwrap();
        assert!(third.id().0 > child.id().0);
        tx.update_property(&wizard(), &parent, Symbol::mk("blob"), &v_str("shrunk"))
            .unwrap();
        let current_log = tx
            .retrieve_property(&wizard(), &parent, Symbol::mk("log"))
            .unwrap();
        tx.update_property(
            &wizard(),
            &parent,
            Symbol::mk("log"),
            &current_log.push(&v_int(23)).unwrap(),
        )
        .unwrap();
        assert!(matches!(tx.commit().unwrap(), CommitResult::Success { .. }));
        reopened1.wait_for_persistence().unwrap();
        drop(reopened1);

        // Reopen #2: verify second-generation writes persisted cleanly.
        let (reopened2, fresh2) = TxDB::try_open(Some(path), wal_redb_config(ack)).unwrap();
        assert!(!fresh2);
        let tx = reopened2.new_world_state().unwrap();
        assert!(tx.valid(&third).unwrap());
        assert_eq!(
            tx.retrieve_property(&wizard(), &parent, Symbol::mk("blob"))
                .unwrap(),
            v_str("shrunk")
        );
        let expected_list: Vec<_> = (1..=23).map(v_int).collect();
        assert_eq!(
            tx.retrieve_property(&wizard(), &parent, Symbol::mk("log"))
                .unwrap(),
            v_list(&expected_list)
        );
    }
}

#[test]
fn wal_redb_concurrent_commits_with_aggressive_apply() {
    let tmpdir = tempfile::tempdir().unwrap();
    let cfg = DatabaseConfig {
        backend: DatabaseBackend::WalRedb,
        redb: RedbConfig {
            cache_size_bytes: 4 * 1024 * 1024,
            ..RedbConfig::default()
        },
        wal: WalConfig {
            commit_ack: WalCommitAck::Async,
            segment_size_bytes: 128 * 1024,
            apply_interval_secs: 1,
            apply_wal_bytes: 16 * 1024,
            apply_dirty_keys: 8,
            ..WalConfig::default()
        },
        ..DatabaseConfig::default()
    };

    let (db, _) = TxDB::try_open(Some(tmpdir.path()), cfg.clone()).unwrap();
    let db = Arc::new(db);

    let mut tx = db.new_world_state().unwrap();
    let root = tx
        .create_object(
            &wizard(),
            &NOTHING,
            &SYSTEM_OBJECT,
            BitEnum::new_with(ObjFlag::Read) | ObjFlag::Write,
            ObjectKind::NextObjid,
        )
        .unwrap();
    for worker in 0..4 {
        tx.define_property(
            &wizard(),
            &root,
            &root,
            Symbol::mk(&format!("worker_{worker}")),
            &SYSTEM_OBJECT,
            BitEnum::new_with(PropFlag::Read) | PropFlag::Write,
            Some(v_int(0)),
        )
        .unwrap();
    }
    assert!(matches!(tx.commit().unwrap(), CommitResult::Success { .. }));

    let rounds_per_worker = 60i64;
    let mut handles = Vec::new();
    for worker in 0..4 {
        let db = Arc::clone(&db);
        handles.push(thread::spawn(move || {
            let prop = Symbol::mk(&format!("worker_{worker}"));
            for expected in 1..=rounds_per_worker {
                loop {
                    let mut tx = db.new_world_state().unwrap();
                    let cur = tx
                        .retrieve_property(&wizard(), &root, prop)
                        .unwrap()
                        .as_integer()
                        .unwrap();
                    assert_eq!(cur, expected - 1);
                    tx.update_property(&wizard(), &root, prop, &v_int(expected))
                        .unwrap();
                    if matches!(tx.commit().unwrap(), CommitResult::Success { .. }) {
                        break;
                    }
                }
            }
        }));
    }
    for h in handles {
        h.join().unwrap();
    }

    db.wait_for_persistence().unwrap();
    drop(db);

    let (reopened, fresh) = TxDB::try_open(Some(tmpdir.path()), cfg).unwrap();
    assert!(!fresh);
    let tx = reopened.new_world_state().unwrap();
    for worker in 0..4 {
        let prop = Symbol::mk(&format!("worker_{worker}"));
        assert_eq!(
            tx.retrieve_property(&wizard(), &root, prop).unwrap(),
            v_int(rounds_per_worker)
        );
    }
}

const CRASH_CHILD_ENV: &str = "MOOR_WAL_CRASH_CHILD_DIR";

fn run_crash_child(dir: &Path) {
    let cfg = DatabaseConfig {
        backend: DatabaseBackend::WalRedb,
        redb: RedbConfig {
            cache_size_bytes: 4 * 1024 * 1024,
            ..RedbConfig::default()
        },
        wal: WalConfig {
            commit_ack: WalCommitAck::Async,
            segment_size_bytes: 256 * 1024,
            apply_interval_secs: 1,
            apply_wal_bytes: 64 * 1024,
            apply_dirty_keys: 16,
            ..WalConfig::default()
        },
        ..DatabaseConfig::default()
    };

    let (db, fresh) = TxDB::try_open(Some(dir), cfg).unwrap();
    let obj = if fresh {
        let mut tx = db.new_world_state().unwrap();
        let o = tx
            .create_object(
                &wizard(),
                &NOTHING,
                &SYSTEM_OBJECT,
                BitEnum::new_with(ObjFlag::Read) | ObjFlag::Write,
                ObjectKind::NextObjid,
            )
            .unwrap();
        tx.define_property(
            &wizard(),
            &o,
            &o,
            Symbol::mk("counter"),
            &SYSTEM_OBJECT,
            BitEnum::new_with(PropFlag::Read) | PropFlag::Write,
            Some(v_int(0)),
        )
        .unwrap();
        tx.define_property(
            &wizard(),
            &o,
            &o,
            Symbol::mk("history"),
            &SYSTEM_OBJECT,
            BitEnum::new_with(PropFlag::Read) | PropFlag::Write,
            Some(v_list(&[])),
        )
        .unwrap();
        tx.define_property(
            &wizard(),
            &o,
            &o,
            Symbol::mk("blob"),
            &SYSTEM_OBJECT,
            BitEnum::new_with(PropFlag::Read) | PropFlag::Write,
            Some(v_str("0")),
        )
        .unwrap();
        assert!(matches!(tx.commit().unwrap(), CommitResult::Success { .. }));
        db.wait_for_persistence().unwrap();
        println!("DURABLE 0");
        o
    } else {
        Obj::mk_id(0)
    };

    let start_counter = {
        let tx = db.new_world_state().unwrap();
        tx.retrieve_property(&wizard(), &obj, Symbol::mk("counter"))
            .unwrap()
            .as_integer()
            .unwrap()
    };

    // Keep writing until parent kills us with SIGKILL.
    for step in (start_counter + 1)..=(start_counter + 5000) {
        let mut tx = db.new_world_state().unwrap();
        let history = tx
            .retrieve_property(&wizard(), &obj, Symbol::mk("history"))
            .unwrap();
        let next_history = history.push(&v_int(step)).unwrap();
        // Every 5th step writes a 128 KiB chunked blob; other steps write a short inline string.
        let blob = if step % 5 == 0 {
            format!("{step:08}").repeat(16 * 1024)
        } else {
            format!("inline-{step}")
        };
        tx.update_property(&wizard(), &obj, Symbol::mk("counter"), &v_int(step))
            .unwrap();
        tx.update_property(&wizard(), &obj, Symbol::mk("history"), &next_history)
            .unwrap();
        tx.update_property(&wizard(), &obj, Symbol::mk("blob"), &v_str(&blob))
            .unwrap();
        assert!(matches!(tx.commit().unwrap(), CommitResult::Success { .. }));

        if step % 10 == 0 {
            db.wait_for_persistence().unwrap();
            println!("DURABLE {step}");
        }
        if step % 35 == 0 {
            let _ = db.compact_relations(&[DatabaseRelation::ObjectPropvalues]);
        }
    }
}

#[test]
fn wal_redb_sigkill_crash_recovery() {
    if let Ok(dir) = std::env::var(CRASH_CHILD_ENV) {
        run_crash_child(Path::new(&dir));
        return;
    }

    let tmpdir = tempfile::tempdir().unwrap();
    let exe = std::env::current_exe().unwrap();
    let mut last_verified_counter = 0i64;

    // Run 3 consecutive SIGKILL crash-and-recover cycles on the same database directory.
    for crash_round in 1..=3 {
        let mut child = Command::new(&exe)
            .arg("--exact")
            .arg("wal_redb_sigkill_crash_recovery")
            .arg("--nocapture")
            .env(CRASH_CHILD_ENV, tmpdir.path())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("failed to spawn crash child");

        let stdout = child.stdout.take().unwrap();
        let reader = BufReader::new(stdout);
        let mut durable_target = last_verified_counter;
        let stop_flag = Arc::new(AtomicBool::new(false));

        let mut seen_durable_milestones = 0usize;
        for line in reader.lines() {
            let Ok(line) = line else {
                break;
            };
            if let Some(rest) = line.strip_prefix("DURABLE ")
                && let Ok(n) = rest.trim().parse::<i64>()
            {
                durable_target = durable_target.max(n);
                seen_durable_milestones += 1;
                if seen_durable_milestones >= 4 {
                    // Let a few extra async writes run in flight right before SIGKILL.
                    thread::sleep(Duration::from_millis(20));
                    child.kill().expect("SIGKILL child");
                    stop_flag.store(true, Ordering::Relaxed);
                    break;
                }
            }
        }
        let _ = child.wait();
        assert!(
            seen_durable_milestones >= 4,
            "crash round {crash_round}: child exited before reaching durable milestones"
        );

        // Reopen in parent and verify atomic consistency & durability of all acked commits.
        let (db, fresh) = TxDB::try_open(Some(tmpdir.path()), wal_redb_config(WalCommitAck::Async))
            .expect("WAL recovery after SIGKILL must succeed");
        assert!(!fresh);

        let tx = db.new_world_state().unwrap();
        let obj = Obj::mk_id(0);
        let recovered_counter = tx
            .retrieve_property(&wizard(), &obj, Symbol::mk("counter"))
            .unwrap()
            .as_integer()
            .unwrap();
        assert!(
            recovered_counter >= durable_target,
            "crash round {crash_round}: lost durable commit (recovered {recovered_counter} < durable {durable_target})"
        );
        let recovered_history = tx
            .retrieve_property(&wizard(), &obj, Symbol::mk("history"))
            .unwrap();
        let expected_history: Vec<_> = (1..=recovered_counter).map(v_int).collect();
        assert_eq!(
            recovered_history,
            v_list(&expected_history),
            "crash round {crash_round}: history list diverged from counter {recovered_counter}"
        );
        let expected_blob = if recovered_counter % 5 == 0 {
            format!("{recovered_counter:08}").repeat(16 * 1024)
        } else {
            format!("inline-{recovered_counter}")
        };
        assert_eq!(
            tx.retrieve_property(&wizard(), &obj, Symbol::mk("blob"))
                .unwrap(),
            v_str(&expected_blob),
            "crash round {crash_round}: blob diverged from counter {recovered_counter}"
        );
        drop(tx);
        drop(db);
        last_verified_counter = recovered_counter;
    }

    assert!(last_verified_counter >= 90);
}

#[test]
fn wal_redb_backend_mismatch_rejected() {
    let wal_dir = tempfile::tempdir().unwrap();
    let (wal_db, _) =
        TxDB::try_open(Some(wal_dir.path()), wal_redb_config(WalCommitAck::Async)).unwrap();
    drop(wal_db);

    let fjall_err = match TxDB::try_open(Some(wal_dir.path()), DatabaseConfig::default()) {
        Ok(_) => panic!("opening wal-redb dir as fjall must fail"),
        Err(e) => e,
    };
    assert!(matches!(fjall_err, DatabaseOpenError::Format { .. }));

    let redb_cfg = DatabaseConfig {
        backend: DatabaseBackend::Redb,
        redb: RedbConfig {
            durability: RedbDurability::Immediate,
            ..RedbConfig::default()
        },
        ..DatabaseConfig::default()
    };
    let redb_err = match TxDB::try_open(Some(wal_dir.path()), redb_cfg.clone()) {
        Ok(_) => panic!("opening wal-redb dir as direct redb must fail"),
        Err(e) => e,
    };
    assert!(matches!(redb_err, DatabaseOpenError::Format { .. }));

    let fjall_dir = tempfile::tempdir().unwrap();
    let (fjall_db, _) = TxDB::try_open(Some(fjall_dir.path()), DatabaseConfig::default()).unwrap();
    drop(fjall_db);
    let err = match TxDB::try_open(Some(fjall_dir.path()), wal_redb_config(WalCommitAck::Async)) {
        Ok(_) => panic!("opening fjall dir as wal-redb must fail"),
        Err(e) => e,
    };
    assert!(matches!(err, DatabaseOpenError::Format { .. }));

    let redb_dir = tempfile::tempdir().unwrap();
    let (redb_db, _) = TxDB::try_open(Some(redb_dir.path()), redb_cfg).unwrap();
    drop(redb_db);
    let err = match TxDB::try_open(Some(redb_dir.path()), wal_redb_config(WalCommitAck::Async)) {
        Ok(_) => panic!("opening direct redb dir as wal-redb must fail"),
        Err(e) => e,
    };
    assert!(matches!(err, DatabaseOpenError::Format { .. }));
}

const REPLAY_TRIM_CHILD_ENV: &str = "MOOR_WAL_REPLAY_TRIM_CHILD_DIR";

fn wal_segment_files(db_dir: &Path) -> Vec<std::path::PathBuf> {
    let wal_dir = db_dir.join("wal");
    let Ok(entries) = std::fs::read_dir(&wal_dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let p = entry.path();
        if p.extension().and_then(|e| e.to_str()) == Some("wal") {
            out.push(p);
        }
    }
    out.sort();
    out
}

fn run_no_apply_child(dir: &Path) {
    // Configure very high apply thresholds so NO background apply occurs before SIGKILL.
    let cfg = DatabaseConfig {
        backend: DatabaseBackend::WalRedb,
        redb: RedbConfig {
            cache_size_bytes: 4 * 1024 * 1024,
            ..RedbConfig::default()
        },
        wal: WalConfig {
            commit_ack: WalCommitAck::Async,
            segment_size_bytes: 64 * 1024,
            apply_interval_secs: 3600,
            apply_wal_bytes: 512 * 1024 * 1024,
            apply_dirty_keys: 100_000,
            max_unapplied_wal_bytes: 512 * 1024 * 1024,
            sync_interval_ms: 0,
        },
        ..DatabaseConfig::default()
    };

    let (db, fresh) = TxDB::try_open(Some(dir), cfg).unwrap();
    assert!(fresh);

    let mut tx = db.new_world_state().unwrap();
    let obj = tx
        .create_object(
            &wizard(),
            &NOTHING,
            &SYSTEM_OBJECT,
            BitEnum::new_with(ObjFlag::Read) | ObjFlag::Write,
            ObjectKind::NextObjid,
        )
        .unwrap();
    tx.define_property(
        &wizard(),
        &obj,
        &obj,
        Symbol::mk("history"),
        &SYSTEM_OBJECT,
        BitEnum::new_with(PropFlag::Read) | PropFlag::Write,
        Some(v_list(&[])),
    )
    .unwrap();
    tx.define_property(
        &wizard(),
        &obj,
        &obj,
        Symbol::mk("blob"),
        &SYSTEM_OBJECT,
        BitEnum::new_with(PropFlag::Read) | PropFlag::Write,
        Some(v_str("initial")),
    )
    .unwrap();
    assert!(matches!(tx.commit().unwrap(), CommitResult::Success { .. }));

    // 20 list appends + a 128 KiB chunked blob write -> spans multiple 64 KiB WAL segments.
    for i in 1..=20i64 {
        let mut tx = db.new_world_state().unwrap();
        let cur = tx
            .retrieve_property(&wizard(), &obj, Symbol::mk("history"))
            .unwrap();
        let next = cur.push(&v_int(i)).unwrap();
        tx.update_property(&wizard(), &obj, Symbol::mk("history"), &next)
            .unwrap();
        if i == 20 {
            let big = "REPLAY00".repeat(16 * 1024); // 128 KiB
            tx.update_property(&wizard(), &obj, Symbol::mk("blob"), &v_str(&big))
                .unwrap();
        }
        assert!(matches!(tx.commit().unwrap(), CommitResult::Success { .. }));
    }

    db.wait_for_persistence().unwrap();
    println!("READY");

    // Wait to be SIGKILLed so Drop (which would apply) never runs.
    loop {
        thread::sleep(Duration::from_secs(60));
    }
}

#[test]
fn wal_redb_restart_applies_replayed_commits_trims_wal_and_replays_zero_next_open() {
    if let Ok(dir) = std::env::var(REPLAY_TRIM_CHILD_ENV) {
        run_no_apply_child(Path::new(&dir));
        return;
    }

    let tmpdir = tempfile::tempdir().unwrap();
    let exe = std::env::current_exe().unwrap();

    // 1. Spawn child that commits 21 txns to WAL only (no apply) and SIGKILL it.
    let mut child = Command::new(&exe)
        .arg("--exact")
        .arg("wal_redb_restart_applies_replayed_commits_trims_wal_and_replays_zero_next_open")
        .arg("--nocapture")
        .env(REPLAY_TRIM_CHILD_ENV, tmpdir.path())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("failed to spawn replay-trim child");

    let stdout = child.stdout.take().unwrap();
    let mut ready = false;
    for line in BufReader::new(stdout).lines().map_while(Result::ok) {
        if line.trim() == "READY" {
            ready = true;
            child.kill().expect("SIGKILL child");
            break;
        }
    }
    let _ = child.wait();
    assert!(ready, "child did not reach READY before exit");

    // Before reopen, WAL must hold unapplied segments.
    let segs_before = wal_segment_files(tmpdir.path());
    assert!(
        !segs_before.is_empty(),
        "expected unapplied WAL segments before restart"
    );

    // Save a copy of the unapplied WAL segments so we can also test the post-commit-pre-trim
    // window below after the store catches up.
    let saved_wal_dir = tempfile::tempdir().unwrap();
    for seg in &segs_before {
        let name = seg.file_name().unwrap();
        std::fs::copy(seg, saved_wal_dir.path().join(name)).unwrap();
    }

    // 2. Restart #1: recovery replays all 21 commits into memory and populates `dirty_log`.
    //    Even with NO new writes and a long timer, the start-time wake must apply the replayed
    //    commits to `world.wal.redb` and trim the WAL completely while running.
    let reopen_cfg = DatabaseConfig {
        backend: DatabaseBackend::WalRedb,
        redb: RedbConfig {
            cache_size_bytes: 4 * 1024 * 1024,
            ..RedbConfig::default()
        },
        wal: WalConfig {
            commit_ack: WalCommitAck::Async,
            segment_size_bytes: 64 * 1024,
            apply_interval_secs: 3600,
            apply_wal_bytes: 512 * 1024 * 1024,
            apply_dirty_keys: 100_000,
            max_unapplied_wal_bytes: 512 * 1024 * 1024,
            sync_interval_ms: 0,
        },
        ..DatabaseConfig::default()
    };
    let (db1, fresh1) = TxDB::try_open(Some(tmpdir.path()), reopen_cfg.clone()).unwrap();
    assert!(!fresh1);

    // Wait for background applier to apply the replayed commits and trim every WAL segment.
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !wal_segment_files(tmpdir.path()).is_empty() {
        assert!(
            std::time::Instant::now() < deadline,
            "WAL segments were not trimmed after restart replay: {:?}",
            wal_segment_files(tmpdir.path())
        );
        thread::sleep(Duration::from_millis(20));
    }

    let expected_list: Vec<_> = (1..=20).map(v_int).collect();
    let expected_blob = "REPLAY00".repeat(16 * 1024);
    {
        let tx = db1.new_world_state().unwrap();
        assert_eq!(
            tx.retrieve_property(&wizard(), &Obj::mk_id(0), Symbol::mk("history"))
                .unwrap(),
            v_list(&expected_list)
        );
        assert_eq!(
            tx.retrieve_property(&wizard(), &Obj::mk_id(0), Symbol::mk("blob"))
                .unwrap(),
            v_str(&expected_blob)
        );
    }
    drop(db1);

    // 3. Restart #2: zero WAL segments exist on disk (0 records to replay); all data must be
    //    served directly from `world.wal.redb`.
    assert!(wal_segment_files(tmpdir.path()).is_empty());
    let (db2, fresh2) = TxDB::try_open(Some(tmpdir.path()), reopen_cfg.clone()).unwrap();
    assert!(!fresh2);
    {
        let tx = db2.new_world_state().unwrap();
        assert_eq!(
            tx.retrieve_property(&wizard(), &Obj::mk_id(0), Symbol::mk("history"))
                .unwrap(),
            v_list(&expected_list)
        );
        assert_eq!(
            tx.retrieve_property(&wizard(), &Obj::mk_id(0), Symbol::mk("blob"))
                .unwrap(),
            v_str(&expected_blob)
        );
    }
    drop(db2);

    // 4. Simulate the post-commit-pre-trim crash window: restore the pre-trim WAL segments
    //    (versions 1..=21) alongside `world.wal.redb` which already has `applied_version = 21`.
    //    Reopen must skip all already-applied WAL records (<= 21), remain consistent, and accept
    //    new commits starting at version 22.
    for entry in std::fs::read_dir(saved_wal_dir.path()).unwrap() {
        let entry = entry.unwrap();
        std::fs::copy(
            entry.path(),
            tmpdir.path().join("wal").join(entry.file_name()),
        )
        .unwrap();
    }
    assert!(!wal_segment_files(tmpdir.path()).is_empty());

    let (db3, fresh3) = TxDB::try_open(Some(tmpdir.path()), reopen_cfg.clone()).unwrap();
    assert!(!fresh3);
    {
        let mut tx = db3.new_world_state().unwrap();
        let cur = tx
            .retrieve_property(&wizard(), &Obj::mk_id(0), Symbol::mk("history"))
            .unwrap();
        assert_eq!(cur, v_list(&expected_list));
        tx.update_property(
            &wizard(),
            &Obj::mk_id(0),
            Symbol::mk("history"),
            &cur.push(&v_int(21)).unwrap(),
        )
        .unwrap();
        assert!(matches!(tx.commit().unwrap(), CommitResult::Success { .. }));
    }
    db3.wait_for_persistence().unwrap();
    drop(db3);

    // Final clean reopen verifies commit 22 persisted and stale WAL segments were trimmed.
    assert!(wal_segment_files(tmpdir.path()).is_empty());
    let (db4, fresh4) = TxDB::try_open(Some(tmpdir.path()), reopen_cfg).unwrap();
    assert!(!fresh4);
    let tx = db4.new_world_state().unwrap();
    let expected_list_21: Vec<_> = (1..=21).map(v_int).collect();
    assert_eq!(
        tx.retrieve_property(&wizard(), &Obj::mk_id(0), Symbol::mk("history"))
            .unwrap(),
        v_list(&expected_list_21)
    );
}

#[test]
fn wal_redb_sync_interval_persists_async_batches() {
    let tmpdir = tempfile::tempdir().unwrap();

    // Async ack with sync_interval_ms = 25 batches syncs and persists cleanly across reopen.
    let ok_cfg = DatabaseConfig {
        backend: DatabaseBackend::WalRedb,
        wal: WalConfig {
            commit_ack: WalCommitAck::Async,
            sync_interval_ms: 25,
            ..WalConfig::default()
        },
        ..DatabaseConfig::default()
    };
    {
        let (db, fresh) = TxDB::try_open(Some(tmpdir.path()), ok_cfg.clone()).unwrap();
        assert!(fresh);
        let mut tx = db.new_world_state().unwrap();
        let obj = tx
            .create_object(
                &wizard(),
                &NOTHING,
                &SYSTEM_OBJECT,
                BitEnum::new(),
                ObjectKind::NextObjid,
            )
            .unwrap();
        tx.define_property(
            &wizard(),
            &obj,
            &obj,
            Symbol::mk("val"),
            &SYSTEM_OBJECT,
            BitEnum::new(),
            Some(v_int(0)),
        )
        .unwrap();
        assert!(matches!(tx.commit().unwrap(), CommitResult::Success { .. }));

        for i in 1..=20i64 {
            let mut tx = db.new_world_state().unwrap();
            tx.update_property(&wizard(), &obj, Symbol::mk("val"), &v_int(i))
                .unwrap();
            assert!(matches!(tx.commit().unwrap(), CommitResult::Success { .. }));
        }
        db.wait_for_persistence().unwrap();
    }

    let (db2, fresh2) = TxDB::try_open(Some(tmpdir.path()), ok_cfg).unwrap();
    assert!(!fresh2);
    let tx = db2.new_world_state().unwrap();
    assert_eq!(
        tx.retrieve_property(&wizard(), &Obj::mk_id(0), Symbol::mk("val"))
            .unwrap(),
        v_int(20)
    );
}

#[test]
fn wal_redb_list_append_admission_reserves_suffix_not_full_list() {
    let tmpdir = tempfile::tempdir().unwrap();
    let seed_items: Vec<_> = (0..1000)
        .map(|i| v_str(&format!("seed-{i:04}-{}", "x".repeat(500))))
        .collect();

    // Seed a ~500 KiB list and close cleanly so it is applied to the backing store.
    let seed_cfg = DatabaseConfig {
        backend: DatabaseBackend::WalRedb,
        wal: WalConfig {
            commit_ack: WalCommitAck::Durable,
            ..WalConfig::default()
        },
        ..DatabaseConfig::default()
    };
    {
        let (db, _) = TxDB::try_open(Some(tmpdir.path()), seed_cfg).unwrap();
        let mut tx = db.new_world_state().unwrap();
        let obj = tx
            .create_object(
                &wizard(),
                &NOTHING,
                &SYSTEM_OBJECT,
                BitEnum::new(),
                ObjectKind::NextObjid,
            )
            .unwrap();
        tx.define_property(
            &wizard(),
            &obj,
            &obj,
            Symbol::mk("big_list"),
            &SYSTEM_OBJECT,
            BitEnum::new(),
            Some(v_list(&seed_items)),
        )
        .unwrap();
        assert!(matches!(tx.commit().unwrap(), CommitResult::Success { .. }));
        db.wait_for_persistence().unwrap();
    }

    // Reopen with a tight 256 KiB unapplied WAL budget (half the size of the full list!) and
    // a long apply interval. If admission charged the full 500 KiB list on each append, the
    // very second append would exhaust the budget and wake the backing-store applier repeatedly.
    let tight_cfg = DatabaseConfig {
        backend: DatabaseBackend::WalRedb,
        wal: WalConfig {
            commit_ack: WalCommitAck::Async,
            sync_interval_ms: 100,
            max_unapplied_wal_bytes: 256 * 1024,
            apply_interval_secs: 60,
            apply_wal_bytes: 64 * 1024 * 1024,
            apply_dirty_keys: 100_000,
            ..WalConfig::default()
        },
        ..DatabaseConfig::default()
    };
    {
        let (db, _) = TxDB::try_open(Some(tmpdir.path()), tight_cfg.clone()).unwrap();
        let applies_before = db.storage_maintenance_stats().unwrap().wal_apply_cycles;

        for i in 0..50usize {
            let mut tx = db.new_world_state().unwrap();
            let cur = tx
                .retrieve_property(&wizard(), &Obj::mk_id(0), Symbol::mk("big_list"))
                .unwrap();
            let next = cur.push(&v_str(&format!("tail-{i:02}"))).unwrap();
            assert_eq!(next.op_hint(), moor_var::OP_HINT_LIST_APPEND);
            tx.update_property(&wizard(), &Obj::mk_id(0), Symbol::mk("big_list"), &next)
                .unwrap();
            assert!(matches!(tx.commit().unwrap(), CommitResult::Success { .. }));
        }

        let applies_during = db.storage_maintenance_stats().unwrap().wal_apply_cycles;
        assert_eq!(
            applies_during, applies_before,
            "suffix-only list appends should not exhaust the 256 KiB WAL budget or wake the applier"
        );
        db.wait_for_persistence().unwrap();
    }

    // Reopen and verify all 1,050 list entries persisted cleanly.
    let (db2, _) = TxDB::try_open(Some(tmpdir.path()), tight_cfg).unwrap();
    let tx = db2.new_world_state().unwrap();
    let recovered = tx
        .retrieve_property(&wizard(), &Obj::mk_id(0), Symbol::mk("big_list"))
        .unwrap();
    let mut expected = seed_items;
    for i in 0..50usize {
        expected.push(v_str(&format!("tail-{i:02}")));
    }
    assert_eq!(recovered, v_list(&expected));
}
