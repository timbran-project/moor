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

use crate::{
    import_export_hierarchy, import_export_id,
    package::{
        OBJDEF_VERSION, declarations_from_value, package_key, packages_key,
        unpackaged_directory_key,
    },
};
use moor_common::model::{
    HasUuid, Named, ObjFlag, ValSet, WorldStateError,
    loader::{
        SnapshotExportMetadata, SnapshotExportObject, SnapshotExportSession, SnapshotExportVerb,
        SnapshotInterface,
    },
};
use moor_compiler::{
    NAMESPACE_SEPARATOR, ObjPropDef, ObjPropOverride, ObjVerbDef, ObjectDefinition,
    PackageDeclaration, is_package_name,
};
use moor_var::{NOTHING, Obj, SYSTEM_OBJECT, Symbol, Var, v_int};
use std::{
    collections::{HashMap, HashSet},
    fs::{File, OpenOptions},
    io::{ErrorKind, Write},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
use thiserror::Error;
use tracing::{info, warn};

/// Controls which bookkeeping is included in an objdef export.
#[derive(Clone, Copy, Debug)]
pub struct ObjectDumpOptions {
    /// Preserve accepted program baselines. Disable for source exports, not backups.
    pub include_baselines: bool,
}

impl Default for ObjectDumpOptions {
    fn default() -> Self {
        Self {
            include_baselines: true,
        }
    }
}

#[derive(Error, Debug)]
pub enum ObjectDumpError {
    #[error("Worldstate error: {0}")]
    WorldState(#[from] moor_common::model::WorldStateError),

    #[error("Failed to decompile verb {obj}:{verb_name}: {reason}")]
    DecompileError {
        obj: Obj,
        verb_name: String,
        reason: String,
    },

    #[error("Failed to unparse verb {obj}:{verb_name}: {reason}")]
    UnparseError {
        obj: Obj,
        verb_name: String,
        reason: String,
    },

    #[error(
        "Cannot dump object {obj}: verb {verb_index} has an empty name; repair it with set_verb_info({obj}, {verb_index}, ...) before retrying the checkpoint"
    )]
    EmptyVerbName { obj: Obj, verb_index: usize },

    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ObjectDumpStats {
    pub objects: usize,
    pub regular_objects: usize,
    pub anonymous_objects: usize,
    pub verbs: usize,
    pub properties: usize,
    pub overrides: usize,
    pub metadata_elapsed: Duration,
    pub write_elapsed: Duration,
}

#[cfg(test)]
fn collect_object_definitions(
    loader: &dyn SnapshotInterface,
) -> Result<Vec<ObjectDefinition>, ObjectDumpError> {
    let mut export = loader.begin_export(&[])?;
    let mut object_defs = Vec::with_capacity(export.object_count());
    let started = Instant::now();

    while let Some(object) = export.next_object()? {
        let index = object_defs.len();
        if index % 100 == 0 {
            info!(
                completed = index,
                total = export.object_count(),
                object = %object.oid,
                elapsed = ?started.elapsed(),
                "Collecting object definitions"
            );
        }
        object_defs.push(collect_export_object(object)?);
    }

    info!(
        objects = object_defs.len(),
        elapsed = ?started.elapsed(),
        "Collected object definitions with sequential snapshot scans"
    );
    Ok(object_defs)
}

#[cfg(test)]
fn collect_object_definitions_with_point_reads(
    loader: &dyn SnapshotInterface,
) -> Result<Vec<ObjectDefinition>, ObjectDumpError> {
    let mut object_defs = vec![];

    let export = loader.begin_export(&[])?;
    let object_ids = export
        .metadata()
        .iter()
        .map(|metadata| metadata.oid)
        .collect::<Vec<_>>();
    drop(export);

    let mut num_verbdefs = 0;
    let mut num_propdefs = 0;
    let mut num_propoverrides = 0;
    let started = Instant::now();
    let num_objects = object_ids.len();

    for (index, o) in object_ids.iter().enumerate() {
        if index % 100 == 0 {
            info!(
                completed = index,
                total = num_objects,
                object = %o,
                elapsed = ?started.elapsed(),
                "Collecting object definitions"
            );
        }

        let object_started = Instant::now();
        let (verbdefs, propdefs, overrides, od) = collect_object(loader, o)?;
        let object_elapsed = object_started.elapsed();
        if object_elapsed >= Duration::from_secs(5) {
            warn!(
                object = %o,
                elapsed = ?object_elapsed,
                "Object definition collection is taking longer than expected"
            );
        }
        object_defs.push(od);
        num_verbdefs += verbdefs;
        num_propdefs += propdefs;
        num_propoverrides += overrides;
    }

    info!(
        "Scanned {} objects, {} verbs, {} properties, {} overrides",
        object_defs.len(),
        num_verbdefs,
        num_propdefs,
        num_propoverrides
    );
    Ok(object_defs)
}

pub(crate) fn collect_export_object(
    object: SnapshotExportObject,
) -> Result<ObjectDefinition, moor_common::model::WorldStateError> {
    let mut definition = ObjectDefinition {
        declared_attributes: None,
        oid: object.oid,
        name: object.name,
        parent: object.parent,
        owner: object.owner,
        location: object.location,
        flags: object.flags,
        metadata: object.metadata,
        verbs: Vec::with_capacity(object.verbs.len()),
        property_definitions: Vec::new(),
        property_overrides: Vec::new(),
    };

    for verb in object.verbs {
        definition.verbs.push(ObjVerbDef {
            source: None,
            names: verb.names,
            argspec: verb.argspec,
            owner: verb.owner,
            flags: verb.flags,
            program: verb.program,
            metadata: verb.metadata,
        });
    }

    for property in object.properties {
        let name = property.definition.name();
        if property.definition.definer() == object.oid {
            let Some(perms) = property.permissions else {
                return Err(moor_common::model::WorldStateError::DatabaseError(format!(
                    "Canonical property permissions not found on definer {} for property {}",
                    object.oid,
                    property.definition.uuid()
                )));
            };
            definition.property_definitions.push(ObjPropDef {
                clear_value: property.value.is_none(),
                name,
                perms,
                value: property.value,
                metadata: property.metadata,
            });
        } else {
            definition.property_overrides.push(ObjPropOverride {
                clear_value: property.value.is_none(),
                name,
                perms_update: property.permissions,
                value: property.value,
                metadata: property.metadata,
            });
        }
    }

    definition
        .property_definitions
        .sort_by_key(|property| property.name.as_arc_str());
    definition
        .property_overrides
        .sort_by_key(|property| property.name.as_arc_str());
    Ok(definition)
}

/// Collect one snapshot object without discarding explicit local property state.
pub fn collect_object(
    loader: &dyn SnapshotInterface,
    o: &Obj,
) -> Result<(usize, usize, usize, ObjectDefinition), ObjectDumpError> {
    let attrs = loader.get_object(o)?;
    let mut object = SnapshotExportObject {
        oid: *o,
        name: attrs.name().unwrap_or_default(),
        parent: attrs.parent().unwrap_or(NOTHING),
        owner: attrs.owner().unwrap_or(NOTHING),
        location: attrs.location().unwrap_or(NOTHING),
        flags: attrs.flags(),
        metadata: loader.get_object_metadata(o)?,
        verbs: Vec::new(),
        properties: loader.get_property_snapshots(o)?,
    };
    for verb in loader.get_object_verbs(o)?.iter() {
        object.verbs.push(SnapshotExportVerb {
            names: verb.names().to_vec(),
            argspec: verb.args(),
            owner: verb.owner(),
            flags: verb.flags(),
            program: loader.get_verb_program(o, verb.uuid())?,
            metadata: loader.get_verb_metadata(o, verb.uuid())?,
        });
    }
    let definition = collect_export_object(object)?;
    Ok((
        definition.verbs.len(),
        definition.property_definitions.len(),
        definition.property_overrides.len(),
        definition,
    ))
}

/// Extract the object->constant name mapping from object definitions.
/// This is used when dumping individual objects with constant substitution.
#[cfg(test)]
fn extract_index_names(object_defs: &[ObjectDefinition]) -> HashMap<Obj, String> {
    let (index_names, _file_names) = extract_object_constants(object_defs);
    index_names
}

struct ObjectExportIdentity {
    oid: Obj,
    parent: Obj,
    export_id: Option<String>,
    hierarchy: Vec<String>,
    /// The package that defines the object, if it came from one.
    package: Option<String>,
}

// Leave space for the extension when using an ID as a filename.
const MAX_COMPONENT_BYTES: usize = 255;

pub(crate) fn export_package_name(value: &Var) -> Option<String> {
    string_or_symbol_to_string(value)
        .filter(|name| is_package_name(name) && name.len() <= MAX_COMPONENT_BYTES)
}

impl ObjectExportIdentity {
    fn new(oid: Obj, parent: Obj, metadata: &[(Symbol, Var)]) -> Self {
        let get = |key| metadata.iter().find(|(k, _)| *k == key).map(|(_, v)| v);
        let package = get(package_key()).and_then(|value| {
            let name = export_package_name(value);
            if name.is_none() {
                warn!(object = %oid, field = "objdef_package", "Invalid package name, exporting as unpackaged");
            }
            name
        });
        let export_id = get(import_export_id()).and_then(|value| {
            // Bare constants use the same grammar as package names. An invalid
            // constant would make the dump impossible to reload.
            let id = string_or_symbol_to_string(value).filter(|s| is_package_name(s));
            if id.is_none() {
                warn!(object = %oid, field = "import_export_id", "Invalid export ID, using object number");
            }
            id
        });
        let hierarchy = get(import_export_hierarchy())
            .map(|value| hierarchy_path_from_value(oid, value))
            .unwrap_or_default();
        Self {
            oid,
            parent,
            export_id,
            hierarchy,
            package,
        }
    }

    #[cfg(test)]
    fn from_definition(definition: &ObjectDefinition) -> Self {
        Self::new(definition.oid, definition.parent, &definition.metadata)
    }

    fn from_metadata(metadata: &SnapshotExportMetadata) -> Self {
        Self::new(metadata.oid, metadata.parent, &metadata.values)
    }
}

/// Extract constant names and file names from objects' import_export_id metadata.
/// Skips objects where:
/// - The import_export_id is not unique across all objects
/// - The import_export_id equals the parent's import_export_id (inherited without override)
#[cfg(test)]
fn extract_object_constants(
    object_defs: &[ObjectDefinition],
) -> (HashMap<Obj, String>, HashMap<Obj, String>) {
    let identities = object_defs
        .iter()
        .map(ObjectExportIdentity::from_definition)
        .collect::<Vec<_>>();
    extract_object_constants_from_identities(&identities)
}

fn extract_object_constants_from_identities(
    identities: &[ObjectExportIdentity],
) -> (HashMap<Obj, String>, HashMap<Obj, String>) {
    let mut index_names = HashMap::new();
    let mut file_names = HashMap::new();

    // First pass: collect all import_export_id values. A package's IDs only need to be unique
    // within it, so each is keyed by its package's name and the ID.
    let mut id_values: HashMap<Obj, String> = HashMap::new();
    let mut packages: HashMap<Obj, &str> = HashMap::new();
    for identity in identities {
        if let Some(id) = &identity.export_id {
            id_values.insert(identity.oid, id.to_ascii_uppercase());
        }
        if let Some(package) = &identity.package {
            packages.insert(identity.oid, package.as_str());
        }
    }
    let qualify = |oid: &Obj, id: &str| match packages.get(oid) {
        Some(package) => format!("{package}{NAMESPACE_SEPARATOR}{id}"),
        None => id.to_string(),
    };

    // Count occurrences of each value to detect duplicates
    let mut value_counts: HashMap<String, Vec<Obj>> = HashMap::new();
    for (oid, id_str) in &id_values {
        value_counts
            .entry(qualify(oid, id_str))
            .or_default()
            .push(*oid);
    }

    // Log duplicates
    for (id_str, objects) in &value_counts {
        if objects.len() > 1 {
            tracing::warn!(
                "Duplicate import_export_id '{}' on objects {:?}, skipping constant generation",
                id_str,
                objects
            );
        }
    }

    // Second pass: only include unique, non-inherited values
    for identity in identities {
        let Some(id_str) = id_values.get(&identity.oid) else {
            continue;
        };

        // Skip if not unique
        if value_counts
            .get(&qualify(&identity.oid, id_str))
            .map(|v| v.len())
            .unwrap_or(0)
            > 1
        {
            continue;
        }

        // Skip if same as parent's import_export_id (inherited without meaningful override)
        if identity.parent != NOTHING
            && packages.get(&identity.parent) == packages.get(&identity.oid)
            && id_values
                .get(&identity.parent)
                .is_some_and(|parent_id| parent_id == id_str)
        {
            tracing::debug!(
                "Skipping {} - import_export_id '{}' inherited from parent {}",
                identity.oid,
                id_str,
                identity.parent
            );
            continue;
        }

        let constant_name = qualify(&identity.oid, id_str);
        let file_name = id_str.to_ascii_lowercase();
        index_names.insert(identity.oid, constant_name);
        if matches!(
            file_name.as_str(),
            "constants" | "package" | "_anonymous_objects"
        ) || file_name.len() + ".moo".len() > MAX_COMPONENT_BYTES
        {
            warn!(object = %identity.oid, field = "import_export_id", "Reserved or long filename, using object number");
        } else {
            file_names.insert(identity.oid, file_name);
        }
    }

    // Reserve explicit IDs before assigning fallback names, regardless of write order.
    // A hyphen cannot occur in an ID. The metadata pass does not yet know player flags.
    for identity in identities {
        let oid = identity.oid;
        if oid.is_anonymous() || file_names.contains_key(&oid) {
            continue;
        }
        if ["OBJECT", "PLAYER"].iter().any(|prefix| {
            value_counts.contains_key(&qualify(&oid, &format!("{prefix}_{}", oid.as_u64())))
        }) {
            warn!(object = %oid, field = "import_export_id", "Generated filename conflicts with an export ID, using a unique filename");
            file_names.insert(oid, format!("object-{}", oid.as_u64()));
        }
    }

    (index_names, file_names)
}

fn usable_directory(name: &str) -> bool {
    !matches!(name, "" | "." | "..")
        && !name.contains(['/', '\\', ':'])
        && !name.chars().any(char::is_control)
        && name.len() <= MAX_COMPONENT_BYTES
        // A directory must not take the name of an output file.
        && !name.ends_with(".moo")
        && name != "manifest.json"
}

fn hierarchy_path_from_value(oid: Obj, value: &Var) -> Vec<String> {
    let components = if let Some(list) = value.as_list() {
        list.iter()
            .map(|v| string_or_symbol_to_string(&v))
            .collect::<Option<Vec<_>>>()
    } else {
        string_or_symbol_to_string(value).map(|s| s.split('/').map(str::to_owned).collect())
    };
    if let Some(parts) = components
        && parts.iter().all(|part| usable_directory(part))
    {
        return parts;
    }
    warn!(object = %oid, field = "import_export_hierarchy", "Invalid hierarchy, using the export directory");
    Vec::new()
}

fn string_or_symbol_to_string(value: &Var) -> Option<String> {
    if let Some(s) = value.as_string() {
        return Some(s.to_string());
    }
    value
        .as_symbol()
        .ok()
        .map(|sym| sym.as_arc_str().to_string())
}

fn collect_snapshot_identities(export: &dyn SnapshotExportSession) -> Vec<ObjectExportIdentity> {
    export
        .metadata()
        .iter()
        .map(ObjectExportIdentity::from_metadata)
        .collect()
}

/// Collect constant substitutions without retaining every object definition.
pub fn collect_index_names(
    loader: &dyn SnapshotInterface,
) -> Result<HashMap<Obj, String>, ObjectDumpError> {
    let export =
        loader.begin_export(&[import_export_id(), import_export_hierarchy(), package_key()])?;
    let identities = collect_snapshot_identities(export.as_ref());
    Ok(extract_object_constants_from_identities(&identities).0)
}

/// Collect export names from the same transaction as a live object dump.
pub fn collect_transaction_index_names(
    world: &dyn moor_common::model::WorldState,
    permissions: &moor_common::model::TaskPermissions,
) -> Result<HashMap<Obj, String>, WorldStateError> {
    let mut identities = Vec::new();
    for oid in world.all_objects()?.iter() {
        let metadata = world.object_metadata(permissions, &oid)?;
        identities.push(ObjectExportIdentity::new(
            oid,
            world.parent_of(permissions, &oid)?,
            &metadata,
        ));
    }
    Ok(extract_object_constants_from_identities(&identities).0)
}

fn regular_object_file_name(
    object: &ObjectDefinition,
    file_names: &HashMap<Obj, String>,
) -> String {
    if let Some(name) = file_names.get(&object.oid) {
        return format!("{name}.moo");
    }

    let prefix = if object.flags.contains(ObjFlag::User) {
        "player"
    } else {
        "object"
    };
    format!("{}_{}.moo", prefix, object.oid.as_u64())
}

struct ObjectDumpSink<'a> {
    options: ObjectDumpOptions,
    directory_path: &'a Path,
    index_names: &'a HashMap<Obj, String>,
    /// Names verb code writes for objects, the same in every directory.
    code_names: &'a HashMap<Obj, String>,
    file_names: &'a HashMap<Obj, String>,
    hierarchies: &'a HashMap<Obj, Vec<String>>,
    directories: HashMap<Vec<String>, PathBuf>,
    written_anonymous_hierarchies: HashSet<Vec<String>>,
}

impl<'a> ObjectDumpSink<'a> {
    /// A sink writing into `directory_path`: a package's directory, with its `package.moo`, when
    /// `declaration` is given, and otherwise a plain directory with `constants.moo`.
    #[allow(clippy::too_many_arguments)]
    fn new(
        directory_path: &'a Path,
        declaration: Option<&PackageDeclaration>,
        index_names: &'a HashMap<Obj, String>,
        code_names: &'a HashMap<Obj, String>,
        constants: &HashMap<Obj, String>,
        file_names: &'a HashMap<Obj, String>,
        hierarchies: &'a HashMap<Obj, Vec<String>>,
        options: ObjectDumpOptions,
    ) -> Result<Self, ObjectDumpError> {
        std::fs::create_dir_all(directory_path)?;
        match declaration {
            Some(declaration) => crate::write::generate_package_file(
                declaration,
                index_names,
                constants,
                hierarchies,
                directory_path,
            )?,
            None => crate::write::generate_constants_file(constants, hierarchies, directory_path)?,
        }
        let mut directories = HashMap::new();
        directories.insert(Vec::new(), directory_path.to_path_buf());
        Ok(Self {
            options,
            directory_path,
            index_names,
            code_names,
            file_names,
            hierarchies,
            directories,
            written_anonymous_hierarchies: HashSet::new(),
        })
    }

    fn target_directory(&mut self, hierarchy: &[String]) -> std::io::Result<PathBuf> {
        if let Some(path) = self.directories.get(hierarchy) {
            return Ok(path.clone());
        }
        let mut path = self.directory_path.to_path_buf();
        for component in hierarchy {
            path.push(component);
        }
        std::fs::create_dir_all(&path)?;
        self.directories.insert(hierarchy.to_vec(), path.clone());
        Ok(path)
    }

    fn write_object(&mut self, object: &ObjectDefinition) -> Result<(), ObjectDumpError> {
        crate::write::validate_verb_names(object)?;
        self.write_validated_object(object)
    }

    /// Return the file and whether it already contains anonymous objects.
    fn open_object_file(
        &mut self,
        object: &ObjectDefinition,
        hierarchy: &[String],
    ) -> std::io::Result<(File, bool)> {
        let dir = self.target_directory(hierarchy)?;
        if !object.oid.is_anonymous() {
            let path = dir.join(regular_object_file_name(object, self.file_names));
            return Ok((File::create_new(path)?, false));
        }

        let path = dir.join("_anonymous_objects.moo");
        if self.written_anonymous_hierarchies.contains(hierarchy) {
            return Ok((OpenOptions::new().append(true).open(path)?, true));
        }
        let file = File::create(path)?;
        self.written_anonymous_hierarchies
            .insert(hierarchy.to_vec());
        Ok((file, false))
    }

    fn write_validated_object(&mut self, object: &ObjectDefinition) -> Result<(), ObjectDumpError> {
        let hierarchy = self
            .hierarchies
            .get(&object.oid)
            .map_or(&[][..], Vec::as_slice);
        // The directory may fit even when adding the filename exceeds the path limit.
        let (mut file, append) = match self.open_object_file(object, hierarchy) {
            Ok(opened) => opened,
            Err(err) if err.kind() == ErrorKind::InvalidFilename && !hierarchy.is_empty() => {
                warn!(object = %object.oid, field = "import_export_hierarchy", %err, "Cannot use hierarchy, using the export directory");
                self.open_object_file(object, &[])?
            }
            Err(err) => return Err(err.into()),
        };
        if append {
            writeln!(file)?;
        }
        crate::write::write_validated_dump_object(
            self.index_names,
            self.code_names,
            object,
            self.options,
            &mut file,
        )
    }
}

/// One output directory of an export.
struct ExportTarget {
    directory: PathBuf,
    declaration: Option<PackageDeclaration>,
    /// Object names as written in this directory: bare for its own objects.
    index_names: HashMap<Obj, String>,
    /// The constants this directory defines: its own objects' names.
    constants: HashMap<Obj, String>,
}

/// The directories an export writes, keyed by package, None for objects from no package.
struct ExportLayout {
    targets: HashMap<Option<String>, ExportTarget>,
}

/// The plain directory, beside the package directories, that holds objects from no package, when
/// the world records no name for it.
const UNPACKAGED_DIRECTORY: &str = "unpackaged";

impl ExportLayout {
    fn new(
        directory_path: &Path,
        identities: &[ObjectExportIdentity],
        declared: &[PackageDeclaration],
        unpackaged_directory: Option<&str>,
        index_names: &HashMap<Obj, String>,
    ) -> Self {
        let mut targets = HashMap::new();
        let packages = identities
            .iter()
            .filter_map(|identity| identity.package.clone())
            .collect::<HashSet<_>>();
        if packages.is_empty() {
            targets.insert(
                None,
                ExportTarget {
                    directory: directory_path.to_path_buf(),
                    declaration: None,
                    index_names: index_names.clone(),
                    constants: index_names.clone(),
                },
            );
            return Self { targets };
        }
        // A world that is exactly one package is written into the output directory itself, as a
        // single package directory is read: exporting Cowbell gives back a directory like src/.
        let only_package =
            packages.len() == 1 && identities.iter().all(|identity| identity.package.is_some());
        for package in packages {
            let declaration = declared
                .iter()
                .find(|declaration| declaration.name == package)
                .cloned()
                .unwrap_or_else(|| PackageDeclaration {
                    name: package.clone(),
                    attributes: vec![(Symbol::mk("objdef_version"), v_int(OBJDEF_VERSION))],
                });
            let prefix = format!("{package}{NAMESPACE_SEPARATOR}");
            let names = index_names
                .iter()
                .map(|(obj, name)| {
                    let name = name.strip_prefix(&prefix).unwrap_or(name).to_string();
                    (*obj, name)
                })
                .collect();
            let constants = index_names
                .iter()
                .filter_map(|(obj, name)| Some((*obj, name.strip_prefix(&prefix)?.to_string())))
                .collect();
            targets.insert(
                Some(package.clone()),
                ExportTarget {
                    directory: if only_package {
                        directory_path.to_path_buf()
                    } else {
                        directory_path.join(&package)
                    },
                    declaration: Some(declaration),
                    index_names: names,
                    constants,
                },
            );
        }
        if identities.iter().any(|identity| identity.package.is_none()) {
            let requested = unpackaged_directory.unwrap_or(UNPACKAGED_DIRECTORY);
            let available = |dir: &str| {
                !targets
                    .keys()
                    .flatten()
                    .any(|name| name.eq_ignore_ascii_case(dir))
            };
            let directory = if usable_directory(requested) && available(requested) {
                requested
            } else {
                // A hyphen cannot occur in a package name.
                let fallback = if available(UNPACKAGED_DIRECTORY) {
                    UNPACKAGED_DIRECTORY
                } else {
                    "unpackaged-objects"
                };
                warn!(object = %SYSTEM_OBJECT, field = "objdef_unpackaged_directory", fallback, "Invalid or occupied directory, using fallback");
                fallback
            };
            targets.insert(
                None,
                ExportTarget {
                    directory: directory_path.join(directory),
                    declaration: None,
                    index_names: index_names.clone(),
                    // Only the global constants: a package's objects are defined in its own file.
                    constants: index_names
                        .iter()
                        .filter(|(_, name)| !name.contains(NAMESPACE_SEPARATOR))
                        .map(|(obj, name)| (*obj, name.clone()))
                        .collect(),
                },
            );
        }
        Self { targets }
    }
}

/// Export one stable snapshot without retaining all property and verb payloads in memory.
///
/// The preliminary pass retains only object naming and hierarchy data. The write pass releases each
/// complete object definition after its output file has been written.
pub fn dump_snapshot_object_definitions(
    loader: &dyn SnapshotInterface,
    directory_path: &Path,
) -> Result<ObjectDumpStats, ObjectDumpError> {
    dump_snapshot_object_definitions_with_options(
        loader,
        directory_path,
        ObjectDumpOptions::default(),
    )
}

/// Export one stable snapshot with explicit control over baseline metadata.
pub fn dump_snapshot_object_definitions_with_options(
    loader: &dyn SnapshotInterface,
    directory_path: &Path,
    options: ObjectDumpOptions,
) -> Result<ObjectDumpStats, ObjectDumpError> {
    let metadata_started = Instant::now();
    let mut export = loader.begin_export(&[
        import_export_id(),
        import_export_hierarchy(),
        package_key(),
        packages_key(),
        unpackaged_directory_key(),
    ])?;
    let identities = collect_snapshot_identities(export.as_ref());
    let system_metadata = |key: Symbol| {
        export
            .metadata()
            .iter()
            .find(|metadata| metadata.oid == SYSTEM_OBJECT)
            .and_then(|metadata| metadata.values.iter().find(|(name, _)| *name == key))
            .map(|(_, value)| value.clone())
    };
    let declared = system_metadata(packages_key())
        .map(|value| declarations_from_value(&value))
        .unwrap_or_default();
    let unpackaged_directory = system_metadata(unpackaged_directory_key())
        .map(|value| string_or_symbol_to_string(&value).unwrap_or_default());
    let metadata_elapsed = metadata_started.elapsed();

    let (index_names, file_names) = extract_object_constants_from_identities(&identities);
    let code_names = crate::write::code_names(&index_names);
    let hierarchies = identities
        .iter()
        .map(|identity| (identity.oid, identity.hierarchy.clone()))
        .collect::<HashMap<_, _>>();

    // Where each object is written: a world without packages is one plain directory, as always;
    // otherwise each package gets its own directory, and objects from no package go to a plain
    // directory beside them.
    let package_of = identities
        .iter()
        .map(|identity| (identity.oid, identity.package.clone()))
        .collect::<HashMap<_, _>>();
    let layout = ExportLayout::new(
        directory_path,
        &identities,
        &declared,
        unpackaged_directory.as_deref(),
        &index_names,
    );
    let mut sinks = HashMap::new();
    for (package, target) in &layout.targets {
        sinks.insert(
            package.clone(),
            ObjectDumpSink::new(
                &target.directory,
                target.declaration.as_ref(),
                &target.index_names,
                &code_names,
                &target.constants,
                &file_names,
                &hierarchies,
                options,
            )?,
        );
    }

    let started = Instant::now();
    let mut regular_count = 0;
    let mut anonymous_count = 0;
    let mut verb_count = 0;
    let mut property_count = 0;
    let mut override_count = 0;

    while let Some(object) = export.next_object()? {
        let definition = collect_export_object(object)?;
        let package = package_of.get(&definition.oid).cloned().flatten();
        let sink = sinks
            .get_mut(&package)
            .expect("every exported object's package has a sink");
        sink.write_object(&definition)?;

        verb_count += definition.verbs.len();
        property_count += definition.property_definitions.len();
        override_count += definition.property_overrides.len();

        if definition.oid.is_anonymous() {
            anonymous_count += 1;
        } else {
            regular_count += 1;
        }
        let completed = regular_count + anonymous_count;
        if completed % 100 == 0 {
            info!(
                completed,
                total = export.object_count(),
                elapsed = ?started.elapsed(),
                "Writing object definitions"
            );
        }
    }

    info!(
        regular_count,
        anonymous_count,
        verb_count,
        property_count,
        override_count,
        elapsed = ?started.elapsed(),
        "Wrote object definitions from snapshot"
    );
    Ok(ObjectDumpStats {
        objects: regular_count + anonymous_count,
        regular_objects: regular_count,
        anonymous_objects: anonymous_count,
        verbs: verb_count,
        properties: property_count,
        overrides: override_count,
        metadata_elapsed,
        write_elapsed: started.elapsed(),
    })
}

#[cfg(test)]
pub(crate) fn dump_object_definitions(
    object_defs: &[ObjectDefinition],
    directory_path: &Path,
) -> Result<(), ObjectDumpError> {
    for object in object_defs {
        crate::write::validate_verb_names(object)?;
    }

    let identities = object_defs
        .iter()
        .map(ObjectExportIdentity::from_definition)
        .collect::<Vec<_>>();
    let (index_names, file_names) = extract_object_constants_from_identities(&identities);
    let hierarchies = identities
        .into_iter()
        .map(|i| (i.oid, i.hierarchy))
        .collect();

    let regular_count = object_defs
        .iter()
        .filter(|object| !object.oid.is_anonymous())
        .count();
    let anonymous_count = object_defs.len() - regular_count;
    let code_names = crate::write::code_names(&index_names);
    let mut sink = ObjectDumpSink::new(
        directory_path,
        None,
        &index_names,
        &code_names,
        &index_names,
        &file_names,
        &hierarchies,
        ObjectDumpOptions::default(),
    )?;
    for object in object_defs {
        sink.write_validated_object(object)?;
    }

    info!(
        "Dumped {} regular objects and {} anonymous objects",
        regular_count, anonymous_count
    );
    Ok(())
}

pub fn dump_object(
    index_names: &HashMap<Obj, String>,
    o: &ObjectDefinition,
) -> Result<Vec<Var>, ObjectDumpError> {
    dump_object_with_options(index_names, o, ObjectDumpOptions::default())
}

/// Export an object with explicit control over baseline metadata.
pub fn dump_object_with_options(
    index_names: &HashMap<Obj, String>,
    o: &ObjectDefinition,
    options: ObjectDumpOptions,
) -> Result<Vec<Var>, ObjectDumpError> {
    let code_names = crate::write::code_names(index_names);
    Ok(crate::write::collect_dump_object_lines(index_names, &code_names, o, options)?.lines)
}

#[cfg(test)]
mod tests {
    use super::{
        collect_object_definitions, dump_object_definitions, dump_snapshot_object_definitions,
    };
    use crate::ObjectDefinitionLoader;
    use moor_common::{
        model::{CommitResult, ObjectKind, PropAttrs, PropFlag, TaskPermissions, WorldStateSource},
        util::BitEnum,
    };
    use moor_compiler::{CompileOptions, parse_literal_value, to_literal};
    use moor_db::{Database, DatabaseConfig, TxDB};
    use moor_textdump::{TextdumpImportOptions, textdump_load};
    use moor_var::{Obj, SYSTEM_OBJECT, Symbol, v_int, v_list, v_obj, v_str};
    use semver::Version;
    use std::{
        collections::BTreeMap,
        path::{Path, PathBuf},
        sync::Arc,
    };

    fn read_directory_tree(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
        fn read(root: &Path, directory: &Path, files: &mut BTreeMap<PathBuf, Vec<u8>>) {
            for entry in std::fs::read_dir(directory).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    read(root, &path, files);
                } else {
                    files.insert(
                        path.strip_prefix(root).unwrap().to_path_buf(),
                        std::fs::read(path).unwrap(),
                    );
                }
            }
        }

        let mut files = BTreeMap::new();
        read(root, root, &mut files);
        files
    }

    fn system_permissions() -> TaskPermissions {
        TaskPermissions::new(SYSTEM_OBJECT, BitEnum::new())
    }

    fn import_directories(directories: &[PathBuf]) -> Arc<TxDB> {
        let (db, _) = TxDB::try_open(None, DatabaseConfig::default()).unwrap();
        let db = Arc::new(db);
        let set =
            crate::ObjDefSet::read_directories(&CompileOptions::default(), directories).unwrap();
        let mut loader = db.loader_client().unwrap();
        ObjectDefinitionLoader::new(loader.as_mut())
            .load_objdef_set(set, Default::default())
            .unwrap();
        assert!(matches!(loader.commit(), Ok(CommitResult::Success { .. })));
        db
    }

    #[test]
    fn only_trusted_loads_define_native_verbs() {
        let source = "object #1\n  name: \"native\"\n  parent: #-1\n  owner: #-1\n  location: #-1\n\n  native column owner: #-1 \"terrain\" \"column\"\nendobject\n";
        let (db, _) = TxDB::try_open(None, DatabaseConfig::default()).unwrap();
        let mut loader = db.loader_client().unwrap();
        let refused = ObjectDefinitionLoader::new(loader.as_mut()).load_single_object(
            source,
            CompileOptions::default(),
            Default::default(),
        );
        assert!(refused.err().is_some_and(|e| {
            e.to_string()
                .contains("only a wizard may define native verbs")
        }));
        let mut loader = db.loader_client().unwrap();
        ObjectDefinitionLoader::new(loader.as_mut())
            .allow_native_verbs()
            .load_single_object(source, CompileOptions::default(), Default::default())
            .unwrap();
    }

    #[test]
    fn packages_export_to_their_own_directories_and_round_trip() {
        let object = |constant: &str, id: &str, parent: &str| {
            format!(
                "object {constant} [\n  import_export_id -> \"{id}\"\n]\n  name: \"{id}\"\n  parent: {parent}\n  owner: #-1\n  location: #-1\n  readable: true\nendobject\n"
            )
        };
        let source = tempfile::tempdir().unwrap();
        let core = source.path().join("core");
        let minecraft = source.path().join("minecraft");
        std::fs::create_dir_all(&core).unwrap();
        std::fs::create_dir_all(&minecraft).unwrap();
        std::fs::write(
            core.join("package.moo"),
            "package \"core\" [objdef_version -> 2];\ndefine SYSOBJ = #0;\ndefine THING = #8;\n",
        )
        .unwrap();
        std::fs::write(core.join("sysobj.moo"), object("SYSOBJ", "sysobj", "#-1")).unwrap();
        std::fs::write(core.join("thing.moo"), object("THING", "thing", "#-1")).unwrap();
        std::fs::write(
            minecraft.join("package.moo"),
            "package \"minecraft\" [objdef_version -> 2, depends -> {\"core\"}];\ndefine REGION = #6006;\n",
        )
        .unwrap();
        // No id: the package infers its own from its constants, though core's objects have ids.
        std::fs::write(
            minecraft.join("region.moo"),
            "object REGION\n  name: \"region\"\n  parent: core::THING\n  owner: LEGACY\n  location: #-1\n  readable: true\n\n  method spot owner: LEGACY\n    return {core::THING:name(), minecraft::REGION, #0, #-1, #50};\n  endmethod\nendobject\n",
        )
        .unwrap();
        // A plain directory beside the packages, with global constants.
        let base = source.path().join("base");
        std::fs::create_dir_all(&base).unwrap();
        std::fs::write(base.join("constants.moo"), "define LEGACY = #50;\n").unwrap();
        std::fs::write(base.join("legacy.moo"), object("LEGACY", "legacy", "#-1")).unwrap();

        let db = import_directories(&[source.path().to_path_buf()]);
        let first = tempfile::tempdir().unwrap();
        dump_snapshot_object_definitions(db.create_snapshot().unwrap().as_ref(), first.path())
            .unwrap();
        let files = read_directory_tree(first.path());
        let text = |path: &str| String::from_utf8(files[Path::new(path)].clone()).unwrap();
        let mut paths = files
            .keys()
            .map(|path| path.display().to_string())
            .collect::<Vec<_>>();
        paths.sort();
        assert_eq!(
            paths,
            [
                "base/constants.moo",
                "base/legacy.moo",
                "core/package.moo",
                "core/sysobj.moo",
                "core/thing.moo",
                "minecraft/package.moo",
                "minecraft/region.moo",
            ]
        );
        assert!(
            text("minecraft/package.moo").starts_with(
                "package \"minecraft\" [\n  objdef_version -> 2,\n  depends -> {\"core\"}\n];"
            ),
            "{}",
            text("minecraft/package.moo")
        );
        assert!(text("minecraft/package.moo").contains("define REGION = #6006;"));
        assert!(text("core/package.moo").contains("define THING = #8;"));
        assert!(
            !text("core/package.moo").contains("LEGACY")
                && !text("minecraft/package.moo").contains("THING"),
            "a package defines only its own constants"
        );
        assert_eq!(text("base/constants.moo"), "define LEGACY = #50;\n");
        assert!(text("minecraft/region.moo").contains("parent: core::THING"));
        assert!(text("minecraft/region.moo").contains("owner: LEGACY"));
        assert!(text("minecraft/region.moo").starts_with("object REGION"));
        // Verb code names objects by their qualified constants. #0, #-1 and a global constant's
        // object keep their numbers, since a bare name there would be a variable.
        assert!(
            text("minecraft/region.moo")
                .contains("return {core::THING:name(), minecraft::REGION, #0, #-1, #50};"),
            "{}",
            text("minecraft/region.moo")
        );
        assert!(!text("core/sysobj.moo").contains("objdef_packages"));
        assert!(!text("minecraft/region.moo").contains("objdef_package"));

        // The export is itself a world directory, read as its packages.
        let reimported = import_directories(&[first.path().to_path_buf()]);
        let second = tempfile::tempdir().unwrap();
        dump_snapshot_object_definitions(
            reimported.create_snapshot().unwrap().as_ref(),
            second.path(),
        )
        .unwrap();
        assert_eq!(files, read_directory_tree(second.path()));
    }

    #[test]
    fn objects_put_into_a_package_in_the_database_export_and_round_trip() {
        // A world imported without packages, then some of its objects put into one by their
        // metadata, as a running world would. References run both ways: the package's objects
        // descend from unpackaged ROOT, and unpackaged FOUNTAIN descends from the package's SQUARE.
        let source = tempfile::tempdir().unwrap();
        let object = |constant: &str, id: &str, parent: &str| {
            format!(
                "object {constant} [\n  import_export_id -> \"{id}\"\n]\n  name: \"{id}\"\n  parent: {parent}\n  owner: #-1\n  readable: true\nendobject\n"
            )
        };
        let write =
            |name: &str, text: &str| std::fs::write(source.path().join(name), text).unwrap();
        write(
            "constants.moo",
            "define SYSOBJ = #0;\ndefine ROOT = #1;\ndefine SQUARE = #2;\ndefine FOUNTAIN = #3;\n",
        );
        write("sysobj.moo", &object("SYSOBJ", "sysobj", "ROOT"));
        write("root.moo", &object("ROOT", "root", "#-1"));
        write("square.moo", &object("SQUARE", "square", "ROOT"));
        write("fountain.moo", &object("FOUNTAIN", "fountain", "SQUARE"));
        let db = import_directories(&[source.path().to_path_buf()]);
        {
            let mut loader = db.loader_client().unwrap();
            loader
                .set_object_metadata(
                    &Obj::mk_id(2),
                    crate::package::package_key(),
                    v_str("village"),
                )
                .unwrap();
            assert!(matches!(loader.commit(), Ok(CommitResult::Success { .. })));
        }

        let out = tempfile::tempdir().unwrap();
        dump_snapshot_object_definitions(db.create_snapshot().unwrap().as_ref(), out.path())
            .unwrap();
        let files = read_directory_tree(out.path());
        let text = |path: &str| String::from_utf8(files[Path::new(path)].clone()).unwrap();
        assert!(text("village/package.moo").starts_with("package \"village\" ["));
        assert!(text("village/package.moo").contains("define SQUARE = #2;"));
        assert!(text("village/square.moo").contains("parent: ROOT"));
        assert!(text("unpackaged/fountain.moo").contains("parent: village::SQUARE"));

        let again = import_directories(&[out.path().to_path_buf()]);
        let second = tempfile::tempdir().unwrap();
        dump_snapshot_object_definitions(again.create_snapshot().unwrap().as_ref(), second.path())
            .unwrap();
        assert_eq!(read_directory_tree(second.path()), files);
    }

    #[test]
    fn a_lone_package_exports_into_the_output_directory() {
        // As a package directory is read, so a world of exactly one package is written: export
        // gives back a directory like the source, not one nested inside the output.
        let source = tempfile::tempdir().unwrap();
        std::fs::write(
            source.path().join("package.moo"),
            "package \"core\" [\n  objdef_version -> 2\n];\n\ndefine SYSOBJ = #0;\n",
        )
        .unwrap();
        std::fs::write(
            source.path().join("sysobj.moo"),
            "object SYSOBJ [\n  import_export_id -> \"sysobj\"\n]\n  name: \"sysobj\"\n  owner: #-1\n  readable: true\nendobject\n",
        )
        .unwrap();
        let db = import_directories(&[source.path().to_path_buf()]);
        let out = tempfile::tempdir().unwrap();
        dump_snapshot_object_definitions(db.create_snapshot().unwrap().as_ref(), out.path())
            .unwrap();
        let files = read_directory_tree(out.path());
        let paths = files
            .keys()
            .map(|p| p.display().to_string())
            .collect::<Vec<_>>();
        assert_eq!(paths, ["package.moo", "sysobj.moo"]);
        assert_eq!(files, read_directory_tree(source.path()));
    }

    #[test]
    fn objdef_metadata_load_dump_round_trip() {
        let (db, _) = TxDB::try_open(None, DatabaseConfig::default()).unwrap();
        let db = Arc::new(db);

        {
            let mut loader = db.loader_client().unwrap();
            let mut parser = ObjectDefinitionLoader::new(loader.as_mut());
            let spec = r#"
                object #42 [ package -> "core" ]
                    name: "Metadata Test"
                    owner: #42
                    parent: #-1
                    location: #-1

                    property version (owner: #42, flags: "rco") [ revision -> 7 ] = "1.0";

                    verb "look" (this none none) owner: #42 flags: "rxd" [ modified_by -> #42 ]
                        return "ok";
                    endverb
                endobject"#;

            parser
                .load_single_object(spec, CompileOptions::default(), Default::default())
                .unwrap();
            assert!(matches!(loader.commit(), Ok(CommitResult::Success { .. })));
        }

        let snapshot = db.create_snapshot().unwrap();
        let object_defs = collect_object_definitions(snapshot.as_ref()).unwrap();
        let index_names = super::extract_index_names(&object_defs);
        let object_def = object_defs
            .iter()
            .find(|def| def.oid == Obj::mk_id(42))
            .unwrap();
        let lines = super::dump_object(&index_names, object_def).unwrap();
        let text = lines
            .iter()
            .map(|line| line.as_string().unwrap().to_string())
            .collect::<Vec<_>>()
            .join("\n");

        assert!(text.contains("object #42 [\n  package -> \"core\"\n]"));
        assert!(text.contains(r#"property version (owner: #42, flags: "rco") [ revision -> 7 ]"#));
        assert!(text.contains(r#"verb look (this none none) owner: #42 flags: "rxd" ["#));
        assert!(text.contains("modified_by -> #42"));

        let (reloaded, _) = TxDB::try_open(None, DatabaseConfig::default()).unwrap();
        {
            let mut loader = reloaded.loader_client().unwrap();
            ObjectDefinitionLoader::new(loader.as_mut())
                .load_single_object(&text, CompileOptions::default(), Default::default())
                .unwrap();
            assert!(matches!(loader.commit(), Ok(CommitResult::Success { .. })));
        }
        let snapshot_reloaded = reloaded.create_snapshot().unwrap();
        let reloaded_defs = collect_object_definitions(snapshot_reloaded.as_ref()).unwrap();
        assert!(
            reloaded_defs[0].property_definitions[0]
                .perms
                .flags()
                .contains(PropFlag::Clobber)
        );

        let collected_dir = tempfile::tempdir().unwrap();
        let streamed_dir = tempfile::tempdir().unwrap();
        let point_read_definitions =
            super::collect_object_definitions_with_point_reads(snapshot.as_ref()).unwrap();
        dump_object_definitions(&point_read_definitions, collected_dir.path()).unwrap();
        assert_eq!(
            dump_snapshot_object_definitions(snapshot.as_ref(), streamed_dir.path())
                .unwrap()
                .objects,
            object_defs.len()
        );
        assert_eq!(
            read_directory_tree(collected_dir.path()),
            read_directory_tree(streamed_dir.path())
        );
    }

    #[test]
    fn streaming_dump_preserves_explicit_inherited_overrides() {
        let (db, _) = TxDB::try_open(None, DatabaseConfig::default()).unwrap();
        let db = Arc::new(db);
        let child;

        {
            let mut tx = db.new_world_state().unwrap();
            tx.create_object(
                &system_permissions(),
                &Obj::mk_id(-1),
                &SYSTEM_OBJECT,
                BitEnum::new(),
                ObjectKind::NextObjid,
            )
            .unwrap();
            child = tx
                .create_object(
                    &system_permissions(),
                    &SYSTEM_OBJECT,
                    &SYSTEM_OBJECT,
                    BitEnum::new(),
                    ObjectKind::NextObjid,
                )
                .unwrap();
            for name in ["changed", "unchanged", "permissions", "metadata", "cleared"] {
                tx.define_property(
                    &system_permissions(),
                    &SYSTEM_OBJECT,
                    &SYSTEM_OBJECT,
                    Symbol::mk(name),
                    &SYSTEM_OBJECT,
                    BitEnum::new_with(PropFlag::Read) | PropFlag::Write,
                    Some(v_int(1)),
                )
                .unwrap();
            }
            tx.update_property(
                &system_permissions(),
                &child,
                Symbol::mk("changed"),
                &v_int(2),
            )
            .unwrap();
            tx.update_property(
                &system_permissions(),
                &child,
                Symbol::mk("unchanged"),
                &v_int(1),
            )
            .unwrap();
            tx.set_property_info(
                &system_permissions(),
                &child,
                Symbol::mk("permissions"),
                PropAttrs {
                    flags: Some(BitEnum::new_with(PropFlag::Read)),
                    ..PropAttrs::default()
                },
            )
            .unwrap();
            tx.set_property_metadata(
                &system_permissions(),
                &child,
                Symbol::mk("metadata"),
                Symbol::mk("source"),
                v_str("child"),
            )
            .unwrap();
            tx.update_property(
                &system_permissions(),
                &child,
                Symbol::mk("cleared"),
                &v_int(2),
            )
            .unwrap();
            tx.clear_property(&system_permissions(), &child, Symbol::mk("cleared"))
                .unwrap();
            tx.commit().unwrap();
        }

        let snapshot = db.create_snapshot().unwrap();
        let definitions = collect_object_definitions(snapshot.as_ref()).unwrap();
        let child_definition = definitions
            .iter()
            .find(|definition| definition.oid == child)
            .unwrap();
        let mut override_names = child_definition
            .property_overrides
            .iter()
            .map(|property| property.name.as_string())
            .collect::<Vec<_>>();
        override_names.sort_unstable();
        assert_eq!(
            override_names,
            ["changed", "cleared", "metadata", "permissions", "unchanged"]
        );

        let cleared = child_definition
            .property_overrides
            .iter()
            .find(|property| property.name == Symbol::mk("cleared"))
            .unwrap();
        assert!(cleared.value.is_none());
        assert!(cleared.perms_update.is_some());

        let metadata = child_definition
            .property_overrides
            .iter()
            .find(|property| property.name == Symbol::mk("metadata"))
            .unwrap();
        assert!(metadata.value.is_none());
        assert!(metadata.perms_update.is_none());
        assert_eq!(metadata.metadata, [(Symbol::mk("source"), v_str("child"))]);

        let streamed_dir = tempfile::tempdir().unwrap();
        dump_snapshot_object_definitions(snapshot.as_ref(), streamed_dir.path()).unwrap();

        let child = std::fs::read_to_string(streamed_dir.path().join("object_1.moo")).unwrap();
        assert!(child.contains("override changed"));
        assert!(child.contains("override unchanged"));
        assert!(child.contains("override permissions"));
        assert!(child.contains("override metadata"));
        assert!(child.contains("override cleared"));
        assert!(
            child
                .lines()
                .any(|line| line.contains("override cleared") && line.ends_with(" clear;"))
        );
        assert!(
            child
                .lines()
                .any(|line| line.contains("override metadata") && line.ends_with(" clear;"))
        );

        // Merge the exported clear state over stale local values, including metadata-only rows.
        let mut loader = db.loader_client().unwrap();
        for name in ["cleared", "metadata", "permissions"] {
            loader
                .set_property(
                    &Obj::mk_id(1),
                    Symbol::mk(name),
                    None,
                    None,
                    Some(v_int(99)),
                )
                .unwrap();
        }
        ObjectDefinitionLoader::new(loader.as_mut())
            .load_single_object(&child, CompileOptions::default(), Default::default())
            .unwrap();
        loader.commit().unwrap();
        let ws = db.new_world_state().unwrap();
        for name in ["cleared", "metadata", "permissions"] {
            assert!(
                ws.is_property_clear(&system_permissions(), &Obj::mk_id(1), Symbol::mk(name))
                    .unwrap()
            );
            assert_eq!(
                ws.retrieve_property(&system_permissions(), &Obj::mk_id(1), Symbol::mk(name))
                    .unwrap(),
                v_int(1)
            );
        }
        assert_eq!(
            ws.get_property_metadata(
                &system_permissions(),
                &Obj::mk_id(1),
                Symbol::mk("metadata"),
                Symbol::mk("source")
            )
            .unwrap(),
            Some(v_str("child"))
        );
    }

    #[test]
    fn streaming_dump_ignores_stale_property_rows() {
        let (db, _) = TxDB::try_open(None, DatabaseConfig::default()).unwrap();
        let db = Arc::new(db);
        let (old_parent, new_parent, child);

        {
            let mut tx = db.new_world_state().unwrap();
            let system = tx
                .create_object(
                    &system_permissions(),
                    &Obj::mk_id(-1),
                    &SYSTEM_OBJECT,
                    BitEnum::new(),
                    ObjectKind::NextObjid,
                )
                .unwrap();
            assert_eq!(system, SYSTEM_OBJECT);
            old_parent = tx
                .create_object(
                    &system_permissions(),
                    &SYSTEM_OBJECT,
                    &SYSTEM_OBJECT,
                    BitEnum::new(),
                    ObjectKind::NextObjid,
                )
                .unwrap();
            new_parent = tx
                .create_object(
                    &system_permissions(),
                    &SYSTEM_OBJECT,
                    &SYSTEM_OBJECT,
                    BitEnum::new(),
                    ObjectKind::NextObjid,
                )
                .unwrap();
            child = tx
                .create_object(
                    &system_permissions(),
                    &old_parent,
                    &SYSTEM_OBJECT,
                    BitEnum::new(),
                    ObjectKind::NextObjid,
                )
                .unwrap();

            tx.define_property(
                &system_permissions(),
                &old_parent,
                &old_parent,
                Symbol::mk("old_parent_property"),
                &SYSTEM_OBJECT,
                BitEnum::new_with(PropFlag::Read) | PropFlag::Write,
                Some(v_int(1)),
            )
            .unwrap();
            tx.update_property(
                &system_permissions(),
                &child,
                Symbol::mk("old_parent_property"),
                &v_int(2),
            )
            .unwrap();

            tx.define_property(
                &system_permissions(),
                &SYSTEM_OBJECT,
                &SYSTEM_OBJECT,
                Symbol::mk("deleted_property"),
                &SYSTEM_OBJECT,
                BitEnum::new_with(PropFlag::Read) | PropFlag::Write,
                Some(v_int(3)),
            )
            .unwrap();
            tx.update_property(
                &system_permissions(),
                &child,
                Symbol::mk("deleted_property"),
                &v_int(4),
            )
            .unwrap();
            tx.commit().unwrap();
        }

        {
            let mut tx = db.new_world_state().unwrap();
            tx.change_parent(&system_permissions(), &child, &new_parent)
                .unwrap();
            tx.delete_property(
                &system_permissions(),
                &SYSTEM_OBJECT,
                Symbol::mk("deleted_property"),
            )
            .unwrap();
            tx.commit().unwrap();
        }

        let snapshot = db.create_snapshot().unwrap();
        let definitions = collect_object_definitions(snapshot.as_ref()).unwrap();
        let child_definition = definitions
            .iter()
            .find(|definition| definition.oid == child)
            .unwrap();
        assert_eq!(child_definition.parent, new_parent);
        assert!(child_definition.property_definitions.is_empty());
        assert!(child_definition.property_overrides.is_empty());
    }

    #[test]
    fn snapshot_merge_handles_non_numeric_fjall_object_order() {
        let (db, _) = TxDB::try_open(None, DatabaseConfig::default()).unwrap();
        let db = Arc::new(db);
        let one = Obj::mk_id(1);
        let two_fifty_six = Obj::mk_id(256);

        {
            let mut tx = db.new_world_state().unwrap();
            let system = tx
                .create_object(
                    &system_permissions(),
                    &Obj::mk_id(-1),
                    &SYSTEM_OBJECT,
                    BitEnum::new(),
                    ObjectKind::NextObjid,
                )
                .unwrap();
            assert_eq!(system, SYSTEM_OBJECT);
            tx.create_object(
                &system_permissions(),
                &SYSTEM_OBJECT,
                &SYSTEM_OBJECT,
                BitEnum::new(),
                ObjectKind::Objid(one),
            )
            .unwrap();
            tx.create_object(
                &system_permissions(),
                &one,
                &SYSTEM_OBJECT,
                BitEnum::new(),
                ObjectKind::Objid(two_fifty_six),
            )
            .unwrap();
            for (object, name) in [(one, "one"), (two_fifty_six, "two_fifty_six")] {
                tx.set_object_metadata(
                    &system_permissions(),
                    &object,
                    Symbol::mk("import_export_id"),
                    v_str(name),
                )
                .unwrap();
            }
            tx.set_object_metadata(
                &system_permissions(),
                &one,
                Symbol::mk("marker"),
                v_str("one"),
            )
            .unwrap();
            tx.commit().unwrap();
        }

        let snapshot = db.create_snapshot().unwrap();
        let mut export = snapshot
            .begin_export(&[Symbol::mk("import_export_id")])
            .unwrap();
        assert!(export.metadata().iter().any(|metadata| {
            metadata.oid == one
                && metadata
                    .values
                    .iter()
                    .any(|(_, value)| value.as_string() == Some("one"))
        }));
        assert!(export.metadata().iter().any(|metadata| {
            metadata.oid == two_fifty_six
                && metadata
                    .values
                    .iter()
                    .any(|(_, value)| value.as_string() == Some("two_fifty_six"))
        }));

        let mut saw_one = false;
        let mut saw_two_fifty_six = false;
        while let Some(object) = export.next_object().unwrap() {
            if object.oid == one {
                saw_one = object
                    .metadata
                    .iter()
                    .any(|(key, value)| *key == Symbol::mk("marker") && value == &v_str("one"));
            }
            if object.oid == two_fifty_six {
                saw_two_fifty_six = object.parent == one;
            }
        }
        assert!(saw_one);
        assert!(saw_two_fifty_six);
    }

    #[test]
    fn object_metadata_controls_export_naming() {
        let (db, _) = TxDB::try_open(None, DatabaseConfig::default()).unwrap();
        let db = Arc::new(db);

        {
            let mut tx = db.new_world_state().unwrap();
            let system_obj = tx
                .create_object(
                    &system_permissions(),
                    &Obj::mk_id(-1),
                    &SYSTEM_OBJECT,
                    BitEnum::new(),
                    ObjectKind::NextObjid,
                )
                .unwrap();
            assert_eq!(system_obj, SYSTEM_OBJECT);

            tx.define_property(
                &system_permissions(),
                &SYSTEM_OBJECT,
                &SYSTEM_OBJECT,
                Symbol::mk("import_export_id"),
                &SYSTEM_OBJECT,
                BitEnum::new_with(PropFlag::Read),
                Some(v_str("legacy_name")),
            )
            .unwrap();
            tx.set_object_metadata(
                &system_permissions(),
                &SYSTEM_OBJECT,
                Symbol::mk("import_export_id"),
                v_str("metadata_name"),
            )
            .unwrap();
            tx.commit().unwrap();
        }

        let snapshot = db.create_snapshot().unwrap();
        let object_defs = collect_object_definitions(snapshot.as_ref()).unwrap();
        let index_names = super::extract_index_names(&object_defs);
        assert_eq!(
            index_names.get(&SYSTEM_OBJECT).map(String::as_str),
            Some("METADATA_NAME")
        );
    }

    #[test]
    fn object_metadata_is_multiline_with_import_export_id_first() {
        let (db, _) = TxDB::try_open(None, DatabaseConfig::default()).unwrap();
        let db = Arc::new(db);

        {
            let mut loader = db.loader_client().unwrap();
            let mut parser = ObjectDefinitionLoader::new(loader.as_mut());
            let spec = r#"
                object #42 [
                    import_export_id -> "sub_utils",
                    import_export_hierarchy -> {"events"}
                ]
                    name: "Sub Utils"
                    owner: #42
                    parent: #-1
                    location: #-1
                endobject"#;

            parser
                .load_single_object(spec, CompileOptions::default(), Default::default())
                .unwrap();
            assert!(matches!(loader.commit(), Ok(CommitResult::Success { .. })));
        }

        let snapshot = db.create_snapshot().unwrap();
        let object_defs = collect_object_definitions(snapshot.as_ref()).unwrap();
        let index_names = super::extract_index_names(&object_defs);
        let object_def = object_defs
            .iter()
            .find(|def| def.oid == Obj::mk_id(42))
            .unwrap();
        let lines = super::dump_object(&index_names, object_def).unwrap();
        let text = lines
            .iter()
            .map(|line| line.as_string().unwrap().to_string())
            .collect::<Vec<_>>()
            .join("\n");

        let id_pos = text.find("import_export_id -> \"sub_utils\"").unwrap();
        let hierarchy_pos = text
            .find("import_export_hierarchy -> {\"events\"}")
            .unwrap();
        assert!(id_pos < hierarchy_pos);
        assert!(text.contains("object SUB_UTILS [\n  import_export_id -> \"sub_utils\",\n"));
    }

    /// Restore a textdump through objdef and compare committed object state.
    #[test]
    fn load_textdump_dump_objdef_restore_objdef() {
        let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let jhcore = manifest_dir.join("../../cores/JHCore-DEV-2.db");

        let tmpdir = tempfile::tempdir().unwrap();
        let tmpdir_path = tmpdir.path();
        let (exported_count, original_verbs, original_properties, original_name, original_parent) = {
            let (db, _) = TxDB::try_open(None, DatabaseConfig::default()).unwrap();
            let db = Arc::new(db);
            let mut loader_client = db.clone().loader_client().unwrap();

            textdump_load(
                loader_client.as_mut(),
                jhcore,
                Version::new(0, 1, 0),
                CompileOptions::default(),
                TextdumpImportOptions::default(),
            )
            .unwrap();
            assert!(matches!(
                loader_client.commit(),
                Ok(CommitResult::Success { .. })
            ));

            let world = db.new_world_state().unwrap();
            let original_name = world
                .name_of(&system_permissions(), &SYSTEM_OBJECT)
                .unwrap();
            let original_parent = world
                .parent_of(&system_permissions(), &SYSTEM_OBJECT)
                .unwrap();
            let snapshot = db.clone().create_snapshot().unwrap();
            let stats = dump_snapshot_object_definitions(snapshot.as_ref(), tmpdir_path).unwrap();
            assert!(stats.objects > 0, "textdump export should contain objects");
            assert!(
                stats.verbs > 0,
                "textdump export should contain verb bodies"
            );
            assert!(
                stats.properties > 0,
                "textdump export should contain properties"
            );
            (
                stats.objects,
                stats.verbs,
                stats.properties,
                original_name,
                original_parent,
            )
        };

        let (db, _) = TxDB::try_open(None, DatabaseConfig::default()).unwrap();
        let db = Arc::new(db);

        // Now load
        let mut loader = db.loader_client().unwrap();
        let mut defloader = ObjectDefinitionLoader::new(loader.as_mut());
        let options = crate::ObjDefLoaderOptions {
            object_kind: None,
            constants: None,
            validate_parent_changes: false,
        };
        let results = defloader
            .load_objdef_directory(CompileOptions::default(), tmpdir_path, options)
            .unwrap();
        assert_eq!(results.loaded_objects.len(), exported_count);
        assert_eq!(results.num_loaded_verbs, original_verbs);
        assert_eq!(results.num_loaded_property_definitions, original_properties);
        assert!(results.commit);
        assert!(matches!(loader.commit(), Ok(CommitResult::Success { .. })));

        let restored = db.new_world_state().unwrap();
        assert_eq!(
            restored
                .name_of(&system_permissions(), &SYSTEM_OBJECT)
                .unwrap(),
            original_name
        );
        assert_eq!(
            restored
                .parent_of(&system_permissions(), &SYSTEM_OBJECT)
                .unwrap(),
            original_parent
        );

        let restored_dir = tempfile::tempdir().unwrap();
        let restored_snapshot = db.create_snapshot().unwrap();
        let restored_stats =
            dump_snapshot_object_definitions(restored_snapshot.as_ref(), restored_dir.path())
                .unwrap();
        assert_eq!(restored_stats.objects, exported_count);
        assert_eq!(restored_stats.verbs, original_verbs);
        assert_eq!(restored_stats.properties, original_properties);
        // A source import must not silently enroll a world with no accepted history.
        let definitions = collect_object_definitions(restored_snapshot.as_ref()).unwrap();
        assert!(
            definitions
                .iter()
                .flat_map(|definition| &definition.verbs)
                .all(|verb| {
                    !verb
                        .metadata
                        .iter()
                        .any(|(key, _)| *key == Symbol::mk(crate::review::BASE_KEY))
                })
        );
        let expected = read_directory_tree(tmpdir_path);
        let actual = read_directory_tree(restored_dir.path());
        assert_eq!(actual.len(), expected.len());
        for (name, bytes) in &expected {
            assert!(
                actual.get(name) == Some(bytes),
                "committed objdef restore changed {name:?}"
            );
        }
    }

    /// Test lambda objdef serialization by creating lambdas and doing a round-trip
    #[test]
    fn test_lambda_objdef_serialization() {
        let tmpdir = tempfile::tempdir().unwrap();
        let tmpdir_path = tmpdir.path();

        // Create database with lambda properties
        let (db1, _) = TxDB::try_open(None, DatabaseConfig::default()).unwrap();
        let db1 = Arc::new(db1);

        {
            let mut tx = db1.new_world_state().unwrap();

            // Create the system object first
            let system_obj = tx
                .create_object(
                    &system_permissions(),
                    &Obj::mk_id(-1), // parent: nothing
                    &SYSTEM_OBJECT,  // owner: self
                    BitEnum::new(),  // flags: none
                    ObjectKind::NextObjid,
                )
                .unwrap();
            assert_eq!(system_obj, SYSTEM_OBJECT);

            tx.set_object_metadata(
                &system_permissions(),
                &SYSTEM_OBJECT,
                Symbol::mk("import_export_id"),
                v_str("sysobj"),
            )
            .unwrap();

            let simple_lambda = parse_literal_value("{x} => x + 1").unwrap();
            let captured_lambda =
                parse_literal_value("{x} => x + base with captured [{base: 42}]").unwrap();

            // Define lambda properties
            tx.define_property(
                &system_permissions(),                               // perms
                &SYSTEM_OBJECT,                                      // definer
                &SYSTEM_OBJECT,                                      // location
                Symbol::mk("simple_lambda"),                         // pname
                &SYSTEM_OBJECT,                                      // owner
                BitEnum::new_with(PropFlag::Read) | PropFlag::Write, // prop_flags
                Some(simple_lambda.clone()),                         // initial_value
            )
            .unwrap();

            tx.define_property(
                &system_permissions(),                               // perms
                &SYSTEM_OBJECT,                                      // definer
                &SYSTEM_OBJECT,                                      // location
                Symbol::mk("captured_lambda"),                       // pname
                &SYSTEM_OBJECT,                                      // owner
                BitEnum::new_with(PropFlag::Read) | PropFlag::Write, // prop_flags
                Some(captured_lambda.clone()),                       // initial_value
            )
            .unwrap();

            tx.commit().unwrap();
        }

        // Force database checkpoint to ensure data is persisted
        db1.checkpoint().unwrap();

        // Dump to objdef format
        {
            let snapshot = db1.create_snapshot().unwrap();
            dump_snapshot_object_definitions(snapshot.as_ref(), tmpdir_path).unwrap();
        }

        // Read the generated objdef file to verify lambda syntax
        let system_file = tmpdir_path.join("sysobj.moo");
        assert!(system_file.exists(), "System object file should be created");

        let content = std::fs::read_to_string(&system_file).unwrap();

        // Verify lambda syntax appears in the file with correct format
        assert!(
            content.contains("simple_lambda"),
            "Should contain simple_lambda property"
        );
        assert!(
            content.contains("captured_lambda"),
            "Should contain captured_lambda property"
        );
        assert!(content.contains("=>"), "Should contain lambda arrow syntax");
        assert!(
            content.contains("{x} => x + 1"),
            "Should contain correct lambda syntax"
        );

        // Verify the new variable name mapping format in captured environments
        assert!(
            content.contains("with captured"),
            "Should contain captured environment metadata"
        );
        assert!(
            content.contains("base: 42"),
            "Should contain the captured variable name and value"
        );

        // Load objdef back into new database - should now work with literal_lambda support
        let (db2, _) = TxDB::try_open(None, DatabaseConfig::default()).unwrap();
        let db2 = Arc::new(db2);

        {
            let mut loader = db2.loader_client().unwrap();
            let mut defloader = ObjectDefinitionLoader::new(loader.as_mut());
            let options = crate::ObjDefLoaderOptions {
                object_kind: None,
                constants: None,
                validate_parent_changes: false,
            };
            defloader
                .load_objdef_directory(CompileOptions::default(), tmpdir_path, options)
                .unwrap();
            assert!(matches!(loader.commit(), Ok(CommitResult::Success { .. })));
        }

        // Verify lambdas were loaded correctly
        {
            let tx = db2.new_world_state().unwrap();

            let simple_prop = tx
                .retrieve_property(
                    &system_permissions(),
                    &SYSTEM_OBJECT,
                    Symbol::mk("simple_lambda"),
                )
                .unwrap();
            assert!(
                simple_prop.as_lambda().is_some(),
                "Simple lambda should be loaded as lambda"
            );
            assert!(to_literal(&simple_prop).contains("x + 1"));

            let captured_prop = tx
                .retrieve_property(
                    &system_permissions(),
                    &SYSTEM_OBJECT,
                    Symbol::mk("captured_lambda"),
                )
                .unwrap();
            assert!(
                captured_prop.as_lambda().is_some(),
                "Captured lambda should be loaded as lambda"
            );

            if let Some(lambda) = captured_prop.as_lambda() {
                let captures = lambda
                    .0
                    .captured_env
                    .iter()
                    .flatten()
                    .filter(|value| !value.is_none())
                    .cloned()
                    .collect::<Vec<_>>();
                assert_eq!(captures, vec![v_int(42)]);
            }
        }
    }

    /// Test that import_export_id metadata can be inferred for first dump naming
    #[test]
    fn test_import_export_id_auto_creation() {
        let tmpdir = tempfile::tempdir().unwrap();
        let tmpdir_path = tmpdir.path();

        let (db, _) = TxDB::try_open(None, DatabaseConfig::default()).unwrap();
        let db = Arc::new(db);

        // Create a simple hierarchy: #0 (system) -> #1 (parent) -> #2 (child)
        {
            let mut tx = db.new_world_state().unwrap();

            // Create system object
            let system_obj = tx
                .create_object(
                    &system_permissions(),
                    &Obj::mk_id(-1),
                    &SYSTEM_OBJECT,
                    BitEnum::new(),
                    ObjectKind::NextObjid,
                )
                .unwrap();
            assert_eq!(system_obj, SYSTEM_OBJECT);

            // Create parent object
            let parent_obj = tx
                .create_object(
                    &system_permissions(),
                    &SYSTEM_OBJECT,
                    &SYSTEM_OBJECT,
                    BitEnum::new(),
                    ObjectKind::NextObjid,
                )
                .unwrap();
            assert_eq!(parent_obj, Obj::mk_id(1));

            // Create child object
            let child_obj = tx
                .create_object(
                    &system_permissions(),
                    &parent_obj,
                    &SYSTEM_OBJECT,
                    BitEnum::new(),
                    ObjectKind::NextObjid,
                )
                .unwrap();
            assert_eq!(child_obj, Obj::mk_id(2));

            // Add a property to system object that references parent (so parent gets a constant)
            tx.define_property(
                &system_permissions(),
                &SYSTEM_OBJECT,
                &SYSTEM_OBJECT,
                Symbol::mk("parent_ref"),
                &SYSTEM_OBJECT,
                BitEnum::new_with(PropFlag::Read) | PropFlag::Write,
                Some(v_obj(parent_obj)),
            )
            .unwrap();

            tx.commit().unwrap();
        }

        // Dump to objdef
        {
            let snapshot = db.create_snapshot().unwrap();
            let stats = dump_snapshot_object_definitions(snapshot.as_ref(), tmpdir_path).unwrap();
            assert_eq!(stats.objects, 3);
        }
        for object_id in 0..=2 {
            let path = tmpdir_path.join(format!("object_{object_id}.moo"));
            let contents = std::fs::read_to_string(path).unwrap();
            assert!(contents.contains(&format!("object #{object_id}")));
        }
        let system = std::fs::read_to_string(tmpdir_path.join("object_0.moo")).unwrap();
        assert!(system.contains("property parent_ref (owner: #0, flags: \"rw\") = #1;"));
    }

    #[test]
    fn legacy_naming_properties_are_normalized_on_import() {
        let (db, _) = TxDB::try_open(None, DatabaseConfig::default()).unwrap();
        let db = Arc::new(db);
        let mut loader = db.loader_client().unwrap();
        let mut defloader = ObjectDefinitionLoader::new(loader.as_mut());
        defloader
            .load_single_object(
                r#"
                object #0
                    name: "System"
                    owner: #0
                    parent: #-1
                    location: #-1
                    property import_export_id (owner: #0, flags: "r") = "sysobj";
                    property import_export_hierarchy (owner: #0, flags: "r") = {"core"};
                endobject
                "#,
                CompileOptions::default(),
                Default::default(),
            )
            .unwrap();
        loader.commit().unwrap();

        let tx = db.new_world_state().unwrap();
        let export_id = tx
            .get_object_metadata(
                &system_permissions(),
                &SYSTEM_OBJECT,
                Symbol::mk("import_export_id"),
            )
            .unwrap()
            .unwrap();
        assert_eq!(export_id.as_string(), Some("sysobj"));
        let hierarchy = tx
            .get_object_metadata(
                &system_permissions(),
                &SYSTEM_OBJECT,
                Symbol::mk("import_export_hierarchy"),
            )
            .unwrap()
            .unwrap();
        assert_eq!(hierarchy.as_list().unwrap().len(), 1);
        assert!(
            tx.get_property_info(
                &system_permissions(),
                &SYSTEM_OBJECT,
                Symbol::mk("import_export_id")
            )
            .is_err()
        );
    }

    /// Test anonymous object objdef round-trip: create anonymous objects, dump them, reload, and verify
    #[test]
    fn test_anonymous_object_objdef_roundtrip() {
        let tmpdir = tempfile::tempdir().unwrap();
        let tmpdir_path = tmpdir.path();

        // Create database with anonymous objects and properties
        let (db1, _) = TxDB::try_open(None, DatabaseConfig::default()).unwrap();
        let db1 = Arc::new(db1);

        let anon_obj1;
        let anon_obj2;
        {
            let mut tx = db1.new_world_state().unwrap();

            // Create the system object first
            let system_obj = tx
                .create_object(
                    &system_permissions(),
                    &Obj::mk_id(-1), // parent: nothing
                    &SYSTEM_OBJECT,  // owner: self
                    BitEnum::new(),  // flags: none
                    ObjectKind::NextObjid,
                )
                .unwrap();
            assert_eq!(system_obj, SYSTEM_OBJECT);

            // Add import_export_id so the object gets a file during dump
            tx.set_object_metadata(
                &system_permissions(),
                &SYSTEM_OBJECT,
                Symbol::mk("import_export_id"),
                v_str("sysobj"),
            )
            .unwrap();

            // Create anonymous objects
            anon_obj1 = tx
                .create_object(
                    &system_permissions(),
                    &SYSTEM_OBJECT, // parent: system
                    &SYSTEM_OBJECT, // owner: system
                    BitEnum::new(), // flags: none
                    ObjectKind::Anonymous,
                )
                .unwrap();

            anon_obj2 = tx
                .create_object(
                    &system_permissions(),
                    &SYSTEM_OBJECT, // parent: system
                    &SYSTEM_OBJECT, // owner: system
                    BitEnum::new(), // flags: none
                    ObjectKind::Anonymous,
                )
                .unwrap();

            // Verify they are anonymous
            assert!(anon_obj1.is_anonymous());
            assert!(anon_obj2.is_anonymous());
            assert_ne!(anon_obj1, anon_obj2);

            // Add properties that reference anonymous objects
            tx.define_property(
                &system_permissions(),                               // perms
                &SYSTEM_OBJECT,                                      // definer
                &SYSTEM_OBJECT,                                      // location
                Symbol::mk("anon_ref1"),                             // pname
                &SYSTEM_OBJECT,                                      // owner
                BitEnum::new_with(PropFlag::Read) | PropFlag::Write, // prop_flags
                Some(v_obj(anon_obj1)),                              // initial_value
            )
            .unwrap();

            tx.define_property(
                &system_permissions(),                                          // perms
                &SYSTEM_OBJECT,                                                 // definer
                &SYSTEM_OBJECT,                                                 // location
                Symbol::mk("anon_list"),                                        // pname
                &SYSTEM_OBJECT,                                                 // owner
                BitEnum::new_with(PropFlag::Read) | PropFlag::Write,            // prop_flags
                Some(v_list(&[v_obj(anon_obj1), v_obj(anon_obj2), v_int(42)])), // list with anon refs
            )
            .unwrap();

            // Add a property to the anonymous object itself
            tx.define_property(
                &system_permissions(),                               // perms
                &anon_obj1,                                          // definer
                &anon_obj1,                                          // location
                Symbol::mk("anon_prop"),                             // pname
                &SYSTEM_OBJECT,                                      // owner
                BitEnum::new_with(PropFlag::Read) | PropFlag::Write, // prop_flags
                Some(v_str("anonymous object property")),            // initial_value
            )
            .unwrap();

            tx.commit().unwrap();
        }

        // Force database checkpoint to ensure data is persisted
        db1.checkpoint().unwrap();

        // Dump to objdef format
        {
            let snapshot = db1.create_snapshot().unwrap();
            dump_snapshot_object_definitions(snapshot.as_ref(), tmpdir_path).unwrap();
        }

        // Verify _anonymous_objects.moo file was created
        let anon_file = tmpdir_path.join("_anonymous_objects.moo");
        assert!(
            anon_file.exists(),
            "_anonymous_objects.moo file should be created"
        );

        // Read and verify anonymous object syntax in the file
        let anon_content = std::fs::read_to_string(&anon_file).unwrap();
        assert!(
            anon_content.contains("#anon_"),
            "Should contain anonymous object syntax"
        );
        assert!(
            anon_content.contains("object #anon_"),
            "Should contain object definitions"
        );
        assert!(
            anon_content.contains("anon_prop"),
            "Should contain anonymous object properties"
        );

        // Verify system object file contains references to anonymous objects
        let system_file = tmpdir_path.join("sysobj.moo");
        assert!(system_file.exists(), "System object file should be created");

        let system_content = std::fs::read_to_string(&system_file).unwrap();
        println!("System file content after fix:\n{system_content}");

        assert!(
            system_content.contains("anon_ref1"),
            "Should contain anon_ref1 property"
        );
        assert!(
            system_content.contains("anon_list"),
            "Should contain anon_list property"
        );

        // The system file should contain direct anonymous object references since they don't get constants
        assert!(
            system_content.contains("#anon_"),
            "Should contain direct anonymous object references"
        );

        // Verify constants.moo file exists but doesn't contain anonymous object constants
        let constants_file = tmpdir_path.join("constants.moo");
        assert!(
            constants_file.exists(),
            "constants.moo file should be created"
        );

        let constants_content = std::fs::read_to_string(&constants_file).unwrap();

        // Constants file should NOT contain anonymous object constants (they shouldn't have constants)
        assert!(
            !constants_content.contains("#anon_"),
            "constants.moo should not define anonymous object constants"
        );

        // Load objdef back into new database
        let (db2, _) = TxDB::try_open(None, DatabaseConfig::default()).unwrap();
        let db2 = Arc::new(db2);

        {
            let mut loader = db2.loader_client().unwrap();
            let mut defloader = ObjectDefinitionLoader::new(loader.as_mut());
            let options = crate::ObjDefLoaderOptions {
                object_kind: None,
                constants: None,
                validate_parent_changes: false,
            };
            defloader
                .load_objdef_directory(CompileOptions::default(), tmpdir_path, options)
                .unwrap();
            assert!(matches!(loader.commit(), Ok(CommitResult::Success { .. })));
        }

        // Verify anonymous objects were loaded correctly
        {
            let tx = db2.new_world_state().unwrap();

            // Get the anonymous object reference from system object property
            let anon_ref_prop = tx
                .retrieve_property(
                    &system_permissions(),
                    &SYSTEM_OBJECT,
                    Symbol::mk("anon_ref1"),
                )
                .unwrap();
            let loaded_anon_obj1 = anon_ref_prop.as_object().unwrap();
            assert!(
                loaded_anon_obj1.is_anonymous(),
                "Loaded object should be anonymous"
            );

            // Get the list with anonymous objects
            let anon_list_prop = tx
                .retrieve_property(
                    &system_permissions(),
                    &SYSTEM_OBJECT,
                    Symbol::mk("anon_list"),
                )
                .unwrap();
            let list = anon_list_prop.as_list().unwrap();
            assert_eq!(list.len(), 3, "List should have 3 elements");

            let list_anon_obj1 = list.iter().next().unwrap().as_object().unwrap();
            let list_anon_obj2 = list.iter().nth(1).unwrap().as_object().unwrap();
            assert!(
                list_anon_obj1.is_anonymous(),
                "First list object should be anonymous"
            );
            assert!(
                list_anon_obj2.is_anonymous(),
                "Second list object should be anonymous"
            );
            assert_ne!(
                list_anon_obj1, list_anon_obj2,
                "Anonymous objects should be different"
            );

            // Verify the property on the anonymous object itself
            let anon_prop = tx
                .retrieve_property(
                    &system_permissions(),
                    &loaded_anon_obj1,
                    Symbol::mk("anon_prop"),
                )
                .unwrap();
            assert_eq!(
                anon_prop.as_string().unwrap(),
                "anonymous object property",
                "Anonymous object property should be preserved"
            );

            // Verify anonymous objects are valid and functional
            assert!(
                tx.valid(&loaded_anon_obj1).unwrap(),
                "Anonymous object should be valid"
            );
            assert_eq!(
                tx.parent_of(&system_permissions(), &loaded_anon_obj1)
                    .unwrap(),
                SYSTEM_OBJECT,
                "Anonymous object parent should be preserved"
            );
            assert_eq!(
                tx.owner_of(&loaded_anon_obj1).unwrap(),
                SYSTEM_OBJECT,
                "Anonymous object owner should be preserved"
            );
        }
    }

    #[test]
    fn export_accepts_slash_separated_hierarchies() {
        use crate::import_export_hierarchy;

        let source = tempfile::tempdir().unwrap();
        std::fs::write(source.path().join("rooms.moo"), r#"
            object #0 [import_export_id -> "hall", import_export_hierarchy -> "areas/lobby"]
                owner: #0
            endobject
            object #1 [import_export_id -> "oak", import_export_hierarchy -> "world/woods/trees"]
                owner: #0
            endobject
            object #2 [import_export_id -> "elm", import_export_hierarchy -> {"world", "woods", "trees"}]
                owner: #0
            endobject
        "#).unwrap();
        let db = import_directories(&[source.path().to_path_buf()]);
        let out = tempfile::tempdir().unwrap();
        dump_snapshot_object_definitions(db.create_snapshot().unwrap().as_ref(), out.path())
            .unwrap();
        for file in [
            "areas/lobby/hall.moo",
            "world/woods/trees/oak.moo",
            "world/woods/trees/elm.moo",
        ] {
            assert!(out.path().join(file).is_file(), "{file}");
        }
        let restored = import_directories(&[out.path().to_path_buf()]);
        let snapshot = restored.create_snapshot().unwrap();
        assert!(
            snapshot
                .get_object_metadata(&SYSTEM_OBJECT)
                .unwrap()
                .contains(&(import_export_hierarchy(), v_str("areas/lobby")))
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn export_retries_when_only_the_complete_file_path_is_too_long() {
        use crate::{import_export_hierarchy, import_export_id};
        use moor_var::NOTHING;

        let out = tempfile::tempdir().unwrap();
        // Linux accepts the directory but neither filename fits in a 4096-byte path.
        let mut dir = out.path().to_path_buf();
        while dir.as_os_str().len() < 4078 {
            dir.push("a".repeat((4078 - dir.as_os_str().len()).min(200)));
        }
        std::fs::create_dir_all(&dir).unwrap();
        let hierarchy = dir.strip_prefix(out.path()).unwrap().to_str().unwrap();
        let id = "a_regular_object_with_a_long_filename";

        let (db, _) = TxDB::try_open(None, DatabaseConfig::default()).unwrap();
        let mut tx = db.new_world_state().unwrap();
        let perms = system_permissions();
        for (kind, nested) in [
            (ObjectKind::NextObjid, true),
            (ObjectKind::Anonymous, false),
            (ObjectKind::Anonymous, true),
            (ObjectKind::Anonymous, true),
        ] {
            let oid = tx
                .create_object(&perms, &NOTHING, &SYSTEM_OBJECT, BitEnum::new(), kind)
                .unwrap();
            if oid == SYSTEM_OBJECT {
                tx.set_object_metadata(&perms, &oid, import_export_id(), v_str(id))
                    .unwrap();
            }
            if nested {
                tx.set_object_metadata(&perms, &oid, import_export_hierarchy(), v_str(hierarchy))
                    .unwrap();
            }
        }
        tx.commit().unwrap();

        dump_snapshot_object_definitions(db.create_snapshot().unwrap().as_ref(), out.path())
            .unwrap();
        assert!(out.path().join(format!("{id}.moo")).is_file());
        let restored = import_directories(&[out.path().to_path_buf()]);
        let snapshot = restored.create_snapshot().unwrap();
        assert_eq!(snapshot.begin_export(&[]).unwrap().object_count(), 4);
        assert!(
            snapshot
                .get_object_metadata(&SYSTEM_OBJECT)
                .unwrap()
                .contains(&(import_export_hierarchy(), v_str(hierarchy)))
        );
    }

    #[test]
    fn export_falls_back_without_losing_objects_or_overwriting_files() {
        use crate::{
            import_export_hierarchy, import_export_id,
            package::{package_key, unpackaged_directory_key},
        };
        use moor_var::NOTHING;

        let outer = tempfile::tempdir().unwrap();
        let dump = outer.path().join("dump");
        let (db, _) = TxDB::try_open(None, DatabaseConfig::default()).unwrap();
        let mut tx = db.new_world_state().unwrap();
        let absolute = outer.path().join("outside");
        let absolute = absolute.to_str().unwrap();
        let long_name = "a".repeat(300);
        let cases = [
            (
                "sysobj",
                Some((unpackaged_directory_key(), v_str("../outside"))),
            ),
            ("../escaped", None),
            ("object_1", None),
            ("constants", None),
            ("package", None),
            ("_anonymous_objects", None),
            (
                "bad_path",
                Some((import_export_hierarchy(), v_str("rooms/../outside"))),
            ),
            (
                "bad_list",
                Some((
                    import_export_hierarchy(),
                    v_list(&[v_str(".."), v_str("outside")]),
                )),
            ),
            ("bad_package", Some((package_key(), v_str("../outside")))),
            ("square", Some((package_key(), v_str("unpackaged")))),
            (
                "normal",
                Some((import_export_hierarchy(), v_str("town/market"))),
            ),
            ("Mixed", None),
            ("mixed", None),
            (absolute, None),
            ("sub/dir", None),
            (
                "absolute_path",
                Some((import_export_hierarchy(), v_str(absolute))),
            ),
            (
                "absolute_list",
                Some((import_export_hierarchy(), v_list(&[v_str(absolute)]))),
            ),
            (
                "long_name",
                Some((import_export_hierarchy(), v_str(&long_name))),
            ),
            (&long_name, None),
        ];
        for (i, (id, extra)) in cases.iter().enumerate() {
            let oid = tx
                .create_object(
                    &system_permissions(),
                    &NOTHING,
                    &SYSTEM_OBJECT,
                    BitEnum::new(),
                    ObjectKind::NextObjid,
                )
                .unwrap();
            assert_eq!(oid, Obj::mk_id(i as i32));
            tx.set_object_metadata(&system_permissions(), &oid, import_export_id(), v_str(id))
                .unwrap();
            if let Some((key, value)) = extra {
                tx.set_object_metadata(&system_permissions(), &oid, *key, value.clone())
                    .unwrap();
            }
        }
        tx.commit().unwrap();

        let snapshot = db.create_snapshot().unwrap();
        let stats = dump_snapshot_object_definitions(snapshot.as_ref(), &dump).unwrap();
        assert_eq!(stats.objects, cases.len());
        assert_eq!(std::fs::read_dir(outer.path()).unwrap().count(), 1);
        assert!(dump.join("unpackaged/square.moo").is_file());
        let files = read_directory_tree(&dump);
        assert_eq!(files.len(), cases.len() + 2);
        let plain = Path::new("unpackaged-objects");
        for file in [
            "object_1.moo",
            "object-1.moo",
            "town/market/normal.moo",
            "bad_path.moo",
            "bad_list.moo",
            "absolute_path.moo",
            "absolute_list.moo",
            "long_name.moo",
        ] {
            assert!(files.contains_key(&plain.join(file)), "{file}");
        }

        let restored = import_directories(&[dump]);
        let after = restored.create_snapshot().unwrap();
        assert_eq!(after.begin_export(&[]).unwrap().object_count(), cases.len());
        for (i, (id, extra)) in cases.iter().enumerate() {
            let oid = Obj::mk_id(i as i32);
            let metadata = after.get_object_metadata(&oid).unwrap();
            let saved_id = metadata
                .iter()
                .find(|(key, _)| *key == import_export_id())
                .unwrap();
            assert_eq!(saved_id.1.as_string(), Some(*id), "{oid}");
            if let Some(entry) = extra
                && entry.0 != unpackaged_directory_key()
            {
                assert!(metadata.contains(entry), "{oid}: {metadata:?}");
            }
        }
    }
}
