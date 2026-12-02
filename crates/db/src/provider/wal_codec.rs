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

//! Store-neutral, versioned binary encoding for WAL commit records.
//!
//! ## Payload layout (`WAL_PAYLOAD_VERSION = 1`, little-endian)
//! ```text
//! payload_version: u8 = 1
//! timestamp:       u64
//! seq_count:       u8
//!   [slot: u8, value: i64] * seq_count
//! op_count:        u32
//!   for each op:
//!     relation_id: u8   (explicit stable discriminant 1..=13)
//!     op_kind:     u8   (0 = Put, 1 = Delete, 2 = AppendListSuffix)
//!     key_len:     u32
//!     val_len:     u32  (0 for Delete)
//!     key_bytes:   [u8; key_len]
//!     val_bytes:   [u8; val_len]
//! ```
//!
//! Values are stored without a trailing timestamp suffix because the commit's `timestamp`
//! applies to every operation in the record. For `AppendListSuffix`, `val_bytes` holds the
//! `FjallCodec`-encoded `Var` of the appended `List` suffix only.

use byteview::ByteView;

use crate::{DatabaseRelation, tx::Timestamp};

pub const WAL_PAYLOAD_VERSION: u8 = 1;

pub const OP_KIND_PUT: u8 = 0;
pub const OP_KIND_DELETE: u8 = 1;
pub const OP_KIND_APPEND_LIST_SUFFIX: u8 = 2;

/// Key-only identifier tracked in `ApplyState::dirty_log` between lazy backing-store applies.
#[derive(Clone, Debug, Eq, PartialEq, Hash)]
pub(crate) struct ChangedKey {
    pub relation: DatabaseRelation,
    pub key: ByteView,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum WalOpKind {
    Put,
    Delete,
    AppendListSuffix,
}

/// One encoded mutation ready to serialize into a WAL commit record.
pub(crate) struct WalEncodedOp {
    pub relation: DatabaseRelation,
    pub kind: WalOpKind,
    pub key: ByteView,
    pub value: ByteView,
}

/// Decoded WAL commit record produced during recovery replay.
#[derive(Debug, Eq, PartialEq)]
pub(crate) struct DecodedWalCommit {
    pub timestamp: Timestamp,
    pub sequences: Vec<(u8, i64)>,
    pub ops: Vec<DecodedWalOp>,
}

#[derive(Debug, Eq, PartialEq)]
pub(crate) struct DecodedWalOp {
    pub relation: DatabaseRelation,
    pub kind: WalOpKind,
    pub key: ByteView,
    pub value: ByteView,
}

/// Explicit stable `u8` discriminant for each [`DatabaseRelation`].
pub const fn relation_to_u8(relation: DatabaseRelation) -> u8 {
    match relation {
        DatabaseRelation::ObjectLocation => 1,
        DatabaseRelation::ObjectParent => 2,
        DatabaseRelation::ObjectFlags => 3,
        DatabaseRelation::ObjectOwner => 4,
        DatabaseRelation::ObjectName => 5,
        DatabaseRelation::ObjectVerbdefs => 6,
        DatabaseRelation::ObjectVerbs => 7,
        DatabaseRelation::ObjectPropdefs => 8,
        DatabaseRelation::ObjectPropvalues => 9,
        DatabaseRelation::ObjectPropflags => 10,
        DatabaseRelation::EntityMetadata => 11,
        DatabaseRelation::ObjectLastMove => 12,
        DatabaseRelation::AnonymousObjectMetadata => 13,
    }
}

pub fn u8_to_relation(tag: u8) -> Result<DatabaseRelation, String> {
    match tag {
        1 => Ok(DatabaseRelation::ObjectLocation),
        2 => Ok(DatabaseRelation::ObjectParent),
        3 => Ok(DatabaseRelation::ObjectFlags),
        4 => Ok(DatabaseRelation::ObjectOwner),
        5 => Ok(DatabaseRelation::ObjectName),
        6 => Ok(DatabaseRelation::ObjectVerbdefs),
        7 => Ok(DatabaseRelation::ObjectVerbs),
        8 => Ok(DatabaseRelation::ObjectPropdefs),
        9 => Ok(DatabaseRelation::ObjectPropvalues),
        10 => Ok(DatabaseRelation::ObjectPropflags),
        11 => Ok(DatabaseRelation::EntityMetadata),
        12 => Ok(DatabaseRelation::ObjectLastMove),
        13 => Ok(DatabaseRelation::AnonymousObjectMetadata),
        other => Err(format!("unknown WAL relation discriminant {other}")),
    }
}

/// Encode one commit into a store-neutral WAL payload and extract its key-only `ChangedKey` list.
pub(crate) fn encode_wal_commit(
    timestamp: Timestamp,
    sequences: &[(u8, i64)],
    ops: &[WalEncodedOp],
) -> Result<(Vec<u8>, Vec<ChangedKey>), String> {
    let seq_count = u8::try_from(sequences.len())
        .map_err(|_| format!("too many sequence updates: {}", sequences.len()))?;
    let op_count =
        u32::try_from(ops.len()).map_err(|_| format!("too many ops in commit: {}", ops.len()))?;

    let mut total_bytes = 1 + 8 + 1 + sequences.len() * 9 + 4;
    for op in ops {
        total_bytes = total_bytes
            .checked_add(1 + 1 + 4 + 4 + op.key.len() + op.value.len())
            .ok_or_else(|| "WAL commit payload size overflow".to_string())?;
    }

    let mut buf = Vec::with_capacity(total_bytes);
    let mut changed_keys = Vec::with_capacity(ops.len());

    buf.push(WAL_PAYLOAD_VERSION);
    buf.extend_from_slice(&timestamp.0.to_le_bytes());
    buf.push(seq_count);
    for &(slot, value) in sequences {
        buf.push(slot);
        buf.extend_from_slice(&value.to_le_bytes());
    }
    buf.extend_from_slice(&op_count.to_le_bytes());

    for op in ops {
        let key_len = u32::try_from(op.key.len())
            .map_err(|_| format!("WAL key length {} exceeds u32::MAX", op.key.len()))?;
        let val_len = u32::try_from(op.value.len())
            .map_err(|_| format!("WAL value length {} exceeds u32::MAX", op.value.len()))?;
        let kind_byte = match op.kind {
            WalOpKind::Put => OP_KIND_PUT,
            WalOpKind::Delete => OP_KIND_DELETE,
            WalOpKind::AppendListSuffix => OP_KIND_APPEND_LIST_SUFFIX,
        };
        buf.push(relation_to_u8(op.relation));
        buf.push(kind_byte);
        buf.extend_from_slice(&key_len.to_le_bytes());
        buf.extend_from_slice(&val_len.to_le_bytes());
        buf.extend_from_slice(op.key.as_ref());
        buf.extend_from_slice(op.value.as_ref());

        changed_keys.push(ChangedKey {
            relation: op.relation,
            key: op.key.clone(),
        });
    }

    Ok((buf, changed_keys))
}

/// Decode one WAL commit payload produced by [`encode_wal_commit`].
pub(crate) fn decode_wal_commit(mut bytes: &[u8]) -> Result<DecodedWalCommit, String> {
    let version = read_u8(&mut bytes, "payload_version")?;
    if version != WAL_PAYLOAD_VERSION {
        return Err(format!(
            "unsupported WAL payload version {version} (expected {WAL_PAYLOAD_VERSION})"
        ));
    }

    let timestamp = Timestamp(read_u64(&mut bytes, "timestamp")?);
    let seq_count = read_u8(&mut bytes, "seq_count")? as usize;
    let mut sequences = Vec::with_capacity(seq_count);
    for _ in 0..seq_count {
        let slot = read_u8(&mut bytes, "seq_slot")?;
        let val = read_i64(&mut bytes, "seq_val")?;
        sequences.push((slot, val));
    }

    let op_count = read_u32(&mut bytes, "op_count")? as usize;
    let mut ops = Vec::with_capacity(op_count.min(1024));
    for _ in 0..op_count {
        let rel_tag = read_u8(&mut bytes, "relation_id")?;
        let relation = u8_to_relation(rel_tag)?;
        let kind_byte = read_u8(&mut bytes, "op_kind")?;
        let kind = match kind_byte {
            OP_KIND_PUT => WalOpKind::Put,
            OP_KIND_DELETE => WalOpKind::Delete,
            OP_KIND_APPEND_LIST_SUFFIX => WalOpKind::AppendListSuffix,
            other => return Err(format!("unknown WAL op_kind {other}")),
        };
        let key_len = read_u32(&mut bytes, "key_len")? as usize;
        let val_len = read_u32(&mut bytes, "val_len")? as usize;
        if kind == WalOpKind::Delete && val_len != 0 {
            return Err(format!("WAL Delete op has non-zero val_len {val_len}"));
        }
        let key = ByteView::from(read_slice(&mut bytes, key_len, "key_bytes")?);
        let value = ByteView::from(read_slice(&mut bytes, val_len, "val_bytes")?);
        ops.push(DecodedWalOp {
            relation,
            kind,
            key,
            value,
        });
    }

    if !bytes.is_empty() {
        return Err(format!(
            "trailing {} unconsumed bytes in WAL commit payload",
            bytes.len()
        ));
    }

    Ok(DecodedWalCommit {
        timestamp,
        sequences,
        ops,
    })
}

fn read_slice<'a>(bytes: &mut &'a [u8], len: usize, field: &str) -> Result<&'a [u8], String> {
    if bytes.len() < len {
        return Err(format!(
            "truncated WAL payload reading {field}: need {len}, have {}",
            bytes.len()
        ));
    }
    let (head, tail) = bytes.split_at(len);
    *bytes = tail;
    Ok(head)
}

fn read_u8(bytes: &mut &[u8], field: &str) -> Result<u8, String> {
    Ok(read_slice(bytes, 1, field)?[0])
}

fn read_u32(bytes: &mut &[u8], field: &str) -> Result<u32, String> {
    let s = read_slice(bytes, 4, field)?;
    Ok(u32::from_le_bytes(s.try_into().unwrap()))
}

fn read_u64(bytes: &mut &[u8], field: &str) -> Result<u64, String> {
    let s = read_slice(bytes, 8, field)?;
    Ok(u64::from_le_bytes(s.try_into().unwrap()))
}

fn read_i64(bytes: &mut &[u8], field: &str) -> Result<i64, String> {
    let s = read_slice(bytes, 8, field)?;
    Ok(i64::from_le_bytes(s.try_into().unwrap()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wal_commit_round_trips_all_op_kinds() {
        let ops = vec![
            WalEncodedOp {
                relation: DatabaseRelation::ObjectName,
                kind: WalOpKind::Put,
                key: ByteView::from(&b"obj1"[..]),
                value: ByteView::from(&b"wizard"[..]),
            },
            WalEncodedOp {
                relation: DatabaseRelation::ObjectPropvalues,
                kind: WalOpKind::AppendListSuffix,
                key: ByteView::from(&b"prop1"[..]),
                value: ByteView::from(&b"suffix_payload"[..]),
            },
            WalEncodedOp {
                relation: DatabaseRelation::ObjectPropflags,
                kind: WalOpKind::Delete,
                key: ByteView::from(&b"prop2"[..]),
                value: ByteView::new(b""),
            },
        ];

        let (payload, changed) =
            encode_wal_commit(Timestamp(999), &[(0, 42), (3, 7)], &ops).unwrap();
        assert_eq!(changed.len(), 3);
        let decoded = decode_wal_commit(&payload).unwrap();
        assert_eq!(decoded.timestamp, Timestamp(999));
        assert_eq!(decoded.sequences, vec![(0, 42), (3, 7)]);
        assert_eq!(decoded.ops.len(), 3);
        assert_eq!(decoded.ops[0].relation, DatabaseRelation::ObjectName);
        assert_eq!(decoded.ops[0].kind, WalOpKind::Put);
        assert_eq!(decoded.ops[1].kind, WalOpKind::AppendListSuffix);
        assert_eq!(decoded.ops[2].kind, WalOpKind::Delete);
    }
}
