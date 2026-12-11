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

//! Backend-neutral key and value encoding shared by all storage backends.
//!
//! Each stored type uses an encoding strategy via [`EncodeFor`]:
//! - Zerocopy types (`Obj`, `PropertyKey`, `VerbKey`, `BitEnum<ObjFlag>`, `AnonymousObjectMetadata`)
//! - `ByteView` wrappers (`ObjSet`, `PropPerms`)
//! - FlatBuffers via `planus` (`Var`, `VerbDefs`, `PropDefs`, `ProgramType`)
//! - Direct UTF-8 (`StringHolder`) and case-folded UTF-8 suffix (`EntityMetadataKey`)

use crate::{
    AnonymousObjectMetadata, EntityMetadataKey, PropertyKey, StringHolder, VerbKey,
    provider::batch_writer::BatchEncoder,
    tx::{EncodeFor, Error, Timestamp},
};
use byteview::ByteView;
use moor_common::{
    model::{ObjFlag, ObjSet, PropDefs, PropPerms, VerbDefs},
    util::BitEnum,
};
use moor_schema::convert::{encode_db_var, var_from_db_flatbuffer_ref};
use moor_schema::convert_program::{decode_program_type_ref, encode_program_type_to_fb};
use moor_var::{Obj, Symbol, Var, program::ProgramType};
use planus::{ReadAsRoot, WriteAsOffset};

pub(crate) const TIMESTAMP_BYTES: usize = std::mem::size_of::<u64>();

pub(crate) fn frame_value(payload: &[u8], timestamp: Timestamp) -> ByteView {
    let mut framed = Vec::with_capacity(payload.len() + TIMESTAMP_BYTES);
    framed.extend_from_slice(payload);
    framed.extend_from_slice(&timestamp.0.to_le_bytes());
    ByteView::from(framed)
}

pub(crate) fn decode_stored_value<Codomain>(
    user_value: ByteView,
) -> Result<(Timestamp, Codomain), Error>
where
    ValueCodec: EncodeFor<Codomain, Stored = ByteView>,
{
    let (timestamp, payload) = split_stored_value(user_value)?;
    let codomain = ValueCodec.decode(payload)?;
    Ok((timestamp, codomain))
}

pub(crate) fn split_stored_value(stored: ByteView) -> Result<(Timestamp, ByteView), Error> {
    let Some(payload_len) = stored.len().checked_sub(TIMESTAMP_BYTES) else {
        return Err(Error::EncodingFailure);
    };
    let timestamp = Timestamp(u64::from_le_bytes(
        stored[payload_len..]
            .try_into()
            .map_err(|_| Error::EncodingFailure)?,
    ));
    let payload = stored.slice(..payload_len);
    Ok((timestamp, payload))
}

pub(crate) trait EncodeValue<T>: EncodeFor<T, Stored = ByteView> {
    fn encode_value(
        &self,
        value: &T,
        timestamp: Timestamp,
        encoder: &mut BatchEncoder,
    ) -> Result<ByteView, Error>;
}

fn encode_flatbuffer<T>(root: impl WriteAsOffset<T>) -> ByteView {
    let mut builder = planus::Builder::new();
    let bytes = builder.finish(root, None);
    ByteView::from(bytes)
}

fn frame_flatbuffer<T>(root: impl WriteAsOffset<T>, timestamp: Timestamp) -> ByteView {
    let mut builder = planus::Builder::new();
    let bytes = builder.finish(root, None);
    frame_value(bytes, timestamp)
}

/// Zero-sized codec providing key/value encoding and decoding shared across all storage backends.
#[derive(Clone, Copy)]
pub(crate) struct ValueCodec;

/// Encoding for zerocopy types (IntoBytes + FromBytes) - zero-copy serialization.
macro_rules! impl_zerocopy_encode {
    ($type:ty) => {
        impl EncodeFor<$type> for ValueCodec {
            type Stored = ByteView;

            fn encode(&self, value: &$type) -> Result<Self::Stored, Error> {
                use zerocopy::IntoBytes;
                Ok(ByteView::from(IntoBytes::as_bytes(value)))
            }

            fn decode(&self, stored: Self::Stored) -> Result<$type, Error> {
                use zerocopy::FromBytes;
                let bytes = stored.as_ref();
                if bytes.len() != std::mem::size_of::<$type>() {
                    return Err(Error::EncodingFailure);
                }

                // Handle potentially unaligned data safely
                let mut aligned_buffer = vec![0u8; std::mem::size_of::<$type>()];
                aligned_buffer.copy_from_slice(bytes);

                <$type>::read_from_bytes(&aligned_buffer).map_err(|_| Error::EncodingFailure)
            }
        }
    };
}

/// Encoding for types that wrap ByteView - zero-copy passthrough.
macro_rules! impl_byteview_wrapper_encode {
    ($type:ty) => {
        impl EncodeFor<$type> for ValueCodec {
            type Stored = ByteView;

            fn encode(&self, value: &$type) -> Result<Self::Stored, Error> {
                Ok(AsRef::<ByteView>::as_ref(value).clone())
            }

            fn decode(&self, stored: Self::Stored) -> Result<$type, Error> {
                Ok(<$type>::from(stored))
            }
        }
    };
}

impl_zerocopy_encode!(Obj);
impl_zerocopy_encode!(PropertyKey);
impl_zerocopy_encode!(VerbKey);
impl_zerocopy_encode!(AnonymousObjectMetadata);
impl_zerocopy_encode!(BitEnum<ObjFlag>);

impl_byteview_wrapper_encode!(ObjSet);
impl_byteview_wrapper_encode!(PropPerms);

// Keep the object prefix in the same byte order as other relations for snapshot export.
// Symbol IDs are process-local; the suffix stores their case-folded UTF-8 spelling.
impl EncodeFor<EntityMetadataKey> for ValueCodec {
    type Stored = ByteView;

    fn encode(&self, value: &EntityMetadataKey) -> Result<Self::Stored, Error> {
        use zerocopy::IntoBytes;

        let name = value.key().to_folded_case();
        let mut bytes = Vec::with_capacity(std::mem::size_of::<Obj>() + 17 + name.len());
        bytes.extend_from_slice(value.obj().as_bytes());
        let tag = if value.is_object() {
            0
        } else if value.is_property() {
            1
        } else if value.is_verb() {
            2
        } else {
            return Err(Error::EncodingFailure);
        };
        bytes.push(tag);
        bytes.extend_from_slice(value.uuid().unwrap_or_default().as_bytes());
        bytes.extend_from_slice(name.as_bytes());
        Ok(ByteView::from(bytes))
    }

    fn decode(&self, stored: Self::Stored) -> Result<EntityMetadataKey, Error> {
        use zerocopy::FromBytes;

        const OBJ_BYTES: usize = std::mem::size_of::<Obj>();
        const HEADER_BYTES: usize = OBJ_BYTES + 17;
        if stored.len() < HEADER_BYTES {
            return Err(Error::EncodingFailure);
        }
        let obj = Obj::read_from_bytes(&stored[..OBJ_BYTES]).map_err(|_| Error::EncodingFailure)?;
        let uuid = uuid::Uuid::from_slice(&stored[OBJ_BYTES + 1..HEADER_BYTES])
            .map_err(|_| Error::EncodingFailure)?;
        let name =
            std::str::from_utf8(&stored[HEADER_BYTES..]).map_err(|_| Error::EncodingFailure)?;
        match stored[OBJ_BYTES] {
            0 if uuid.is_nil() => Ok(EntityMetadataKey::object(obj, Symbol::mk(name))),
            1 => Ok(EntityMetadataKey::property(obj, uuid, Symbol::mk(name))),
            2 => Ok(EntityMetadataKey::verb(obj, uuid, Symbol::mk(name))),
            _ => Err(Error::EncodingFailure),
        }
    }
}

impl EncodeFor<Var> for ValueCodec {
    type Stored = ByteView;

    fn encode(&self, value: &Var) -> Result<Self::Stored, Error> {
        let mut builder = planus::Builder::new();
        let encoded = encode_db_var(&mut builder, value).map_err(|_| Error::EncodingFailure)?;
        Ok(ByteView::from(encoded))
    }

    fn decode(&self, stored: Self::Stored) -> Result<Var, Error> {
        let fb_ref =
            moor_schema::var::VarRef::read_as_root(&stored).map_err(|_| Error::EncodingFailure)?;
        var_from_db_flatbuffer_ref(fb_ref).map_err(|_| Error::EncodingFailure)
    }
}

impl EncodeFor<VerbDefs> for ValueCodec {
    type Stored = ByteView;

    fn encode(&self, value: &VerbDefs) -> Result<Self::Stored, Error> {
        let fb_verbdefs = moor_schema::convert::verbdefs_to_flatbuffer(value)
            .map_err(|_| Error::EncodingFailure)?;
        Ok(encode_flatbuffer(fb_verbdefs))
    }

    fn decode(&self, stored: Self::Stored) -> Result<VerbDefs, Error> {
        let fb_ref = moor_schema::common::VerbDefsRef::read_as_root(&stored)
            .map_err(|_| Error::EncodingFailure)?;
        fb_ref
            .verbs()
            .map_err(|_| Error::EncodingFailure)?
            .iter()
            .map(|verb| {
                let verb = verb.map_err(|_| Error::EncodingFailure)?;
                moor_schema::convert::verbdef_from_ref(verb).map_err(|_| Error::EncodingFailure)
            })
            .collect()
    }
}

impl EncodeFor<PropDefs> for ValueCodec {
    type Stored = ByteView;

    fn encode(&self, value: &PropDefs) -> Result<Self::Stored, Error> {
        let fb_propdefs = moor_schema::convert::propdefs_to_flatbuffer(value)
            .map_err(|_| Error::EncodingFailure)?;
        Ok(encode_flatbuffer(fb_propdefs))
    }

    fn decode(&self, stored: Self::Stored) -> Result<PropDefs, Error> {
        let fb_ref = moor_schema::common::PropDefsRef::read_as_root(&stored)
            .map_err(|_| Error::EncodingFailure)?;
        fb_ref
            .props()
            .map_err(|_| Error::EncodingFailure)?
            .iter()
            .map(|prop| {
                let prop = prop.map_err(|_| Error::EncodingFailure)?;
                moor_schema::convert::propdef_from_ref(prop).map_err(|_| Error::EncodingFailure)
            })
            .collect()
    }
}

impl EncodeFor<StringHolder> for ValueCodec {
    type Stored = ByteView;

    fn encode(&self, value: &StringHolder) -> Result<Self::Stored, Error> {
        Ok(ByteView::from(value.0.as_bytes()))
    }

    fn decode(&self, stored: Self::Stored) -> Result<StringHolder, Error> {
        let s = String::from_utf8(stored.to_vec()).map_err(|_| Error::EncodingFailure)?;
        Ok(StringHolder(s))
    }
}

impl EncodeFor<ProgramType> for ValueCodec {
    type Stored = ByteView;

    fn encode(&self, program: &ProgramType) -> Result<Self::Stored, Error> {
        let stored = encode_program_type_to_fb(program)
            .map_err(|e| Error::StorageFailure(format!("Failed to encode program: {e}")))?;
        Ok(encode_flatbuffer(stored))
    }

    fn decode(&self, stored: Self::Stored) -> Result<ProgramType, Error> {
        use moor_schema::program as fb;
        use moor_var::program::stored_program::StoredProgram;
        use planus::ReadAsRoot;

        let stored_program = StoredProgram::from(stored);
        let fb_program = fb::StoredProgramRef::read_as_root(stored_program.as_bytes())
            .map_err(|e| Error::StorageFailure(format!("Failed to read program: {e}")))?;
        decode_program_type_ref(fb_program)
            .map_err(|e| Error::StorageFailure(format!("Failed to decode program: {e}")))
    }
}

macro_rules! impl_encoded_value_from_bytes {
    ($type:ty) => {
        impl EncodeValue<$type> for ValueCodec {
            fn encode_value(
                &self,
                value: &$type,
                timestamp: Timestamp,
                _encoder: &mut BatchEncoder,
            ) -> Result<ByteView, Error> {
                use zerocopy::IntoBytes;
                Ok(frame_value(IntoBytes::as_bytes(value), timestamp))
            }
        }
    };
}

macro_rules! impl_encoded_value_from_byteview {
    ($type:ty) => {
        impl EncodeValue<$type> for ValueCodec {
            fn encode_value(
                &self,
                value: &$type,
                timestamp: Timestamp,
                _encoder: &mut BatchEncoder,
            ) -> Result<ByteView, Error> {
                Ok(frame_value(AsRef::<ByteView>::as_ref(value), timestamp))
            }
        }
    };
}

impl_encoded_value_from_bytes!(Obj);
impl_encoded_value_from_bytes!(BitEnum<ObjFlag>);
impl_encoded_value_from_bytes!(AnonymousObjectMetadata);
impl_encoded_value_from_byteview!(ObjSet);
impl_encoded_value_from_byteview!(PropPerms);

impl EncodeValue<StringHolder> for ValueCodec {
    fn encode_value(
        &self,
        value: &StringHolder,
        timestamp: Timestamp,
        _encoder: &mut BatchEncoder,
    ) -> Result<ByteView, Error> {
        Ok(frame_value(value.0.as_bytes(), timestamp))
    }
}

impl EncodeValue<Var> for ValueCodec {
    fn encode_value(
        &self,
        value: &Var,
        timestamp: Timestamp,
        encoder: &mut BatchEncoder,
    ) -> Result<ByteView, Error> {
        let encoded =
            encode_db_var(encoder.var_builder(), value).map_err(|_| Error::EncodingFailure)?;
        Ok(frame_value(encoded, timestamp))
    }
}

impl EncodeValue<VerbDefs> for ValueCodec {
    fn encode_value(
        &self,
        value: &VerbDefs,
        timestamp: Timestamp,
        _encoder: &mut BatchEncoder,
    ) -> Result<ByteView, Error> {
        let fb_verbdefs = moor_schema::convert::verbdefs_to_flatbuffer(value)
            .map_err(|_| Error::EncodingFailure)?;
        Ok(frame_flatbuffer(fb_verbdefs, timestamp))
    }
}

impl EncodeValue<PropDefs> for ValueCodec {
    fn encode_value(
        &self,
        value: &PropDefs,
        timestamp: Timestamp,
        _encoder: &mut BatchEncoder,
    ) -> Result<ByteView, Error> {
        let fb_propdefs = moor_schema::convert::propdefs_to_flatbuffer(value)
            .map_err(|_| Error::EncodingFailure)?;
        Ok(frame_flatbuffer(fb_propdefs, timestamp))
    }
}

impl EncodeValue<ProgramType> for ValueCodec {
    fn encode_value(
        &self,
        program: &ProgramType,
        timestamp: Timestamp,
        _encoder: &mut BatchEncoder,
    ) -> Result<ByteView, Error> {
        let stored = encode_program_type_to_fb(program)
            .map_err(|error| Error::StorageFailure(format!("Failed to encode program: {error}")))?;
        Ok(frame_flatbuffer(stored, timestamp))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(crate) fn metadata_keys(variant: bool) -> Vec<EntityMetadataKey> {
        let names = if variant {
            ["RCS_ID", "STRASSE", "ς"]
        } else {
            ["rcs_id", "Straße", "σ"]
        };
        let obj = Obj::mk_id(7);
        let uuid = uuid::Uuid::from_u128(42);
        names
            .into_iter()
            .flat_map(|name| {
                let name = Symbol::mk(name);
                [
                    EntityMetadataKey::object(obj, name),
                    EntityMetadataKey::property(obj, uuid, name),
                    EntityMetadataKey::verb(obj, uuid, name),
                ]
            })
            .collect()
    }

    #[test]
    fn metadata_key_encoding_matches_symbol_equality() {
        for (key, variant) in metadata_keys(false).into_iter().zip(metadata_keys(true)) {
            assert_eq!(key, variant);
            let encoded = ValueCodec.encode(&key).unwrap();
            assert_eq!(encoded, ValueCodec.encode(&variant).unwrap());
            let decoded: EntityMetadataKey = ValueCodec.decode(encoded).unwrap();
            assert_eq!(decoded, key);
        }
    }

    #[test]
    fn metadata_key_encoding_preserves_object_prefix_and_entity_identity() {
        use zerocopy::IntoBytes;

        for obj in [Obj::mk_id(-1), Obj::mk_id(42), Obj::mk_uuobjid_generated()] {
            let uuid = uuid::Uuid::new_v4();
            let name = Symbol::mk("rcs_id");
            let keys = [
                EntityMetadataKey::object(obj, name),
                EntityMetadataKey::property(obj, uuid, name),
                EntityMetadataKey::verb(obj, uuid, name),
            ];
            let mut encoded_keys = std::collections::HashSet::new();
            for key in keys {
                let encoded = ValueCodec.encode(&key).unwrap();
                assert!(encoded.starts_with(obj.as_bytes()));
                assert!(encoded.ends_with(b"rcs_id"));
                assert!(encoded_keys.insert(encoded.clone()));
                let decoded: EntityMetadataKey = ValueCodec.decode(encoded).unwrap();
                assert_eq!(decoded, key);
            }
        }
    }

    #[test]
    fn metadata_key_decoder_rejects_malformed_keys() {
        let key = EntityMetadataKey::object(Obj::mk_id(7), Symbol::mk("rcs_id"));
        let encoded = ValueCodec.encode(&key).unwrap();
        let decode = |bytes: Vec<u8>| {
            <ValueCodec as EncodeFor<EntityMetadataKey>>::decode(&ValueCodec, bytes.into())
        };
        for len in 0..std::mem::size_of::<Obj>() + 17 {
            assert!(decode(encoded[..len].to_vec()).is_err());
        }
        let mut invalid_tag = encoded.to_vec();
        invalid_tag[std::mem::size_of::<Obj>()] = 3;
        assert!(decode(invalid_tag).is_err());
        let mut object_with_uuid = encoded.to_vec();
        object_with_uuid[std::mem::size_of::<Obj>() + 1] = 1;
        assert!(decode(object_with_uuid).is_err());
        let mut invalid_utf8 = encoded.to_vec();
        *invalid_utf8.last_mut().unwrap() = 0xff;
        assert!(decode(invalid_utf8).is_err());
    }

    #[test]
    fn native_programs_survive_storage() {
        let native = ProgramType::Native(moor_var::program::NativeProgram {
            library: Symbol::mk("terrain"),
            function: Symbol::mk("column"),
        });
        let encoded = ValueCodec.encode(&native).unwrap();
        let decoded: ProgramType = ValueCodec.decode(encoded).unwrap();
        assert_eq!(decoded, native);
    }
}
