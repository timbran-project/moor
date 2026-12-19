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

use crate::{Database, DatabaseConfig, TxDB};
use moor_common::{
    model::{
        ObjAttrs, ObjFlag, ObjectKind, TaskPermissions, ValSet, WorldStateError, WorldStateSource,
    },
    util::BitEnum,
};
use moor_var::{NOTHING, Obj, SYSTEM_OBJECT};

const WIZARD: Obj = Obj::mk_id(2);
const OWNER: Obj = Obj::mk_id(3);
const OTHER: Obj = Obj::mk_id(4);

fn permissions(principal: Obj) -> TaskPermissions {
    TaskPermissions::new(principal, BitEnum::new())
}

fn test_db() -> TxDB {
    let db = TxDB::try_open(None, DatabaseConfig::default()).unwrap().0;
    let mut loader = db.loader_client().unwrap();
    loader
        .create_object(
            ObjectKind::Objid(WIZARD),
            &ObjAttrs::new(WIZARD, NOTHING, NOTHING, ObjFlag::all_flags(), "Wizard"),
        )
        .unwrap();
    loader
        .create_object(
            ObjectKind::Objid(OWNER),
            &ObjAttrs::new(OWNER, NOTHING, NOTHING, BitEnum::new(), "Owner"),
        )
        .unwrap();
    loader
        .create_object(
            ObjectKind::Objid(OTHER),
            &ObjAttrs::new(OTHER, NOTHING, NOTHING, BitEnum::new(), "Other"),
        )
        .unwrap();
    loader
        .create_object(
            ObjectKind::Objid(SYSTEM_OBJECT),
            &ObjAttrs::new(OWNER, NOTHING, NOTHING, BitEnum::new(), "System"),
        )
        .unwrap();
    loader.commit().unwrap();
    db
}

#[test]
fn recycle_object_requires_owner_or_wizard_not_public_write() {
    let db = test_db();
    let mut tx = db.new_world_state().unwrap();
    let obj = tx
        .create_object(
            &permissions(WIZARD),
            &NOTHING,
            &OWNER,
            BitEnum::new_with(ObjFlag::Write),
            ObjectKind::NextObjid,
        )
        .unwrap();

    let err = tx.recycle_object(&permissions(OTHER), &obj).unwrap_err();
    assert!(matches!(err, WorldStateError::ObjectPermissionDenied));
    assert!(tx.valid(&obj).unwrap());

    tx.recycle_object(&permissions(OWNER), &obj).unwrap();
    assert!(!tx.valid(&obj).unwrap());
}

#[test]
fn move_object_rejects_objects_that_do_not_exist() {
    let db = test_db();
    let mut tx = db.new_world_state().unwrap();
    let missing = Obj::mk_id(999);

    for (what, whereto) in [(NOTHING, OTHER), (missing, OTHER), (OWNER, missing)] {
        let result = tx.move_object(&permissions(WIZARD), &what, &whereto);
        assert!(
            matches!(result, Err(WorldStateError::ObjectNotFound(_))),
            "move of {what} to {whereto} gave {result:?}"
        );
    }
    assert!(
        tx.contents_of(&permissions(WIZARD), &OTHER)
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        tx.location_of(&permissions(WIZARD), &OWNER).unwrap(),
        NOTHING
    );

    tx.move_object(&permissions(WIZARD), &OWNER, &OTHER)
        .unwrap();
    tx.move_object(&permissions(WIZARD), &OWNER, &NOTHING)
        .unwrap();
}

#[test]
fn renumber_object_requires_wizard_not_control_of_system_object() {
    let db = test_db();
    let mut tx = db.new_world_state().unwrap();
    let obj = tx
        .create_object(
            &permissions(WIZARD),
            &NOTHING,
            &OWNER,
            BitEnum::new(),
            ObjectKind::NextObjid,
        )
        .unwrap();

    let err = tx
        .renumber_object(
            &permissions(OWNER),
            &obj,
            Some(ObjectKind::Objid(Obj::mk_id(100))),
        )
        .unwrap_err();
    assert!(matches!(err, WorldStateError::ObjectPermissionDenied));
    assert!(tx.valid(&obj).unwrap());

    let new_obj = tx
        .renumber_object(
            &permissions(WIZARD),
            &obj,
            Some(ObjectKind::Objid(Obj::mk_id(100))),
        )
        .unwrap();
    assert_eq!(new_obj, Obj::mk_id(100));
}

fn property_snapshot_fixture() -> (TxDB, Obj, uuid::Uuid) {
    use moor_common::model::{HasUuid, PropFlag};
    use moor_var::{Symbol, v_str};

    let db = test_db();
    let mut tx = db.new_world_state().unwrap();
    let child = tx
        .create_object(
            &permissions(WIZARD),
            &SYSTEM_OBJECT,
            &OWNER,
            BitEnum::new(),
            ObjectKind::NextObjid,
        )
        .unwrap();
    tx.define_property(
        &permissions(WIZARD),
        &SYSTEM_OBJECT,
        &SYSTEM_OBJECT,
        Symbol::mk("title"),
        &WIZARD,
        BitEnum::new_with(PropFlag::Chown),
        Some(v_str("Hello")),
    )
    .unwrap();
    tx.set_property_metadata(
        &permissions(WIZARD),
        &SYSTEM_OBJECT,
        Symbol::mk("title"),
        Symbol::mk("source"),
        v_str("parent"),
    )
    .unwrap();
    let id = tx
        .get_property_info(&permissions(WIZARD), &child, Symbol::mk("title"))
        .unwrap()
        .0
        .uuid();
    tx.commit().unwrap();
    (db, child, id)
}

#[test]
fn property_snapshot_preserves_local_rows_and_holder_metadata() {
    use moor_var::{Symbol, v_str};

    let (db, child, id) = property_snapshot_fixture();
    let mut tx = db.new_world_state().unwrap();
    let before = tx
        .snapshot_property(&permissions(OWNER), &child, id)
        .unwrap();
    assert!(before.value.is_none());
    assert!(before.permissions.is_none());
    assert!(before.metadata.is_empty());
    tx.update_property(
        &permissions(OWNER),
        &child,
        Symbol::mk("title"),
        &v_str("Hello"),
    )
    .unwrap();
    tx.set_property_metadata(
        &permissions(OWNER),
        &child,
        Symbol::mk("title"),
        Symbol::mk("source"),
        v_str("child"),
    )
    .unwrap();
    let explicit = tx
        .snapshot_property(&permissions(OWNER), &child, id)
        .unwrap();
    assert_eq!(explicit.value.unwrap().as_string(), Some("Hello"));
    assert_eq!(explicit.permissions.unwrap().owner(), OWNER);
    assert_eq!(explicit.metadata, [(Symbol::mk("source"), v_str("child"))]);
    tx.clear_property(&permissions(OWNER), &child, Symbol::mk("title"))
        .unwrap();
    let clear = tx
        .snapshot_property(&permissions(OWNER), &child, id)
        .unwrap();
    assert!(clear.value.is_none());
    assert!(clear.permissions.is_some());
    assert_eq!(
        tx.retrieve_property(&permissions(OWNER), &child, Symbol::mk("title"))
            .unwrap()
            .as_string(),
        Some("Hello")
    );
}

#[test]
fn property_snapshot_checks_effective_permissions_without_materializing_them() {
    use moor_common::model::CommitResult;

    let (db, child, id) = property_snapshot_fixture();
    let tx = db.new_world_state().unwrap();
    assert!(matches!(
        tx.snapshot_property(&permissions(OTHER), &child, id),
        Err(WorldStateError::PropertyPermissionDenied)
    ));
    let snapshot = tx
        .snapshot_property(&permissions(OWNER), &child, id)
        .unwrap();
    assert!(snapshot.value.is_none());
    assert!(snapshot.permissions.is_none());
    assert!(matches!(
        tx.commit().unwrap(),
        CommitResult::Success {
            mutations_made: false,
            ..
        }
    ));
}

#[test]
fn property_snapshot_rejects_uuids_outside_current_ancestry() {
    use moor_var::Symbol;

    let (db, child, id) = property_snapshot_fixture();
    let mut tx = db.new_world_state().unwrap();
    tx.update_property(
        &permissions(OWNER),
        &child,
        Symbol::mk("title"),
        &moor_var::v_str("Local"),
    )
    .unwrap();
    tx.change_parent(&permissions(WIZARD), &child, &NOTHING)
        .unwrap();
    assert!(matches!(
        tx.snapshot_property(&permissions(WIZARD), &child, id),
        Err(WorldStateError::PropertyNotFound(_, _))
    ));
    tx.change_parent(&permissions(WIZARD), &child, &SYSTEM_OBJECT)
        .unwrap();
    tx.snapshot_property(&permissions(WIZARD), &child, id)
        .unwrap();
    tx.delete_property(&permissions(WIZARD), &SYSTEM_OBJECT, Symbol::mk("title"))
        .unwrap();
    assert!(matches!(
        tx.snapshot_property(&permissions(WIZARD), &child, id),
        Err(WorldStateError::PropertyNotFound(_, _))
    ));
}

#[test]
fn property_snapshot_observes_only_its_transaction() {
    use moor_var::{Symbol, v_str};

    let (db, child, id) = property_snapshot_fixture();
    let reader = db.new_world_state().unwrap();
    let mut writer = db.new_world_state().unwrap();
    writer
        .update_property(
            &permissions(OWNER),
            &child,
            Symbol::mk("title"),
            &v_str("local"),
        )
        .unwrap();
    assert_eq!(
        writer
            .snapshot_property(&permissions(OWNER), &child, id)
            .unwrap()
            .value
            .unwrap()
            .as_string(),
        Some("local")
    );
    assert!(
        reader
            .snapshot_property(&permissions(OWNER), &child, id)
            .unwrap()
            .value
            .is_none()
    );
    writer.commit().unwrap();
    assert!(
        reader
            .snapshot_property(&permissions(OWNER), &child, id)
            .unwrap()
            .value
            .is_none()
    );
    let fresh = db.new_world_state().unwrap();
    assert_eq!(
        fresh
            .snapshot_property(&permissions(OWNER), &child, id)
            .unwrap()
            .value
            .unwrap()
            .as_string(),
        Some("local")
    );
}

#[test]
fn set_flags_of_requires_wizard_for_privileged_flags() {
    let db = test_db();
    let mut tx = db.new_world_state().unwrap();

    // Non-wizard owner cannot grant Wizard, Programmer, or User on an owned object.
    for flag in [ObjFlag::Wizard, ObjFlag::Programmer, ObjFlag::User] {
        assert_eq!(
            tx.set_flags_of(&permissions(OWNER), &OWNER, BitEnum::new_with(flag)),
            Err(WorldStateError::ObjectPermissionDenied)
        );
    }

    // Wizard grants User and Programmer to OWNER.
    let initial = BitEnum::new_with(ObjFlag::User) | ObjFlag::Programmer;
    tx.set_flags_of(&permissions(WIZARD), &OWNER, initial)
        .unwrap();

    // Non-wizard owner can still toggle Read/Write/Fertile while preserving privileged flags.
    let with_read = initial | ObjFlag::Read;
    tx.set_flags_of(&permissions(OWNER), &OWNER, with_read)
        .unwrap();
    assert_eq!(tx.flags_of(&OWNER).unwrap(), with_read);

    // Non-wizard owner cannot clear existing User or Programmer flags either.
    assert_eq!(
        tx.set_flags_of(
            &permissions(OWNER),
            &OWNER,
            BitEnum::new_with(ObjFlag::Programmer) | ObjFlag::Read,
        ),
        Err(WorldStateError::ObjectPermissionDenied)
    );
    assert_eq!(
        tx.set_flags_of(
            &permissions(OWNER),
            &OWNER,
            BitEnum::new_with(ObjFlag::User) | ObjFlag::Read,
        ),
        Err(WorldStateError::ObjectPermissionDenied)
    );

    // Wizard can clear them.
    tx.set_flags_of(
        &permissions(WIZARD),
        &OWNER,
        BitEnum::new_with(ObjFlag::Read),
    )
    .unwrap();
    assert_eq!(
        tx.flags_of(&OWNER).unwrap(),
        BitEnum::new_with(ObjFlag::Read)
    );
}

#[test]
fn create_object_requires_wizard_for_privileged_flags_and_rejects_invalid_ids() {
    let db = test_db();
    let mut tx = db.new_world_state().unwrap();

    // Non-wizard cannot create an object with Wizard, Programmer, or User flags.
    for flag in [ObjFlag::Wizard, ObjFlag::Programmer, ObjFlag::User] {
        assert_eq!(
            tx.create_object(
                &permissions(OWNER),
                &NOTHING,
                &OWNER,
                BitEnum::new_with(flag),
                ObjectKind::NextObjid,
            ),
            Err(WorldStateError::ObjectPermissionDenied)
        );
    }

    // Non-wizard can create an object with Read/Write/Fertile flags.
    let created = tx
        .create_object(
            &permissions(OWNER),
            &NOTHING,
            &OWNER,
            BitEnum::new_with(ObjFlag::Read) | ObjFlag::Fertile,
            ObjectKind::NextObjid,
        )
        .unwrap();
    assert!(tx.valid(&created).unwrap());

    // Negative and anonymous explicit IDs are rejected even for wizards.
    for bad_id in [NOTHING, Obj::mk_id(-5), Obj::mk_anonymous_generated()] {
        assert_eq!(
            tx.create_object(
                &permissions(WIZARD),
                &NOTHING,
                &WIZARD,
                BitEnum::new(),
                ObjectKind::Objid(bad_id),
            ),
            Err(WorldStateError::ObjectPermissionDenied)
        );
        assert!(!tx.valid(&bad_id).unwrap());
    }
}

#[test]
fn invalid_objects_cannot_be_resurrected_or_mutated() {
    use moor_common::model::{PropAttrs, PropFlag, VerbArgsSpec, VerbAttrs, VerbFlag};
    use moor_var::{Symbol, program::ProgramType, v_int, v_str};
    use uuid::Uuid;

    let db = test_db();
    let mut tx = db.new_world_state().unwrap();
    let recycled = tx
        .create_object(
            &permissions(WIZARD),
            &NOTHING,
            &OWNER,
            BitEnum::new(),
            ObjectKind::NextObjid,
        )
        .unwrap();
    tx.recycle_object(&permissions(WIZARD), &recycled).unwrap();
    assert!(!tx.valid(&recycled).unwrap());
    assert!(!tx.valid(&NOTHING).unwrap());

    for invalid in [NOTHING, recycled] {
        // Flag and built-in property writes must reject and never resurrect the object.
        assert!(matches!(
            tx.set_flags_of(
                &permissions(WIZARD),
                &invalid,
                BitEnum::new_with(ObjFlag::Read)
            ),
            Err(WorldStateError::ObjectNotFound(_))
        ));
        for (prop, val) in [
            ("r", v_int(1)),
            ("w", v_int(1)),
            ("f", v_int(1)),
            ("programmer", v_int(1)),
            ("wizard", v_int(1)),
            ("name", v_str("ghost")),
            ("owner", moor_var::v_obj(WIZARD)),
            ("custom", v_int(1)),
        ] {
            assert!(
                matches!(
                    tx.update_property(&permissions(WIZARD), &invalid, Symbol::mk(prop), &val),
                    Err(WorldStateError::ObjectNotFound(_))
                ),
                "update_property({invalid}, {prop}) should return ObjectNotFound"
            );
        }

        // Structural, property, and verb operations must reject invalid targets.
        assert!(matches!(
            tx.check_recycle_object(&permissions(WIZARD), &invalid),
            Err(WorldStateError::ObjectNotFound(_))
        ));
        assert!(matches!(
            tx.recycle_object(&permissions(WIZARD), &invalid),
            Err(WorldStateError::ObjectNotFound(_))
        ));
        assert!(matches!(
            tx.change_parent(&permissions(WIZARD), &invalid, &SYSTEM_OBJECT),
            Err(WorldStateError::ObjectNotFound(_))
        ));
        if invalid != NOTHING {
            assert!(matches!(
                tx.change_parent(&permissions(WIZARD), &OWNER, &invalid),
                Err(WorldStateError::ObjectNotFound(_))
            ));
        }
        assert!(matches!(
            tx.define_property(
                &permissions(WIZARD),
                &invalid,
                &invalid,
                Symbol::mk("p"),
                &WIZARD,
                PropFlag::rw(),
                Some(v_int(1)),
            ),
            Err(WorldStateError::ObjectNotFound(_))
        ));
        assert!(matches!(
            tx.define_property(
                &permissions(WIZARD),
                &invalid,
                &OWNER,
                Symbol::mk("p"),
                &WIZARD,
                PropFlag::rw(),
                Some(v_int(1)),
            ),
            Err(WorldStateError::ObjectNotFound(_))
        ));
        assert!(matches!(
            tx.delete_property(&permissions(WIZARD), &invalid, Symbol::mk("p")),
            Err(WorldStateError::ObjectNotFound(_))
        ));
        assert!(matches!(
            tx.clear_property(&permissions(WIZARD), &invalid, Symbol::mk("p")),
            Err(WorldStateError::ObjectNotFound(_))
        ));
        assert!(matches!(
            tx.get_property_info(&permissions(WIZARD), &invalid, Symbol::mk("p")),
            Err(WorldStateError::ObjectNotFound(_))
        ));
        assert!(matches!(
            tx.set_property_info(
                &permissions(WIZARD),
                &invalid,
                Symbol::mk("p"),
                PropAttrs::default(),
            ),
            Err(WorldStateError::ObjectNotFound(_))
        ));
        assert!(matches!(
            tx.is_property_clear(&permissions(WIZARD), &invalid, Symbol::mk("p")),
            Err(WorldStateError::ObjectNotFound(_))
        ));
        assert!(matches!(
            tx.add_verb(
                &permissions(WIZARD),
                &invalid,
                vec![Symbol::mk("v")],
                &WIZARD,
                VerbFlag::rxd(),
                VerbArgsSpec::this_none_this(),
                ProgramType::MooR(Default::default()),
            ),
            Err(WorldStateError::ObjectNotFound(_))
        ));
        assert!(matches!(
            tx.remove_verb(&permissions(WIZARD), &invalid, v_str("v")),
            Err(WorldStateError::ObjectNotFound(_))
        ));
        let empty_verb_attrs = VerbAttrs {
            definer: None,
            owner: None,
            names: None,
            flags: None,
            args_spec: None,
            program: None,
        };
        assert!(matches!(
            tx.update_verb(
                &permissions(WIZARD),
                &invalid,
                Symbol::mk("v"),
                empty_verb_attrs.clone(),
            ),
            Err(WorldStateError::ObjectNotFound(_))
        ));
        assert!(matches!(
            tx.update_verb_at_index(&permissions(WIZARD), &invalid, 0, empty_verb_attrs.clone()),
            Err(WorldStateError::ObjectNotFound(_))
        ));
        assert!(matches!(
            tx.update_verb_with_id(
                &permissions(WIZARD),
                &invalid,
                Uuid::new_v4(),
                empty_verb_attrs,
            ),
            Err(WorldStateError::ObjectNotFound(_))
        ));
        assert!(matches!(
            tx.set_verb_metadata(
                &permissions(WIZARD),
                &invalid,
                Uuid::new_v4(),
                Symbol::mk("k"),
                v_int(1),
            ),
            Err(WorldStateError::ObjectNotFound(_))
        ));
        assert!(matches!(
            tx.clear_verb_metadata(
                &permissions(WIZARD),
                &invalid,
                Uuid::new_v4(),
                Symbol::mk("k")
            ),
            Err(WorldStateError::ObjectNotFound(_))
        ));
        assert!(matches!(
            tx.verbs(&permissions(WIZARD), &invalid),
            Err(WorldStateError::ObjectNotFound(_))
        ));
        assert!(matches!(
            tx.properties(&permissions(WIZARD), &invalid),
            Err(WorldStateError::ObjectNotFound(_))
        ));
        assert!(matches!(
            tx.object_bytes(&permissions(WIZARD), &invalid),
            Err(WorldStateError::ObjectNotFound(_))
        ));
        assert!(!tx.valid(&invalid).unwrap());
    }

    // Existing valid objects remain intact after attempting to recycle #-1.
    assert!(tx.valid(&SYSTEM_OBJECT).unwrap());
    assert!(tx.valid(&OWNER).unwrap());
    assert!(
        tx.children_of(&permissions(WIZARD), &SYSTEM_OBJECT)
            .unwrap()
            .is_empty()
    );
}
