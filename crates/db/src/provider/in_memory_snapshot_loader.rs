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

//! Zero-disk `SnapshotInterface` directly over an immutable `Arc<WorldStateSnapshot>`.
//!
//! Because `MoorDB` holds the published world state in persistent immutable maps in memory,
//! checkpoint export reads directly from the published root across all storage backends —
//! avoiding any storage-engine read transaction, LSM snapshot pinning, or apply/compaction stall.

use std::sync::Arc;

use ahash::AHashMap;
use moor_common::{
    model::{
        HasUuid, Named, ObjAttrs, ObjSet, ObjectRef, PropDef, PropDefs, PropPerms,
        PropertySnapshot, ValSet, VerbDefs, WorldStateError,
        loader::{
            SnapshotExportMetadata, SnapshotExportObject, SnapshotExportSession,
            SnapshotExportVerb, SnapshotInterface,
        },
    },
    util::BitEnum,
};
use moor_var::{NOTHING, Obj, Symbol, Var, program::ProgramType};
use uuid::Uuid;
use zerocopy::IntoBytes;

use crate::{EntityMetadataKey, PropertyKey, VerbKey, engine::moor_db::WorldStateSnapshot};

/// `SnapshotInterface` reading directly from a published in-memory `WorldStateSnapshot`.
pub struct InMemorySnapshotLoader {
    root: Arc<WorldStateSnapshot>,
}

impl InMemorySnapshotLoader {
    pub(crate) fn new(root: Arc<WorldStateSnapshot>) -> Self {
        Self { root }
    }

    fn get_object_owner(&self, objid: &Obj) -> Obj {
        self.root
            .object_owner
            .index_lookup(objid)
            .map(|e| e.value)
            .unwrap_or(NOTHING)
    }

    fn get_object_parent(&self, objid: &Obj) -> Obj {
        self.root
            .object_parent
            .index_lookup(objid)
            .map(|e| e.value)
            .unwrap_or(NOTHING)
    }

    fn get_object_location(&self, objid: &Obj) -> Obj {
        self.root
            .object_location
            .index_lookup(objid)
            .map(|e| e.value)
            .unwrap_or(NOTHING)
    }

    fn get_object_flags(&self, objid: &Obj) -> BitEnum<moor_common::model::ObjFlag> {
        self.root
            .object_flags
            .index_lookup(objid)
            .map(|e| e.value)
            .unwrap_or_default()
    }

    fn get_object_name(&self, objid: &Obj) -> Result<String, WorldStateError> {
        self.root
            .object_name
            .index_lookup(objid)
            .map(|e| e.value.0.clone())
            .ok_or(WorldStateError::ObjectNotFound(ObjectRef::Id(*objid)))
    }

    fn get_ancestors(&self, obj: &Obj, include_self: bool) -> ObjSet {
        let mut ancestors = Vec::new();
        let mut current = *obj;
        if include_self {
            ancestors.push(current);
        }
        for _ in 0..4096 {
            let parent = self.get_object_parent(&current);
            if parent == NOTHING || parent == current {
                break;
            }
            ancestors.push(parent);
            current = parent;
        }
        ObjSet::from_items(&ancestors)
    }

    fn metadata_scan<F>(&self, predicate: F) -> Vec<(Symbol, Var)>
    where
        F: Fn(&EntityMetadataKey) -> bool,
    {
        let mut values = Vec::new();
        for (key, entry) in self.root.entity_metadata.iter() {
            if predicate(key) {
                values.push((key.key(), entry.value.clone()));
            }
        }
        values.sort_by_key(|(k, _)| k.as_string());
        values
    }
}

impl SnapshotInterface for InMemorySnapshotLoader {
    fn begin_export(
        &self,
        metadata_keys: &[Symbol],
    ) -> Result<Box<dyn SnapshotExportSession + '_>, WorldStateError> {
        Ok(Box::new(InMemoryExportSession::new(
            &self.root,
            metadata_keys,
        )))
    }

    fn get_object(&self, objid: &Obj) -> Result<ObjAttrs, WorldStateError> {
        Ok(ObjAttrs::new(
            self.get_object_owner(objid),
            self.get_object_parent(objid),
            self.get_object_location(objid),
            self.get_object_flags(objid),
            &self.get_object_name(objid)?,
        ))
    }

    fn get_object_verbs(&self, objid: &Obj) -> Result<VerbDefs, WorldStateError> {
        Ok(self
            .root
            .object_verbdefs
            .index_lookup(objid)
            .map(|e| e.value.clone())
            .unwrap_or_else(VerbDefs::empty))
    }

    fn get_verb_program(&self, objid: &Obj, uuid: Uuid) -> Result<ProgramType, WorldStateError> {
        let key = VerbKey::new(objid, uuid);
        self.root
            .object_verbs
            .index_lookup(&key)
            .map(|e| e.value.clone())
            .ok_or_else(|| WorldStateError::VerbNotFound(*objid, uuid.to_string()))
    }

    fn get_property_value(
        &self,
        obj: &Obj,
        uuid: Uuid,
    ) -> Result<(Option<Var>, PropPerms), WorldStateError> {
        let key = PropertyKey::new(obj, uuid);
        let value = self
            .root
            .object_propvalues
            .index_lookup(&key)
            .map(|e| e.value.clone());
        let perms = self
            .root
            .object_propflags
            .index_lookup(&key)
            .map(|e| e.value.clone())
            .ok_or_else(|| WorldStateError::PropertyNotFound(*obj, uuid.to_string()))?;
        Ok((value, perms))
    }

    fn get_object_metadata(&self, objid: &Obj) -> Result<Vec<(Symbol, Var)>, WorldStateError> {
        Ok(self.metadata_scan(|k| k.is_object_key_for(*objid)))
    }

    fn get_property_metadata(
        &self,
        objid: &Obj,
        uuid: Uuid,
    ) -> Result<Vec<(Symbol, Var)>, WorldStateError> {
        Ok(self.metadata_scan(|k| k.is_property_key_for(*objid, uuid)))
    }

    fn get_verb_metadata(
        &self,
        objid: &Obj,
        uuid: Uuid,
    ) -> Result<Vec<(Symbol, Var)>, WorldStateError> {
        Ok(self.metadata_scan(|k| k.is_verb_key_for(*objid, uuid)))
    }

    fn get_property_snapshots(&self, this: &Obj) -> Result<Vec<PropertySnapshot>, WorldStateError> {
        let hierarchy = self.get_ancestors(this, true);
        let mut properties = Vec::new();
        for ancestor in hierarchy.iter() {
            let propdefs = self
                .root
                .object_propdefs
                .index_lookup(&ancestor)
                .map(|e| e.value.clone())
                .unwrap_or_else(PropDefs::empty);
            for definition in propdefs.iter() {
                if definition.definer() != ancestor {
                    continue;
                }
                let uuid = definition.uuid();
                let key = PropertyKey::new(this, uuid);
                let value = self
                    .root
                    .object_propvalues
                    .index_lookup(&key)
                    .map(|e| e.value.clone());
                let permissions = self
                    .root
                    .object_propflags
                    .index_lookup(&key)
                    .map(|e| e.value.clone());
                let metadata = self.get_property_metadata(this, uuid)?;
                if ancestor != *this
                    && value.is_none()
                    && permissions.is_none()
                    && metadata.is_empty()
                {
                    continue;
                }
                properties.push(PropertySnapshot {
                    definition,
                    value,
                    permissions,
                    metadata,
                });
            }
        }
        Ok(properties)
    }
}

#[derive(Default)]
struct ObjectMetadataBucket {
    object: Vec<(Symbol, Var)>,
    verbs: AHashMap<Uuid, Vec<(Symbol, Var)>>,
    properties: AHashMap<Uuid, Vec<(Symbol, Var)>>,
}

struct InMemoryExportSession<'a> {
    root: &'a WorldStateSnapshot,
    metadata: Vec<SnapshotExportMetadata>,
    objects: Vec<Obj>,
    cursor: usize,
    /// Map from property UUID -> PropDef (for fast sparse inherited property resolution).
    propdefs_by_uuid: AHashMap<Uuid, PropDef>,
    /// Local property UUIDs present in propvalues/propflags/metadata per object.
    local_prop_uuids: AHashMap<Obj, Vec<Uuid>>,
    /// Pre-bucketed entity metadata per object.
    metadata_by_object: AHashMap<Obj, ObjectMetadataBucket>,
}

impl<'a> InMemoryExportSession<'a> {
    fn new(root: &'a WorldStateSnapshot, metadata_keys: &[Symbol]) -> Self {
        let mut objects: Vec<Obj> = root.object_flags.iter().map(|(oid, _)| *oid).collect();
        objects.sort_unstable_by(|a, b| a.as_bytes().cmp(b.as_bytes()));

        let mut metadata_by_object: AHashMap<Obj, ObjectMetadataBucket> = AHashMap::new();
        let mut local_prop_uuids: AHashMap<Obj, Vec<Uuid>> = AHashMap::new();

        for (mkey, entry) in root.entity_metadata.iter() {
            let bucket = metadata_by_object.entry(mkey.obj()).or_default();
            if mkey.is_object() {
                bucket.object.push((mkey.key(), entry.value.clone()));
            } else if mkey.is_verb()
                && let Some(verb_uuid) = mkey.uuid()
            {
                bucket
                    .verbs
                    .entry(verb_uuid)
                    .or_default()
                    .push((mkey.key(), entry.value.clone()));
            } else if mkey.is_property()
                && let Some(prop_uuid) = mkey.uuid()
            {
                bucket
                    .properties
                    .entry(prop_uuid)
                    .or_default()
                    .push((mkey.key(), entry.value.clone()));
                local_prop_uuids
                    .entry(mkey.obj())
                    .or_default()
                    .push(prop_uuid);
            }
        }

        let mut propdefs_by_uuid = AHashMap::new();
        for (oid, entry) in root.object_propdefs.iter() {
            for def in entry.value.iter() {
                if def.definer() == *oid {
                    propdefs_by_uuid.insert(def.uuid(), def);
                }
            }
        }

        for (pkey, _) in root.object_propvalues.iter() {
            local_prop_uuids
                .entry(pkey.obj())
                .or_default()
                .push(pkey.uuid());
        }
        for (pkey, _) in root.object_propflags.iter() {
            local_prop_uuids
                .entry(pkey.obj())
                .or_default()
                .push(pkey.uuid());
        }
        for uuids in local_prop_uuids.values_mut() {
            uuids.sort_unstable();
            uuids.dedup();
        }

        let mut metadata = Vec::with_capacity(objects.len());
        for &oid in &objects {
            let parent = root
                .object_parent
                .index_lookup(&oid)
                .map(|e| e.value)
                .unwrap_or(NOTHING);
            let mut values = metadata_by_object
                .get(&oid)
                .map(|bucket| {
                    bucket
                        .object
                        .iter()
                        .filter(|(k, _)| metadata_keys.contains(k))
                        .cloned()
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            values.sort_by_key(|(k, _)| k.as_string());
            metadata.push(SnapshotExportMetadata {
                oid,
                parent,
                values,
            });
        }

        Self {
            root,
            metadata,
            objects,
            cursor: 0,
            propdefs_by_uuid,
            local_prop_uuids,
            metadata_by_object,
        }
    }

    fn is_ancestor(&self, candidate_ancestor: Obj, obj: Obj) -> bool {
        let mut current = obj;
        for _ in 0..4096 {
            let parent = self
                .root
                .object_parent
                .index_lookup(&current)
                .map(|e| e.value)
                .unwrap_or(NOTHING);
            if parent == NOTHING || parent == current {
                return false;
            }
            if parent == candidate_ancestor {
                return true;
            }
            current = parent;
        }
        false
    }
}

impl SnapshotExportSession for InMemoryExportSession<'_> {
    fn metadata(&self) -> &[SnapshotExportMetadata] {
        &self.metadata
    }

    fn object_count(&self) -> usize {
        self.metadata.len()
    }

    fn next_object(&mut self) -> Result<Option<SnapshotExportObject>, WorldStateError> {
        let Some(&oid) = self.objects.get(self.cursor) else {
            return Ok(None);
        };
        self.cursor += 1;

        let flags = self
            .root
            .object_flags
            .index_lookup(&oid)
            .map(|e| e.value)
            .unwrap_or_default();
        let owner = self
            .root
            .object_owner
            .index_lookup(&oid)
            .map(|e| e.value)
            .unwrap_or(NOTHING);
        let parent = self
            .root
            .object_parent
            .index_lookup(&oid)
            .map(|e| e.value)
            .unwrap_or(NOTHING);
        let location = self
            .root
            .object_location
            .index_lookup(&oid)
            .map(|e| e.value)
            .unwrap_or(NOTHING);
        let name = self
            .root
            .object_name
            .index_lookup(&oid)
            .map(|e| e.value.0.clone())
            .ok_or(WorldStateError::ObjectNotFound(ObjectRef::Id(oid)))?;

        let mut bucket = self.metadata_by_object.remove(&oid).unwrap_or_default();
        bucket.object.sort_by_key(|(k, _)| k.as_string());

        let mut verbs = Vec::new();
        if let Some(verbdefs_entry) = self.root.object_verbdefs.index_lookup(&oid) {
            for def in verbdefs_entry.value.iter() {
                let uuid = def.uuid();
                let vkey = VerbKey::new(&oid, uuid);
                let program = self
                    .root
                    .object_verbs
                    .index_lookup(&vkey)
                    .map(|e| e.value.clone())
                    .ok_or_else(|| WorldStateError::VerbNotFound(oid, uuid.to_string()))?;
                let mut vmeta = bucket.verbs.remove(&uuid).unwrap_or_default();
                vmeta.sort_by_key(|(k, _)| k.as_string());
                verbs.push(SnapshotExportVerb {
                    names: def.names().to_vec(),
                    argspec: def.args(),
                    owner: def.owner(),
                    flags: def.flags(),
                    program,
                    metadata: vmeta,
                });
            }
        }

        let mut properties = Vec::new();
        let mut emitted_uuids = Vec::new();

        // 1. All properties defined directly on `oid`.
        if let Some(propdefs_entry) = self.root.object_propdefs.index_lookup(&oid) {
            for def in propdefs_entry.value.iter() {
                if def.definer() != oid {
                    continue;
                }
                let uuid = def.uuid();
                emitted_uuids.push(uuid);
                let pkey = PropertyKey::new(&oid, uuid);
                let value = self
                    .root
                    .object_propvalues
                    .index_lookup(&pkey)
                    .map(|e| e.value.clone());
                let permissions = self
                    .root
                    .object_propflags
                    .index_lookup(&pkey)
                    .map(|e| e.value.clone());
                let mut pmeta = bucket.properties.remove(&uuid).unwrap_or_default();
                pmeta.sort_by_key(|(k, _)| k.as_string());
                properties.push(PropertySnapshot {
                    definition: def,
                    value,
                    permissions,
                    metadata: pmeta,
                });
            }
        }
        emitted_uuids.sort_unstable();

        // 2. Sparse local overrides on inherited properties whose definer is a current ancestor.
        if let Some(local_uuids) = self.local_prop_uuids.remove(&oid) {
            for uuid in local_uuids {
                if emitted_uuids.binary_search(&uuid).is_ok() {
                    continue;
                }
                let Some(def) = self.propdefs_by_uuid.get(&uuid) else {
                    continue;
                };
                if def.definer() == oid || !self.is_ancestor(def.definer(), oid) {
                    continue;
                }
                let pkey = PropertyKey::new(&oid, uuid);
                let value = self
                    .root
                    .object_propvalues
                    .index_lookup(&pkey)
                    .map(|e| e.value.clone());
                let permissions = self
                    .root
                    .object_propflags
                    .index_lookup(&pkey)
                    .map(|e| e.value.clone());
                let mut pmeta = bucket.properties.remove(&uuid).unwrap_or_default();
                pmeta.sort_by_key(|(k, _)| k.as_string());
                if value.is_none() && permissions.is_none() && pmeta.is_empty() {
                    continue;
                }
                properties.push(PropertySnapshot {
                    definition: def.clone(),
                    value,
                    permissions,
                    metadata: pmeta,
                });
            }
        }

        Ok(Some(SnapshotExportObject {
            oid,
            name,
            parent,
            owner,
            location,
            flags,
            metadata: bucket.object,
            verbs,
            properties,
        }))
    }
}
