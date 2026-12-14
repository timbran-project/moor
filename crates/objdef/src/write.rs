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

use crate::dump::{ObjectDumpError, ObjectDumpOptions};
use moor_common::model::{
    ObjFlag, PrepSpec, VerbArgsSpec, VerbFlag, prop_flags_string, verb_perms_string,
};
use moor_compiler::{
    NAMESPACE_SEPARATOR, ObjPropDef, ObjPropOverride, ObjVerbDef, ObjectDefinition,
    PackageDeclaration, program_to_tree, to_literal, to_literal_objsub, unparse_objsub,
};
use moor_var::{
    NOTHING, Obj, Symbol, Var,
    program::{NativeProgram, ProgramType},
    v_arc_str, v_str, v_string,
};
use std::{collections::HashMap, io::Write, path::Path};

pub(crate) struct DumpLines {
    pub(crate) lines: Vec<Var>,
}

struct LineCollector {
    lines: Vec<Var>,
    current: Vec<u8>,
}

impl LineCollector {
    fn new() -> Self {
        Self {
            lines: Vec::new(),
            current: Vec::new(),
        }
    }

    fn finish(mut self) -> Result<DumpLines, ObjectDumpError> {
        if !self.current.is_empty() {
            let line = String::from_utf8(self.current).map_err(|e| {
                ObjectDumpError::Io(std::io::Error::new(std::io::ErrorKind::InvalidData, e))
            })?;
            self.lines.push(v_str(&line));
        }
        Ok(DumpLines { lines: self.lines })
    }
}

impl Write for LineCollector {
    fn write(&mut self, buf: &[u8]) -> Result<usize, std::io::Error> {
        self.current.extend_from_slice(buf);
        while let Some(pos) = self.current.iter().position(|b| *b == b'\n') {
            let line_bytes = self.current.drain(..pos).collect::<Vec<u8>>();
            self.current.drain(..1);
            let line = String::from_utf8(line_bytes)
                .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
            self.lines.push(v_str(&line));
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> Result<(), std::io::Error> {
        Ok(())
    }
}

// Return the object number and if this is $nameable thing, put a // $comment.
// For anonymous objects, show the full internal ID in objdef context.
fn canon_name(oid: &Obj, index_names: &HashMap<Obj, String>) -> String {
    if let Some(name) = index_names.get(oid) {
        return name.clone();
    };

    if oid.is_anonymous()
        && let Some(anon_id) = oid.anonymous_objid()
    {
        let (autoincrement, rng, epoch_ms) = anon_id.components();
        let first_group = ((autoincrement as u64) << 6) | (rng as u64);
        return format!("#anon_{first_group:06X}-{epoch_ms:010X}");
    }

    format!("{oid}")
}

fn propname(pname: Symbol) -> String {
    let s = pname.as_arc_str();
    if !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
        s.to_string()
    } else {
        let name = v_arc_str(s);
        to_literal(&name)
    }
}

pub(crate) fn generate_constants_file(
    index_names: &HashMap<Obj, String>,
    hierarchies: &HashMap<Obj, Vec<String>>,
    directory_path: &Path,
) -> Result<(), ObjectDumpError> {
    let mut constants_file =
        std::fs::File::create(directory_path.join(crate::package::CONSTANTS_FILE))?;
    write_constant_groups(index_names, hierarchies, &mut constants_file)
}

/// Write a package's `package.moo`: its declaration, then the constants of the objects it owns,
/// named without the package qualifier.
pub(crate) fn generate_package_file(
    declaration: &PackageDeclaration,
    index_names: &HashMap<Obj, String>,
    constants: &HashMap<Obj, String>,
    hierarchies: &HashMap<Obj, Vec<String>>,
    directory_path: &Path,
) -> Result<(), ObjectDumpError> {
    let mut file = std::fs::File::create(directory_path.join(crate::package::PACKAGE_FILE))?;
    write!(file, "package {}", to_literal(&v_str(&declaration.name)))?;
    let entries = metadata_entries(index_names, declaration.attributes.iter());
    if !entries.is_empty() {
        writeln!(file, " [")?;
        for (idx, entry) in entries.iter().enumerate() {
            let comma = if idx + 1 == entries.len() { "" } else { "," };
            writeln!(file, "  {entry}{comma}")?;
        }
        write!(file, "]")?;
    }
    writeln!(file, ";")?;
    if !constants.is_empty() {
        writeln!(file)?;
    }
    write_constant_groups(constants, hierarchies, &mut file)
}

fn write_constant_groups<W: Write>(
    index_names: &HashMap<Obj, String>,
    hierarchies: &HashMap<Obj, Vec<String>>,
    constants_file: &mut W,
) -> Result<(), ObjectDumpError> {
    let mut grouped: HashMap<String, Vec<(Obj, String)>> = HashMap::new();

    for (obj, constant_name) in index_names.iter() {
        let hierarchy_path = hierarchies
            .get(obj)
            .map(|h| h.join("/"))
            .unwrap_or_default();
        grouped
            .entry(hierarchy_path)
            .or_default()
            .push((*obj, constant_name.clone()));
    }

    let mut sorted_groups: Vec<_> = grouped.into_iter().collect();
    sorted_groups.sort_by(|a, b| a.0.cmp(&b.0));

    let mut wrote_group = false;

    for (hierarchy_path, mut objects) in sorted_groups {
        objects.sort_by_key(|a| a.0.as_u64());

        if !hierarchy_path.is_empty() {
            if wrote_group {
                constants_file.write_all(b"\n")?;
            }
            writeln!(constants_file, "// {}", hierarchy_path)?;
            wrote_group = true;
        }

        for (obj, constant_name) in objects {
            let obj_ref = canon_name(&obj, &HashMap::new());
            writeln!(
                constants_file,
                "define {} = {};",
                constant_name.to_ascii_uppercase(),
                obj_ref
            )?;
            wrote_group = true;
        }
    }

    Ok(())
}

pub(crate) fn collect_dump_object_lines(
    index_names: &HashMap<Obj, String>,
    code_names: &HashMap<Obj, String>,
    o: &ObjectDefinition,
    options: ObjectDumpOptions,
) -> Result<DumpLines, ObjectDumpError> {
    let mut collector = LineCollector::new();
    write_dump_object(index_names, code_names, o, options, &mut collector)?;
    collector.finish()
}

/// The names verb code writes for objects: their qualified package constants, such as
/// `core::ROOT`. Bare constant names would read as variables there. `#0` and negative numbers
/// keep their literal form.
pub(crate) fn code_names(index_names: &HashMap<Obj, String>) -> HashMap<Obj, String> {
    index_names
        .iter()
        .filter(|(oid, name)| {
            name.contains(NAMESPACE_SEPARATOR) && oid.is_positive() && !oid.is_sysobj()
        })
        .map(|(oid, name)| (*oid, name.clone()))
        .collect()
}

pub(crate) fn write_dump_object<W: Write>(
    index_names: &HashMap<Obj, String>,
    code_names: &HashMap<Obj, String>,
    o: &ObjectDefinition,
    options: ObjectDumpOptions,
    writer: &mut W,
) -> Result<(), ObjectDumpError> {
    validate_verb_names(o)?;
    write_validated_dump_object(index_names, code_names, o, options, writer)
}

pub(crate) fn write_validated_dump_object<W: Write>(
    index_names: &HashMap<Obj, String>,
    code_names: &HashMap<Obj, String>,
    o: &ObjectDefinition,
    options: ObjectDumpOptions,
    writer: &mut W,
) -> Result<(), ObjectDumpError> {
    let object_decl = format!("object {}", canon_name(&o.oid, index_names));
    write!(writer, "{object_decl}")?;
    write_object_metadata_suffix(index_names, &o.metadata, options, writer)?;
    writeln!(writer)?;
    write_dump_object_header(index_names, o, "  ", writer)?;
    if !o.property_definitions.is_empty() {
        writeln!(writer)?;
    }
    for pd in &o.property_definitions {
        write_property_definition(index_names, "  ", pd, options, writer)?;
    }
    if !o.property_overrides.is_empty() {
        writeln!(writer)?;
    }
    for ps in &o.property_overrides {
        write_property_override(index_names, "  ", ps, options, writer)?;
    }
    for v in &o.verbs {
        writeln!(writer)?;
        write_verb(index_names, code_names, "  ", v, &o.oid, options, writer)?;
    }
    writeln!(writer, "endobject")?;
    Ok(())
}

pub(crate) fn validate_verb_names(object: &ObjectDefinition) -> Result<(), ObjectDumpError> {
    for (verb_index, verb) in object.verbs.iter().enumerate() {
        if verb.names.is_empty() || verb.names.iter().any(|name| name.as_arc_str().is_empty()) {
            return Err(ObjectDumpError::EmptyVerbName {
                obj: object.oid,
                verb_index: verb_index + 1,
            });
        }
    }
    Ok(())
}

fn write_dump_object_header<W: Write>(
    index_names: &HashMap<Obj, String>,
    o: &ObjectDefinition,
    indent: &str,
    writer: &mut W,
) -> Result<(), std::io::Error> {
    let parent = canon_name(&o.parent, index_names);
    let location = canon_name(&o.location, index_names);
    let owner = canon_name(&o.owner, index_names);
    let name = v_str(&o.name);

    writeln!(writer, "{indent}name: {}", to_literal(&name))?;
    if o.parent != NOTHING {
        writeln!(writer, "{indent}parent: {parent}")?;
    }
    if o.location != NOTHING {
        writeln!(writer, "{indent}location: {location}")?;
    }
    writeln!(writer, "{indent}owner: {owner}")?;
    if o.flags.contains(ObjFlag::User) {
        writeln!(writer, "{indent}player: true")?;
    }
    if o.flags.contains(ObjFlag::Wizard) {
        writeln!(writer, "{indent}wizard: true")?;
    }
    if o.flags.contains(ObjFlag::Programmer) {
        writeln!(writer, "{indent}programmer: true")?;
    }
    if o.flags.contains(ObjFlag::Fertile) {
        writeln!(writer, "{indent}fertile: true")?;
    }
    if o.flags.contains(ObjFlag::Read) {
        writeln!(writer, "{indent}readable: true")?;
    }
    if o.flags.contains(ObjFlag::Write) {
        writeln!(writer, "{indent}writeable: true")?;
    }
    Ok(())
}

fn write_verb<W: Write>(
    index_names: &HashMap<Obj, String>,
    code_names: &HashMap<Obj, String>,
    indent: &str,
    v: &ObjVerbDef,
    obj: &Obj,
    options: ObjectDumpOptions,
    writer: &mut W,
) -> Result<(), ObjectDumpError> {
    let owner = canon_name(&v.owner, index_names);
    let is_method = v.argspec == VerbArgsSpec::this_none_this() && v.flags.contains(VerbFlag::Exec);

    let joined_names: String = v
        .names
        .iter()
        .map(|s| s.to_string())
        .collect::<Vec<String>>()
        .join(" ");

    let names = if v.names.len() == 1
        && !v.names[0].as_arc_str().is_empty()
        && v.names[0]
            .as_arc_str()
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_')
    {
        v.names[0].as_arc_str().to_string()
    } else {
        to_literal(&v_string(joined_names.clone()))
    };

    let program = match &v.program {
        ProgramType::Native(native) => {
            return write_native_verb(index_names, indent, v, &names, native, options, writer);
        }
        ProgramType::MooR(program) => program,
    };
    let decompiled = program_to_tree(program).map_err(|e| ObjectDumpError::DecompileError {
        obj: *obj,
        verb_name: joined_names.clone(),
        reason: e.to_string(),
    })?;
    let unparsed = unparse_objsub(&decompiled, false, true, code_names).map_err(|e| {
        ObjectDumpError::UnparseError {
            obj: *obj,
            verb_name: joined_names.clone(),
            reason: e.to_string(),
        }
    })?;

    if is_method {
        let default_flags = VerbFlag::rxd();
        let header = if v.flags == default_flags {
            format!("{indent}method {names} owner: {owner}")
        } else {
            let vflags = verb_perms_string(v.flags);
            format!("{indent}method {names} owner: {owner} flags: \"{vflags}\"")
        };
        write!(writer, "{header}")?;
        write_metadata_suffix(
            index_names,
            indent,
            header.len(),
            &v.metadata,
            options,
            writer,
        )?;
        writeln!(writer)?;
        for line in unparsed {
            writeln!(writer, "{indent}{indent}{line}")?;
        }
        writeln!(writer, "{indent}endmethod")?;
    } else {
        let vflags = verb_perms_string(v.flags);
        let prepspec = match v.argspec.prep {
            PrepSpec::Any => "any".to_string(),
            PrepSpec::None => "none".to_string(),
            PrepSpec::Other(p) => p.to_string_single().to_string(),
        };
        let verbargsspec = format!(
            "{} {} {}",
            v.argspec.dobj.to_string(),
            prepspec,
            v.argspec.iobj.to_string(),
        );
        let header =
            format!("{indent}verb {names} ({verbargsspec}) owner: {owner} flags: \"{vflags}\"");
        write!(writer, "{header}")?;
        write_metadata_suffix(
            index_names,
            indent,
            header.len(),
            &v.metadata,
            options,
            writer,
        )?;
        writeln!(writer)?;
        for line in unparsed {
            writeln!(writer, "{indent}{indent}{line}")?;
        }
        writeln!(writer, "{indent}endverb")?;
    }
    Ok(())
}

/// A native verb on one line, `native NAMES [(ARGSPEC)] owner: OWNER [flags: "FLAGS"] "library"
/// "function"`, leaving out the method defaults `(this none this)` and `"rxd"`.
fn write_native_verb<W: Write>(
    index_names: &HashMap<Obj, String>,
    indent: &str,
    v: &ObjVerbDef,
    names: &str,
    native: &NativeProgram,
    options: ObjectDumpOptions,
    writer: &mut W,
) -> Result<(), ObjectDumpError> {
    let owner = canon_name(&v.owner, index_names);
    let mut header = format!("{indent}native {names}");
    if v.argspec != VerbArgsSpec::this_none_this() {
        let prepspec = match v.argspec.prep {
            PrepSpec::Any => "any".to_string(),
            PrepSpec::None => "none".to_string(),
            PrepSpec::Other(p) => p.to_string_single().to_string(),
        };
        header.push_str(&format!(
            " ({} {prepspec} {})",
            v.argspec.dobj.to_string(),
            v.argspec.iobj.to_string()
        ));
    }
    header.push_str(&format!(" owner: {owner}"));
    if v.flags != VerbFlag::rxd() {
        header.push_str(&format!(" flags: \"{}\"", verb_perms_string(v.flags)));
    }
    header.push_str(&format!(
        " {} {}",
        to_literal(&v_str(&native.library.to_string())),
        to_literal(&v_str(&native.function.to_string())),
    ));
    write!(writer, "{header}")?;
    write_metadata_suffix(
        index_names,
        indent,
        header.len(),
        &v.metadata,
        options,
        writer,
    )?;
    writeln!(writer)?;
    Ok(())
}

fn write_property_definition<W: Write>(
    index_names: &HashMap<Obj, String>,
    indent: &str,
    pd: &ObjPropDef,
    options: ObjectDumpOptions,
    writer: &mut W,
) -> Result<(), std::io::Error> {
    let owner = canon_name(&pd.perms.owner(), index_names);
    let flags = prop_flags_string(pd.perms.flags());
    let name = propname(pd.name);

    let header = format!("{indent}property {name} (owner: {owner}, flags: \"{flags}\")");
    write!(writer, "{header}")?;
    write_metadata_suffix(
        index_names,
        indent,
        header.len(),
        &pd.metadata,
        options,
        writer,
    )?;
    if let Some(value) = &pd.value {
        let value = to_literal_objsub(value, index_names, 2);
        write!(writer, " = {value}")?;
    } else if pd.clear_value {
        write!(writer, " clear")?;
    }
    writeln!(writer, ";")?;
    Ok(())
}

fn write_property_override<W: Write>(
    index_names: &HashMap<Obj, String>,
    indent: &str,
    ps: &ObjPropOverride,
    options: ObjectDumpOptions,
    writer: &mut W,
) -> Result<(), std::io::Error> {
    let name = propname(ps.name);
    let mut header = format!("{indent}override {name}");
    if let Some(perms) = &ps.perms_update {
        let flags = prop_flags_string(perms.flags());
        let owner = canon_name(&perms.owner(), index_names);
        header.push_str(&format!(" (owner: {owner}, flags: \"{flags}\")"));
    }
    write!(writer, "{header}")?;
    write_metadata_suffix(
        index_names,
        indent,
        header.len(),
        &ps.metadata,
        options,
        writer,
    )?;
    if let Some(value) = &ps.value {
        let value = to_literal_objsub(value, index_names, 2);
        write!(writer, " = {value}")?;
    } else if ps.clear_value {
        write!(writer, " clear")?;
    }
    writeln!(writer, ";")?;
    Ok(())
}

fn write_metadata_suffix<W: Write>(
    index_names: &HashMap<Obj, String>,
    indent: &str,
    current_len: usize,
    metadata: &[(Symbol, Var)],
    options: ObjectDumpOptions,
    writer: &mut W,
) -> Result<(), std::io::Error> {
    let entries = metadata_entries(index_names, exported_metadata(metadata, options));
    if entries.is_empty() {
        return Ok(());
    }
    let inline = format!(" [ {} ]", entries.join(", "));
    if current_len + inline.len() <= 100 {
        write!(writer, "{inline}")?;
        return Ok(());
    }

    writeln!(writer, " [")?;
    for (idx, entry) in entries.iter().enumerate() {
        let comma = if idx + 1 == entries.len() { "" } else { "," };
        writeln!(writer, "{indent}  {entry}{comma}")?;
    }
    write!(writer, "{indent}]")?;
    Ok(())
}

fn write_object_metadata_suffix<W: Write>(
    index_names: &HashMap<Obj, String>,
    metadata: &[(Symbol, Var)],
    options: ObjectDumpOptions,
    writer: &mut W,
) -> Result<(), std::io::Error> {
    if metadata.is_empty() {
        return Ok(());
    }

    let mut ordered = exported_metadata(metadata, options)
        .enumerate()
        .collect::<Vec<_>>();
    if ordered.is_empty() {
        return Ok(());
    }
    ordered.sort_by_key(|(idx, (key, _))| (object_metadata_order_key(key), *idx));
    let entries = metadata_entries(
        index_names,
        ordered.into_iter().map(|(_, metadata)| metadata),
    );

    writeln!(writer, " [")?;
    for (idx, entry) in entries.iter().enumerate() {
        let comma = if idx + 1 == entries.len() { "" } else { "," };
        writeln!(writer, "  {entry}{comma}")?;
    }
    write!(writer, "]")?;
    Ok(())
}

fn exported_metadata(
    metadata: &[(Symbol, Var)],
    options: ObjectDumpOptions,
) -> impl Iterator<Item = &(Symbol, Var)> {
    // Which package an object belongs to is the directory it is written in, and the packages
    // of a world are written as package.moo files, so neither belongs in an object's header.
    let package = crate::package::package_key();
    let packages = crate::package::packages_key();
    let unpackaged = crate::package::unpackaged_directory_key();
    metadata.iter().filter(move |(key, value)| {
        (options.include_baselines || *key != Symbol::mk(crate::review::BASE_KEY))
            // An unusable package name is not represented by a directory. Keep it as metadata.
            && (*key != package || crate::dump::export_package_name(value).is_none())
            && *key != packages
            && *key != unpackaged
    })
}

fn metadata_entries<'a>(
    index_names: &HashMap<Obj, String>,
    metadata: impl Iterator<Item = &'a (Symbol, Var)>,
) -> Vec<String> {
    metadata
        .map(|(key, value)| {
            format!(
                "{} -> {}",
                metadata_key(key),
                to_literal_objsub(value, index_names, 2)
            )
        })
        .collect()
}

fn object_metadata_order_key(key: &Symbol) -> u8 {
    match key.as_arc_str().as_ref() {
        "import_export_id" => 0,
        "import_export_hierarchy" => 1,
        _ => 2,
    }
}

fn metadata_key(key: &Symbol) -> String {
    let text = key.as_arc_str();
    if is_bare_metadata_key(&text) {
        return text.to_string();
    }
    to_literal(&v_str(&text))
}

fn is_bare_metadata_key(text: &str) -> bool {
    let mut chars = text.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !(first == '_' || first.is_ascii_alphabetic()) {
        return false;
    }
    chars.all(|ch| ch == '_' || ch.is_ascii_alphanumeric())
}

#[cfg(test)]
mod tests {
    use super::*;
    use moor_common::util::BitEnum;
    use moor_compiler::{CompileOptions, compile};

    #[test]
    fn source_dump_filters_only_reserved_metadata() {
        let source = r#"
            object #1 [objdef_base -> 1, keep -> ["objdef_base" -> 2]]
                property p (owner: #1, flags: "rw") [objdef_base -> 3, keep -> 4] = 5;
                override inherited [objdef_base -> 6, keep -> 7] clear;
                method test owner: #1 [objdef_base -> 8]
                    return 1;
                endmethod
            endobject
        "#;
        let mut context = moor_compiler::ObjFileContext::new();
        let definitions =
            moor_compiler::compile_object_definitions(source, &Default::default(), &mut context)
                .unwrap();
        let object = &definitions[0];
        let baseline = Symbol::mk(crate::review::BASE_KEY);
        let full = crate::dump_object(&HashMap::new(), object).unwrap();
        let clean = crate::dump_object_with_options(
            &HashMap::new(),
            object,
            ObjectDumpOptions {
                include_baselines: false,
            },
        )
        .unwrap();
        let text = clean
            .iter()
            .map(|line| line.as_string().unwrap())
            .collect::<Vec<_>>()
            .join("\n");
        let mut context = moor_compiler::ObjFileContext::new();
        let parsed =
            moor_compiler::compile_object_definitions(&text, &Default::default(), &mut context)
                .unwrap();
        let clean = &parsed[0];
        for metadata in [
            &clean.metadata,
            &clean.property_definitions[0].metadata,
            &clean.property_overrides[0].metadata,
            &clean.verbs[0].metadata,
        ] {
            assert!(metadata.iter().all(|(key, _)| *key != baseline));
        }
        assert_eq!(clean.metadata, object.metadata[1..]);
        assert_eq!(
            clean.property_definitions[0].metadata,
            object.property_definitions[0].metadata[1..]
        );
        assert_eq!(
            clean.property_overrides[0].metadata,
            object.property_overrides[0].metadata[1..]
        );
        assert!(text.contains("method test owner: #1\n"));
        assert_eq!(crate::dump_object(&HashMap::new(), object).unwrap(), full);
    }

    #[test]
    fn native_verbs_dump_their_binding_and_read_back() {
        let source = r#"
            object #1
                native column owner: #1 "terrain" "column" [ note -> 1 ]
                native "fill" (this none any) owner: #1 flags: "rd" "terrain" "fill"
            endobject
        "#;
        let mut context = moor_compiler::ObjFileContext::new();
        let definitions =
            moor_compiler::compile_object_definitions(source, &Default::default(), &mut context)
                .unwrap();
        let text = crate::dump_object(&HashMap::new(), &definitions[0])
            .unwrap()
            .iter()
            .map(|line| line.as_string().unwrap().to_string())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            text.contains("native column owner: #1 \"terrain\" \"column\" ["),
            "{text}"
        );
        assert!(
            text.contains(
                "native fill (this none any) owner: #1 flags: \"rd\" \"terrain\" \"fill\""
            ),
            "{text}"
        );
        assert!(
            !text.contains("endmethod") && !text.contains("endverb"),
            "{text}"
        );
        let mut context = moor_compiler::ObjFileContext::new();
        let parsed =
            moor_compiler::compile_object_definitions(&text, &Default::default(), &mut context)
                .unwrap();
        for (read_back, original) in parsed[0].verbs.iter().zip(&definitions[0].verbs) {
            assert_eq!(read_back.program, original.program);
            assert_eq!(read_back.metadata, original.metadata);
        }
    }

    #[test]
    fn empty_verb_name_prevents_dump() {
        let object = ObjectDefinition {
            declared_attributes: None,
            oid: Obj::mk_id(1),
            name: "empty verb".to_string(),
            parent: NOTHING,
            owner: Obj::mk_id(1),
            location: NOTHING,
            flags: BitEnum::new(),
            metadata: Vec::new(),
            verbs: vec![ObjVerbDef {
                source: None,
                names: vec![Symbol::mk("")],
                argspec: VerbArgsSpec::this_none_this(),
                owner: Obj::mk_id(1),
                flags: BitEnum::new_with(VerbFlag::Read),
                program: ProgramType::MooR(
                    compile("return 1;", CompileOptions::default()).unwrap(),
                ),
                metadata: Vec::new(),
            }],
            property_definitions: Vec::new(),
            property_overrides: Vec::new(),
        };
        let mut output = Vec::new();
        let error = write_dump_object(
            &HashMap::new(),
            &HashMap::new(),
            &object,
            ObjectDumpOptions::default(),
            &mut output,
        )
        .unwrap_err();
        assert!(matches!(
            error,
            ObjectDumpError::EmptyVerbName {
                obj,
                verb_index: 1
            } if obj == Obj::mk_id(1)
        ));

        let tempdir = tempfile::tempdir().unwrap();
        let checkpoint_path = tempdir.path().join("checkpoint.in-progress");
        let error = crate::dump::dump_object_definitions(&[object], &checkpoint_path).unwrap_err();
        assert!(matches!(
            error,
            ObjectDumpError::EmptyVerbName { verb_index: 1, .. }
        ));
        assert!(!checkpoint_path.exists());
    }
}
