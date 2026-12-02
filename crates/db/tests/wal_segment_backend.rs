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

//! Integration and crash-recovery tests for the WAL + log-structured `SegmentStore` backend
//! (`DatabaseBackend::Alvar`).

use std::{
    io::{BufRead, BufReader},
    path::Path,
    process::{Command, Stdio},
    sync::Arc,
    thread,
    time::Duration,
};

use moor_common::{
    model::{CommitResult, ObjFlag, ObjectKind, PropFlag, TaskPermissions, WorldStateSource},
    util::BitEnum,
};
use moor_db::{
    Database, DatabaseBackend, DatabaseConfig, DatabaseOpenError, DatabaseRelation, TxDB,
    WalCommitAck, WalConfig,
};
use moor_var::{NOTHING, Obj, SYSTEM_OBJECT, Symbol, v_int, v_list, v_str};

fn wizard() -> TaskPermissions {
    TaskPermissions::new(SYSTEM_OBJECT, BitEnum::new_with(ObjFlag::Wizard))
}

fn wal_segment_config(commit_ack: WalCommitAck) -> DatabaseConfig {
    DatabaseConfig {
        backend: DatabaseBackend::Alvar,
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

fn wal_segment_files(dir: &Path) -> Vec<std::path::PathBuf> {
    let wal_dir = dir.join("wal");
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

#[test]
fn wal_segment_full_lifecycle_large_blobs_compact_and_reopen() {
    let tmpdir = tempfile::tempdir().unwrap();
    let cfg = wal_segment_config(WalCommitAck::Durable);

    let big_v1 = "A".repeat(256 * 1024);
    let big_v2 = "B".repeat(512 * 1024);

    let (o1, o2) = {
        let (db, fresh) = TxDB::try_open(Some(tmpdir.path()), cfg.clone()).unwrap();
        assert!(fresh);

        let mut tx = db.new_world_state().unwrap();
        let o1 = tx
            .create_object(
                &wizard(),
                &NOTHING,
                &SYSTEM_OBJECT,
                BitEnum::new_with(ObjFlag::Read) | ObjFlag::Write,
                ObjectKind::NextObjid,
            )
            .unwrap();
        let o2 = tx
            .create_object(
                &wizard(),
                &o1,
                &SYSTEM_OBJECT,
                BitEnum::new_with(ObjFlag::Read),
                ObjectKind::NextObjid,
            )
            .unwrap();
        tx.define_property(
            &wizard(),
            &o1,
            &o1,
            Symbol::mk("blob"),
            &SYSTEM_OBJECT,
            BitEnum::new_with(PropFlag::Read) | PropFlag::Write,
            Some(v_str(&big_v1)),
        )
        .unwrap();
        tx.define_property(
            &wizard(),
            &o1,
            &o1,
            Symbol::mk("log"),
            &SYSTEM_OBJECT,
            BitEnum::new_with(PropFlag::Read) | PropFlag::Write,
            Some(v_list(&[v_int(1), v_int(2)])),
        )
        .unwrap();
        tx.define_property(
            &wizard(),
            &o2,
            &o2,
            Symbol::mk("ephemeral"),
            &SYSTEM_OBJECT,
            BitEnum::new_with(PropFlag::Read) | PropFlag::Write,
            Some(v_str("to-be-deleted")),
        )
        .unwrap();
        assert!(matches!(tx.commit().unwrap(), CommitResult::Success { .. }));

        // Append to list several times and overwrite large blob.
        for i in 3..=12i64 {
            let mut tx = db.new_world_state().unwrap();
            let cur = tx
                .retrieve_property(&wizard(), &o1, Symbol::mk("log"))
                .unwrap();
            tx.update_property(
                &wizard(),
                &o1,
                Symbol::mk("log"),
                &cur.push(&v_int(i)).unwrap(),
            )
            .unwrap();
            assert!(matches!(tx.commit().unwrap(), CommitResult::Success { .. }));
        }
        {
            let mut tx = db.new_world_state().unwrap();
            tx.update_property(&wizard(), &o1, Symbol::mk("blob"), &v_str(&big_v2))
                .unwrap();
            tx.delete_property(&wizard(), &o2, Symbol::mk("ephemeral"))
                .unwrap();
            assert!(matches!(tx.commit().unwrap(), CommitResult::Success { .. }));
        }

        // Verify snapshot export and explicit compaction succeed cleanly.
        let snap = db.create_snapshot().unwrap();
        assert!(snap.get_object(&o1).is_ok());
        assert!(snap.get_object(&o2).is_ok());
        drop(snap);

        let compact_res = db.compact_relations(DatabaseRelation::ALL).unwrap();
        assert_eq!(compact_res.len(), DatabaseRelation::ALL.len());
        assert!(compact_res.iter().all(|r| r.error.is_none()));
        (o1, o2)
    };

    // Reopen and verify every object, large blob, appended list, and deleted property.
    let (db2, fresh2) = TxDB::try_open(Some(tmpdir.path()), cfg).unwrap();
    assert!(!fresh2);
    let tx = db2.new_world_state().unwrap();
    assert_eq!(
        tx.retrieve_property(&wizard(), &o1, Symbol::mk("blob"))
            .unwrap(),
        v_str(&big_v2)
    );
    let expected_list: Vec<_> = (1..=12).map(v_int).collect();
    assert_eq!(
        tx.retrieve_property(&wizard(), &o1, Symbol::mk("log"))
            .unwrap(),
        v_list(&expected_list)
    );
    assert!(
        tx.retrieve_property(&wizard(), &o2, Symbol::mk("ephemeral"))
            .is_err()
    );
}

#[test]
fn wal_segment_backend_mismatch_rejected() {
    // 1. Create a alvar database and reject opening it as fjall, redb, or wal-redb.
    let seg_dir = tempfile::tempdir().unwrap();
    {
        let (db, fresh) = TxDB::try_open(
            Some(seg_dir.path()),
            wal_segment_config(WalCommitAck::Async),
        )
        .unwrap();
        assert!(fresh);
        drop(db);
    }

    for other in [
        DatabaseBackend::Fjall,
        DatabaseBackend::Redb,
        DatabaseBackend::WalRedb,
    ] {
        let cfg = DatabaseConfig {
            backend: other,
            ..DatabaseConfig::default()
        };
        match TxDB::try_open(Some(seg_dir.path()), cfg) {
            Err(DatabaseOpenError::Format { .. }) => {}
            Err(e) => panic!("expected Format error opening alvar as {other:?}, got {e:?}"),
            Ok(_) => panic!("opening alvar dir as {other:?} must fail"),
        }
    }

    // 2. Reject opening a Fjall, direct redb, or wal-redb dir as alvar.
    for other in [
        DatabaseBackend::Fjall,
        DatabaseBackend::Redb,
        DatabaseBackend::WalRedb,
    ] {
        let dir = tempfile::tempdir().unwrap();
        {
            let cfg = DatabaseConfig {
                backend: other,
                ..DatabaseConfig::default()
            };
            let (db, _) = TxDB::try_open(Some(dir.path()), cfg).unwrap();
            drop(db);
        }
        match TxDB::try_open(Some(dir.path()), wal_segment_config(WalCommitAck::Async)) {
            Err(DatabaseOpenError::Format { .. }) => {}
            Err(e) => panic!("expected Format error opening {other:?} as alvar, got {e:?}"),
            Ok(_) => panic!("opening {other:?} dir as alvar must fail"),
        }
    }
}

#[test]
fn wal_segment_concurrent_commits_with_aggressive_apply_and_reopen() {
    let tmpdir = tempfile::tempdir().unwrap();
    let cfg = DatabaseConfig {
        backend: DatabaseBackend::Alvar,
        wal: WalConfig {
            commit_ack: WalCommitAck::Async,
            segment_size_bytes: 64 * 1024,
            apply_interval_secs: 1,
            apply_wal_bytes: 16 * 1024,
            apply_dirty_keys: 8,
            ..WalConfig::default()
        },
        ..DatabaseConfig::default()
    };

    let objs: Vec<Obj> = {
        let (db, _) = TxDB::try_open(Some(tmpdir.path()), cfg.clone()).unwrap();
        let db = Arc::new(db);
        let mut objs = Vec::new();
        {
            let mut tx = db.new_world_state().unwrap();
            for i in 0..4 {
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
                    Symbol::mk("val"),
                    &SYSTEM_OBJECT,
                    BitEnum::new_with(PropFlag::Read) | PropFlag::Write,
                    Some(v_int(0)),
                )
                .unwrap();
                tx.define_property(
                    &wizard(),
                    &o,
                    &o,
                    Symbol::mk("big"),
                    &SYSTEM_OBJECT,
                    BitEnum::new_with(PropFlag::Read) | PropFlag::Write,
                    Some(v_str(&format!("init-{i}"))),
                )
                .unwrap();
                objs.push(o);
            }
            assert!(matches!(tx.commit().unwrap(), CommitResult::Success { .. }));
        }

        let mut handles = Vec::new();
        for (idx, &obj) in objs.iter().enumerate() {
            let db = Arc::clone(&db);
            handles.push(thread::spawn(move || {
                for step in 1..=25i64 {
                    let mut tx = db.new_world_state().unwrap();
                    tx.update_property(&wizard(), &obj, Symbol::mk("val"), &v_int(step))
                        .unwrap();
                    if step % 5 == 0 {
                        let payload = format!("{idx}:{step}:{}", "X".repeat(20 * 1024));
                        tx.update_property(&wizard(), &obj, Symbol::mk("big"), &v_str(&payload))
                            .unwrap();
                    }
                    assert!(matches!(tx.commit().unwrap(), CommitResult::Success { .. }));
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        db.wait_for_persistence().unwrap();
        objs
    };

    let (db2, fresh) = TxDB::try_open(Some(tmpdir.path()), cfg).unwrap();
    assert!(!fresh);
    let tx = db2.new_world_state().unwrap();
    for (idx, &obj) in objs.iter().enumerate() {
        assert_eq!(
            tx.retrieve_property(&wizard(), &obj, Symbol::mk("val"))
                .unwrap(),
            v_int(25)
        );
        let expected = format!("{idx}:25:{}", "X".repeat(20 * 1024));
        assert_eq!(
            tx.retrieve_property(&wizard(), &obj, Symbol::mk("big"))
                .unwrap(),
            v_str(&expected)
        );
    }
}

const SIGKILL_CHILD_ENV: &str = "MOOR_WAL_SEGMENT_SIGKILL_CHILD_DIR";

fn run_sigkill_child(dir: &Path) {
    let cfg = DatabaseConfig {
        backend: DatabaseBackend::Alvar,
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
        Some(v_list(&[v_int(1)])),
    )
    .unwrap();
    assert!(matches!(tx.commit().unwrap(), CommitResult::Success { .. }));

    for i in 2..=15i64 {
        let mut tx = db.new_world_state().unwrap();
        let cur = tx
            .retrieve_property(&wizard(), &obj, Symbol::mk("history"))
            .unwrap();
        tx.update_property(
            &wizard(),
            &obj,
            Symbol::mk("history"),
            &cur.push(&v_int(i)).unwrap(),
        )
        .unwrap();
        assert!(matches!(tx.commit().unwrap(), CommitResult::Success { .. }));
    }
    db.wait_for_persistence().unwrap();

    println!("READY");
    // Sleep until parent sends SIGKILL (skipping clean Drop/shutdown).
    std::mem::forget(db);
    thread::sleep(Duration::from_secs(60));
}

#[test]
fn wal_segment_sigkill_crash_recovery_and_wal_trim() {
    if let Ok(dir) = std::env::var(SIGKILL_CHILD_ENV) {
        run_sigkill_child(Path::new(&dir));
        return;
    }

    let tmpdir = tempfile::tempdir().unwrap();
    let exe = std::env::current_exe().unwrap();
    let mut child = Command::new(exe)
        .args([
            "--exact",
            "wal_segment_sigkill_crash_recovery_and_wal_trim",
            "--nocapture",
        ])
        .env(SIGKILL_CHILD_ENV, tmpdir.path())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();

    let stdout = child.stdout.take().unwrap();
    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    loop {
        line.clear();
        let n = reader.read_line(&mut line).unwrap();
        assert!(n > 0, "child exited before READY");
        if line.trim() == "READY" {
            break;
        }
    }

    child.kill().unwrap();
    let _ = child.wait().unwrap();

    // WAL must hold unapplied segments because the child was killed before any apply.
    assert!(!wal_segment_files(tmpdir.path()).is_empty());

    // Reopen must replay WAL, automatically apply to SegmentStore, and trim WAL segments.
    let reopen_cfg = wal_segment_config(WalCommitAck::Async);
    let (db, fresh) = TxDB::try_open(Some(tmpdir.path()), reopen_cfg.clone()).unwrap();
    assert!(!fresh);

    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !wal_segment_files(tmpdir.path()).is_empty() {
        assert!(
            std::time::Instant::now() < deadline,
            "WAL segments not trimmed after alvar restart replay"
        );
        thread::sleep(Duration::from_millis(20));
    }

    let tx = db.new_world_state().unwrap();
    let expected: Vec<_> = (1..=15).map(v_int).collect();
    assert_eq!(
        tx.retrieve_property(&wizard(), &Obj::mk_id(0), Symbol::mk("history"))
            .unwrap(),
        v_list(&expected)
    );
    drop(tx);
    drop(db);

    // Final reopen reads straight from SegmentStore with zero WAL replay.
    assert!(wal_segment_files(tmpdir.path()).is_empty());
    let (db2, fresh2) = TxDB::try_open(Some(tmpdir.path()), reopen_cfg).unwrap();
    assert!(!fresh2);
    let tx2 = db2.new_world_state().unwrap();
    assert_eq!(
        tx2.retrieve_property(&wizard(), &Obj::mk_id(0), Symbol::mk("history"))
            .unwrap(),
        v_list(&expected)
    );
}
