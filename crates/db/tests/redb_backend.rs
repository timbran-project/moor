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

//! Integration tests for the redb storage backend.

use moor_common::{
    model::{
        CommitResult, ObjFlag, ObjectKind, PropFlag, TaskPermissions, ValSet, VerbArgsSpec,
        VerbFlag, WorldStateSource,
    },
    util::BitEnum,
};
use moor_db::{
    Database, DatabaseBackend, DatabaseConfig, DatabaseOpenError, DatabaseRelation, RedbConfig,
    RedbDurability, TxDB,
};
use moor_var::{
    NOTHING, SYSTEM_OBJECT, Symbol,
    program::{ProgramType, program::Program},
    v_int, v_list, v_str,
};

fn wizard() -> TaskPermissions {
    TaskPermissions::new(SYSTEM_OBJECT, BitEnum::new_with(ObjFlag::Wizard))
}

fn redb_config(durability: RedbDurability, max_group_commits: usize) -> DatabaseConfig {
    DatabaseConfig {
        backend: DatabaseBackend::Redb,
        redb: RedbConfig {
            cache_size_bytes: 4 * 1024 * 1024,
            durability,
            max_group_commits,
            ..RedbConfig::default()
        },
        ..DatabaseConfig::default()
    }
}

#[test]
fn redb_full_lifecycle_snapshot_export_and_reopen() {
    for durability in [RedbDurability::Immediate, RedbDurability::None] {
        let tmpdir = tempfile::tempdir().unwrap();
        let path = tmpdir.path();

        let (db, fresh) = TxDB::try_open(Some(path), redb_config(durability, 16)).unwrap();
        assert!(fresh);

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
        assert!(matches!(tx.commit().unwrap(), CommitResult::Success { .. }));

        // Exercise repeated list appends (crossing append-chain and grouped commits)
        for i in 3..=20 {
            let mut tx = db.new_world_state().unwrap();
            let current = tx
                .retrieve_property(&wizard(), &parent, Symbol::mk("log"))
                .unwrap();
            let next = current.push(&v_int(i)).unwrap();
            tx.update_property(&wizard(), &parent, Symbol::mk("log"), &next)
                .unwrap();
            assert!(matches!(tx.commit().unwrap(), CommitResult::Success { .. }));
        }

        // Snapshot export must see the full committed state consistently.
        let snapshot = db.create_snapshot().unwrap();
        let mut session = snapshot.begin_export(&[]).unwrap();
        assert_eq!(session.object_count(), 2);
        let mut exported_names = Vec::new();
        while let Some(object) = session.next_object().unwrap() {
            exported_names.push(object.name);
        }
        exported_names.sort();
        assert_eq!(exported_names, vec!["child", "parent"]);
        drop(session);
        drop(snapshot);

        // Clean shutdown must flush Durability::None as well as Durability::Immediate.
        drop(db);

        let (reopened, fresh_after_reopen) =
            TxDB::try_open(Some(path), redb_config(durability, 16)).unwrap();
        assert!(!fresh_after_reopen);

        let tx = reopened.new_world_state().unwrap();
        assert_eq!(tx.name_of(&wizard(), &parent).unwrap(), "parent");
        assert_eq!(tx.name_of(&wizard(), &child).unwrap(), "child");
        assert_eq!(tx.parent_of(&wizard(), &child).unwrap(), parent);
        assert_eq!(tx.location_of(&wizard(), &child).unwrap(), parent);
        let expected_list: Vec<_> = (1..=20).map(v_int).collect();
        assert_eq!(
            tx.retrieve_property(&wizard(), &parent, Symbol::mk("log"))
                .unwrap(),
            v_list(&expected_list)
        );
        assert_eq!(tx.verbs(&wizard(), &parent).unwrap().len(), 1);

        // Next allocated object ID must continue past the persisted sequence.
        drop(tx);
        let mut tx = reopened.new_world_state().unwrap();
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
        assert!(matches!(tx.commit().unwrap(), CommitResult::Success { .. }));
        reopened.wait_for_persistence().unwrap();
    }
}

#[test]
fn redb_handles_repeated_large_property_rewrites_with_small_cache() {
    let tmpdir = tempfile::tempdir().unwrap();
    let (db, _) = TxDB::try_open(
        Some(tmpdir.path()),
        redb_config(RedbDurability::Immediate, 8),
    )
    .unwrap();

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
        Symbol::mk("blob"),
        &SYSTEM_OBJECT,
        BitEnum::new_with(PropFlag::Read) | PropFlag::Write,
        Some(v_str("")),
    )
    .unwrap();
    assert!(matches!(tx.commit().unwrap(), CommitResult::Success { .. }));

    // Rewrite a 1 MiB property 12 times while verifying an earlier snapshot remains isolated.
    let mut held_snapshot = None;
    let mut final_payload = String::new();
    for round in 0..12 {
        let mut tx = db.new_world_state().unwrap();
        let payload = format!("{round:08}").repeat(128 * 1024);
        tx.update_property(&wizard(), &obj, Symbol::mk("blob"), &v_str(&payload))
            .unwrap();
        assert!(matches!(tx.commit().unwrap(), CommitResult::Success { .. }));
        if round == 3 {
            held_snapshot = Some(db.create_snapshot().unwrap());
        }
        final_payload = payload;
    }

    // Held snapshot from round 3 still sees round 3's value.
    let snap = held_snapshot.unwrap();
    let props = snap.get_property_snapshots(&obj).unwrap();
    assert_eq!(props.len(), 1);
    assert_eq!(
        props[0].value,
        Some(v_str(&format!("{:08}", 3).repeat(128 * 1024)))
    );
    drop(snap);

    db.wait_for_persistence().unwrap();
    drop(db);

    let (reopened, _) = TxDB::try_open(
        Some(tmpdir.path()),
        redb_config(RedbDurability::Immediate, 8),
    )
    .unwrap();
    let tx = reopened.new_world_state().unwrap();
    assert_eq!(
        tx.retrieve_property(&wizard(), &obj, Symbol::mk("blob"))
            .unwrap(),
        v_str(&final_payload)
    );
}

#[test]
fn backend_mismatch_is_rejected_cleanly() {
    let fjall_dir = tempfile::tempdir().unwrap();
    let (fjall_db, _) = TxDB::try_open(Some(fjall_dir.path()), DatabaseConfig::default()).unwrap();
    drop(fjall_db);

    let err = match TxDB::try_open(
        Some(fjall_dir.path()),
        redb_config(RedbDurability::Immediate, 16),
    ) {
        Ok(_) => panic!("opening Fjall directory as redb must fail"),
        Err(err) => err,
    };
    assert!(matches!(err, DatabaseOpenError::Format { .. }));

    let redb_dir = tempfile::tempdir().unwrap();
    let (redb_db, _) = TxDB::try_open(
        Some(redb_dir.path()),
        redb_config(RedbDurability::Immediate, 16),
    )
    .unwrap();
    drop(redb_db);

    let err = match TxDB::try_open(Some(redb_dir.path()), DatabaseConfig::default()) {
        Ok(_) => panic!("opening redb directory as Fjall must fail"),
        Err(err) => err,
    };
    assert!(matches!(err, DatabaseOpenError::Format { .. }));
}

#[test]
fn redb_compact_reclaims_space_and_handles_active_snapshot_cleanly() {
    let tmpdir = tempfile::tempdir().unwrap();
    let (db, _) = TxDB::try_open(
        Some(tmpdir.path()),
        redb_config(RedbDurability::Immediate, 8),
    )
    .unwrap();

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
        Symbol::mk("blob"),
        &SYSTEM_OBJECT,
        BitEnum::new_with(PropFlag::Read) | PropFlag::Write,
        Some(v_str(&"A".repeat(2 * 1024 * 1024))),
    )
    .unwrap();
    tx.define_property(
        &wizard(),
        &obj,
        &obj,
        Symbol::mk("keep"),
        &SYSTEM_OBJECT,
        BitEnum::new_with(PropFlag::Read) | PropFlag::Write,
        Some(v_str("survivor")),
    )
    .unwrap();
    assert!(matches!(tx.commit().unwrap(), CommitResult::Success { .. }));

    // Hold an open in-memory snapshot while rewriting the 2 MiB property several times so redb grows.
    let held_snapshot = db.create_snapshot().unwrap();
    for round in 0..4 {
        let mut tx = db.new_world_state().unwrap();
        let payload = format!("{round}").repeat(2 * 1024 * 1024);
        tx.update_property(&wizard(), &obj, Symbol::mk("blob"), &v_str(&payload))
            .unwrap();
        assert!(matches!(tx.commit().unwrap(), CommitResult::Success { .. }));
    }
    // Replace the big blob with a tiny string.
    let mut tx = db.new_world_state().unwrap();
    tx.update_property(&wizard(), &obj, Symbol::mk("blob"), &v_str("tiny"))
        .unwrap();
    assert!(matches!(tx.commit().unwrap(), CommitResult::Success { .. }));
    db.wait_for_persistence().unwrap();

    // Because snapshots read directly from memory via InMemorySnapshotLoader without holding a
    // redb read transaction, compaction succeeds and reclaims freed pages even while a snapshot
    // is open, and the held snapshot remains isolated to its original 2 MiB value.
    let results = db
        .compact_relations(&[
            DatabaseRelation::ObjectPropvalues,
            DatabaseRelation::ObjectName,
        ])
        .unwrap();
    assert_eq!(results.len(), 2);
    assert_eq!(results[0].error, None);
    assert_eq!(results[1].error, None);
    assert!(
        results[0].bytes_reclaimed() > 0,
        "expected compaction to shrink world.redb: before={}, after={}",
        results[0].bytes_before,
        results[0].bytes_after
    );
    // Second relation entry does not double-count reclaimed bytes.
    assert_eq!(results[1].bytes_reclaimed(), 0);

    let held_props = held_snapshot.get_property_snapshots(&obj).unwrap();
    let held_blob = held_props
        .iter()
        .find(|p| p.definition.name() == Symbol::mk("blob"))
        .unwrap();
    assert_eq!(held_blob.value, Some(v_str(&"A".repeat(2 * 1024 * 1024))));
    drop(held_snapshot);

    // Database remains writable and intact after compaction and reopen.
    let mut tx = db.new_world_state().unwrap();
    tx.update_property(&wizard(), &obj, Symbol::mk("keep"), &v_str("after-compact"))
        .unwrap();
    assert!(matches!(tx.commit().unwrap(), CommitResult::Success { .. }));
    drop(db);

    let (reopened, _) = TxDB::try_open(
        Some(tmpdir.path()),
        redb_config(RedbDurability::Immediate, 8),
    )
    .unwrap();
    let tx = reopened.new_world_state().unwrap();
    assert_eq!(
        tx.retrieve_property(&wizard(), &obj, Symbol::mk("blob"))
            .unwrap(),
        v_str("tiny")
    );
    assert_eq!(
        tx.retrieve_property(&wizard(), &obj, Symbol::mk("keep"))
            .unwrap(),
        v_str("after-compact")
    );
}
