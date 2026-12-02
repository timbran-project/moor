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

//! On-disk binary framing for `SegmentStore` segment files and dual-copy manifests.

use std::path::Path;

use semver::Version;

use crate::{DatabaseRelation, engine::moor_db::SEQUENCE_COUNT};

pub const SEGMENT_MAGIC: [u8; 8] = *b"MOORSEG\0";
pub const SEGMENT_FORMAT_VERSION: u16 = 1;
pub const SEGMENT_HEADER_LEN: usize = 64;

pub const RECORD_MAGIC: [u8; 4] = *b"MSDR";
pub const RECORD_HEADER_LEN: usize = 28;

pub const FOOTER_MAGIC: [u8; 4] = *b"MSEG";
pub const SEGMENT_FOOTER_LEN: usize = 48;

pub const MANIFEST_MAGIC: [u8; 8] = *b"MOORMNF\0";
pub const MANIFEST_FORMAT_VERSION: u16 = 1;
pub const MANIFEST_0_NAME: &str = "MANIFEST.0";
pub const MANIFEST_1_NAME: &str = "MANIFEST.1";

pub const NUM_RELATIONS: usize = 13;

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
#[repr(u8)]
pub enum SegmentTier {
    Small = 0,
    Large = 1,
}

impl SegmentTier {
    pub fn from_u8(v: u8) -> Result<Self, String> {
        match v {
            0 => Ok(Self::Small),
            1 => Ok(Self::Large),
            other => Err(format!("unknown segment tier {other}")),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum RecordKind {
    Put = 0,
    Delete = 1,
}

impl RecordKind {
    pub fn from_u8(v: u8) -> Result<Self, String> {
        match v {
            0 => Ok(Self::Put),
            1 => Ok(Self::Delete),
            other => Err(format!("unknown segment record kind {other}")),
        }
    }
}

/// Stable explicit mapping from `DatabaseRelation` to on-disk `u8` tag.
pub const fn relation_to_u8(rel: DatabaseRelation) -> u8 {
    match rel {
        DatabaseRelation::ObjectLocation => 0,
        DatabaseRelation::ObjectParent => 1,
        DatabaseRelation::ObjectFlags => 2,
        DatabaseRelation::ObjectOwner => 3,
        DatabaseRelation::ObjectName => 4,
        DatabaseRelation::ObjectVerbdefs => 5,
        DatabaseRelation::ObjectVerbs => 6,
        DatabaseRelation::ObjectPropdefs => 7,
        DatabaseRelation::ObjectPropvalues => 8,
        DatabaseRelation::ObjectPropflags => 9,
        DatabaseRelation::EntityMetadata => 10,
        DatabaseRelation::ObjectLastMove => 11,
        DatabaseRelation::AnonymousObjectMetadata => 12,
    }
}

pub fn u8_to_relation(tag: u8) -> Result<DatabaseRelation, String> {
    match tag {
        0 => Ok(DatabaseRelation::ObjectLocation),
        1 => Ok(DatabaseRelation::ObjectParent),
        2 => Ok(DatabaseRelation::ObjectFlags),
        3 => Ok(DatabaseRelation::ObjectOwner),
        4 => Ok(DatabaseRelation::ObjectName),
        5 => Ok(DatabaseRelation::ObjectVerbdefs),
        6 => Ok(DatabaseRelation::ObjectVerbs),
        7 => Ok(DatabaseRelation::ObjectPropdefs),
        8 => Ok(DatabaseRelation::ObjectPropvalues),
        9 => Ok(DatabaseRelation::ObjectPropflags),
        10 => Ok(DatabaseRelation::EntityMetadata),
        11 => Ok(DatabaseRelation::ObjectLastMove),
        12 => Ok(DatabaseRelation::AnonymousObjectMetadata),
        other => Err(format!("unknown segment relation tag {other}")),
    }
}

pub fn segment_file_name(seg_id: u64) -> String {
    format!("seg-{seg_id:020}.dat")
}

pub fn segment_tmp_file_name(seg_id: u64) -> String {
    format!("seg-{seg_id:020}.tmp")
}

pub fn parse_segment_file_id(path: &Path) -> Option<u64> {
    let name = path.file_name()?.to_str()?;
    let rest = name.strip_prefix("seg-")?.strip_suffix(".dat")?;
    if rest.len() != 20 {
        return None;
    }
    rest.parse::<u64>().ok()
}

pub fn is_tmp_file(path: &Path) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.ends_with(".tmp"))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SegmentHeader {
    pub format_version: u16,
    pub flags: u16,
    pub tier: SegmentTier,
    pub log_id: [u8; 16],
    pub seg_id: u64,
    pub applied_version: u64,
}

impl SegmentHeader {
    pub fn new(tier: SegmentTier, log_id: [u8; 16], seg_id: u64, applied_version: u64) -> Self {
        Self {
            format_version: SEGMENT_FORMAT_VERSION,
            flags: 0,
            tier,
            log_id,
            seg_id,
            applied_version,
        }
    }

    pub fn encode(&self) -> [u8; SEGMENT_HEADER_LEN] {
        let mut buf = [0u8; SEGMENT_HEADER_LEN];
        buf[0..8].copy_from_slice(&SEGMENT_MAGIC);
        buf[8..10].copy_from_slice(&self.format_version.to_le_bytes());
        buf[10..12].copy_from_slice(&self.flags.to_le_bytes());
        buf[12] = self.tier as u8;
        // [13..16] reserved = 0
        buf[16..32].copy_from_slice(&self.log_id);
        buf[32..40].copy_from_slice(&self.seg_id.to_le_bytes());
        buf[40..48].copy_from_slice(&self.applied_version.to_le_bytes());
        // [48..60] reserved2 = 0
        let crc = crc32fast::hash(&buf[0..60]);
        buf[60..64].copy_from_slice(&crc.to_le_bytes());
        buf
    }

    pub fn decode(buf: &[u8; SEGMENT_HEADER_LEN]) -> Result<Self, String> {
        if buf[0..8] != SEGMENT_MAGIC {
            return Err("invalid segment header magic".to_string());
        }
        let expected_crc = crc32fast::hash(&buf[0..60]);
        let stored_crc = u32::from_le_bytes(buf[60..64].try_into().unwrap());
        if expected_crc != stored_crc {
            return Err(format!(
                "segment header CRC mismatch (expected {expected_crc:#x}, got {stored_crc:#x})"
            ));
        }
        let format_version = u16::from_le_bytes(buf[8..10].try_into().unwrap());
        if format_version != SEGMENT_FORMAT_VERSION {
            return Err(format!(
                "unsupported segment format version {format_version} (expected {SEGMENT_FORMAT_VERSION})"
            ));
        }
        let flags = u16::from_le_bytes(buf[10..12].try_into().unwrap());
        if flags != 0 {
            return Err(format!("unsupported segment header flags {flags:#x}"));
        }
        let tier = SegmentTier::from_u8(buf[12])?;
        let mut log_id = [0u8; 16];
        log_id.copy_from_slice(&buf[16..32]);
        let seg_id = u64::from_le_bytes(buf[32..40].try_into().unwrap());
        let applied_version = u64::from_le_bytes(buf[40..48].try_into().unwrap());
        Ok(Self {
            format_version,
            flags,
            tier,
            log_id,
            seg_id,
            applied_version,
        })
    }
}

/// Encode a `DataRecord` header + key + value into `out` and return total bytes written.
pub fn encode_record_into(
    out: &mut Vec<u8>,
    relation: DatabaseRelation,
    kind: RecordKind,
    origin_id: u64,
    key: &[u8],
    value: &[u8],
) -> Result<u32, String> {
    let key_len =
        u32::try_from(key.len()).map_err(|_| "segment key exceeds u32::MAX".to_string())?;
    let val_len =
        u32::try_from(value.len()).map_err(|_| "segment value exceeds u32::MAX".to_string())?;
    let total = (RECORD_HEADER_LEN as u64)
        .checked_add(key_len as u64)
        .and_then(|n| n.checked_add(val_len as u64))
        .and_then(|n| u32::try_from(n).ok())
        .ok_or_else(|| "segment record total length exceeds u32::MAX".to_string())?;

    let mut hdr = [0u8; RECORD_HEADER_LEN];
    hdr[0..4].copy_from_slice(&RECORD_MAGIC);
    hdr[4] = relation_to_u8(relation);
    hdr[5] = kind as u8;
    // [6..8] reserved = 0
    hdr[8..12].copy_from_slice(&key_len.to_le_bytes());
    hdr[12..16].copy_from_slice(&val_len.to_le_bytes());
    hdr[16..24].copy_from_slice(&origin_id.to_le_bytes());

    let mut hasher = crc32fast::Hasher::new();
    hasher.update(&hdr[0..24]);
    hasher.update(key);
    hasher.update(value);
    let crc = hasher.finalize();
    hdr[24..28].copy_from_slice(&crc.to_le_bytes());

    out.reserve(total as usize);
    out.extend_from_slice(&hdr);
    out.extend_from_slice(key);
    out.extend_from_slice(value);
    Ok(total)
}

#[derive(Clone, Copy, Debug)]
pub struct DecodedRecord<'a> {
    pub relation: DatabaseRelation,
    pub kind: RecordKind,
    #[allow(dead_code)]
    pub origin_id: u64,
    pub key: &'a [u8],
    pub value: &'a [u8],
}

/// Decode and CRC-verify one `DataRecord` from `buf` (which must hold the exact record bytes).
pub fn decode_record(buf: &[u8]) -> Result<DecodedRecord<'_>, String> {
    if buf.len() < RECORD_HEADER_LEN {
        return Err(format!("truncated segment record ({} bytes)", buf.len()));
    }
    if buf[0..4] != RECORD_MAGIC {
        return Err("invalid segment record magic".to_string());
    }
    let relation = u8_to_relation(buf[4])?;
    let kind = RecordKind::from_u8(buf[5])?;
    let key_len = u32::from_le_bytes(buf[8..12].try_into().unwrap()) as usize;
    let val_len = u32::from_le_bytes(buf[12..16].try_into().unwrap()) as usize;
    let origin_id = u64::from_le_bytes(buf[16..24].try_into().unwrap());
    let stored_crc = u32::from_le_bytes(buf[24..28].try_into().unwrap());

    let expected_len = RECORD_HEADER_LEN
        .checked_add(key_len)
        .and_then(|n| n.checked_add(val_len))
        .ok_or_else(|| "segment record length overflow".to_string())?;
    if buf.len() != expected_len {
        return Err(format!(
            "segment record length mismatch: expected {expected_len}, got {}",
            buf.len()
        ));
    }

    let key = &buf[RECORD_HEADER_LEN..RECORD_HEADER_LEN + key_len];
    let value = &buf[RECORD_HEADER_LEN + key_len..expected_len];

    let mut hasher = crc32fast::Hasher::new();
    hasher.update(&buf[0..24]);
    hasher.update(key);
    hasher.update(value);
    let expected_crc = hasher.finalize();
    if expected_crc != stored_crc {
        return Err(format!(
            "segment record CRC mismatch (expected {expected_crc:#x}, got {stored_crc:#x})"
        ));
    }

    Ok(DecodedRecord {
        relation,
        kind,
        origin_id,
        key,
        value,
    })
}

/// One entry in a segment's embedded `IndexBlock` trailer.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct IndexEntry {
    pub relation: DatabaseRelation,
    pub kind: RecordKind,
    pub origin_id: u64,
    pub record_offset: u64,
    pub record_bytes: u32,
    pub val_len: u32,
    pub key: Box<[u8]>,
}

const INDEX_ENTRY_FIXED_LEN: usize = 1 + 1 + 8 + 4 + 4 + 8; // 26 bytes

pub fn encode_index_entry_into(
    out: &mut Vec<u8>,
    relation: DatabaseRelation,
    kind: RecordKind,
    origin_id: u64,
    key: &[u8],
    val_len: u32,
    record_offset: u64,
) {
    let key_len = key.len() as u32;
    out.reserve(INDEX_ENTRY_FIXED_LEN + key.len());
    out.push(relation_to_u8(relation));
    out.push(kind as u8);
    out.extend_from_slice(&origin_id.to_le_bytes());
    out.extend_from_slice(&key_len.to_le_bytes());
    out.extend_from_slice(&val_len.to_le_bytes());
    out.extend_from_slice(&record_offset.to_le_bytes());
    out.extend_from_slice(key);
}

pub fn decode_index_block(buf: &[u8], expected_count: u64) -> Result<Vec<IndexEntry>, String> {
    let mut entries = Vec::with_capacity(expected_count.min(1_000_000) as usize);
    let mut pos = 0usize;
    while pos < buf.len() {
        if pos + INDEX_ENTRY_FIXED_LEN > buf.len() {
            return Err(format!(
                "truncated index block entry at offset {pos} (len {})",
                buf.len()
            ));
        }
        let relation = u8_to_relation(buf[pos])?;
        let kind = RecordKind::from_u8(buf[pos + 1])?;
        let origin_id = u64::from_le_bytes(buf[pos + 2..pos + 10].try_into().unwrap());
        let key_len = u32::from_le_bytes(buf[pos + 10..pos + 14].try_into().unwrap()) as usize;
        let val_len = u32::from_le_bytes(buf[pos + 14..pos + 18].try_into().unwrap());
        let record_offset = u64::from_le_bytes(buf[pos + 18..pos + 26].try_into().unwrap());
        pos += INDEX_ENTRY_FIXED_LEN;

        if pos + key_len > buf.len() {
            return Err(format!(
                "truncated index block key at offset {pos} (need {key_len}, remaining {})",
                buf.len() - pos
            ));
        }
        let key = buf[pos..pos + key_len].to_vec().into_boxed_slice();
        pos += key_len;

        let record_bytes = (RECORD_HEADER_LEN as u64)
            .checked_add(key_len as u64)
            .and_then(|n| n.checked_add(val_len as u64))
            .and_then(|n| u32::try_from(n).ok())
            .ok_or_else(|| "index entry record_bytes overflow".to_string())?;

        entries.push(IndexEntry {
            relation,
            kind,
            origin_id,
            record_offset,
            record_bytes,
            val_len,
            key,
        });
    }
    if entries.len() as u64 != expected_count {
        return Err(format!(
            "index block record count mismatch: expected {expected_count}, decoded {}",
            entries.len()
        ));
    }
    Ok(entries)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SegmentFooter {
    pub index_offset: u64,
    pub index_len: u64,
    pub record_count: u64,
    pub index_crc32: u32,
    pub total_file_bytes: u64,
}

impl SegmentFooter {
    pub fn encode(&self) -> [u8; SEGMENT_FOOTER_LEN] {
        let mut buf = [0u8; SEGMENT_FOOTER_LEN];
        buf[0..8].copy_from_slice(&self.index_offset.to_le_bytes());
        buf[8..16].copy_from_slice(&self.index_len.to_le_bytes());
        buf[16..24].copy_from_slice(&self.record_count.to_le_bytes());
        buf[24..28].copy_from_slice(&self.index_crc32.to_le_bytes());
        // [28..32] reserved = 0
        buf[32..40].copy_from_slice(&self.total_file_bytes.to_le_bytes());
        let crc = crc32fast::hash(&buf[0..40]);
        buf[40..44].copy_from_slice(&crc.to_le_bytes());
        buf[44..48].copy_from_slice(&FOOTER_MAGIC);
        buf
    }

    pub fn decode(buf: &[u8; SEGMENT_FOOTER_LEN]) -> Result<Self, String> {
        if buf[44..48] != FOOTER_MAGIC {
            return Err("invalid segment footer magic".to_string());
        }
        let expected_crc = crc32fast::hash(&buf[0..40]);
        let stored_crc = u32::from_le_bytes(buf[40..44].try_into().unwrap());
        if expected_crc != stored_crc {
            return Err(format!(
                "segment footer CRC mismatch (expected {expected_crc:#x}, got {stored_crc:#x})"
            ));
        }
        Ok(Self {
            index_offset: u64::from_le_bytes(buf[0..8].try_into().unwrap()),
            index_len: u64::from_le_bytes(buf[8..16].try_into().unwrap()),
            record_count: u64::from_le_bytes(buf[16..24].try_into().unwrap()),
            index_crc32: u32::from_le_bytes(buf[24..28].try_into().unwrap()),
            total_file_bytes: u64::from_le_bytes(buf[32..40].try_into().unwrap()),
        })
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ManifestSegment {
    pub seg_id: u64,
    pub tier: SegmentTier,
    pub size_bytes: u64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Manifest {
    pub generation: u64,
    pub log_id: [u8; 16],
    pub format_version: Version,
    pub applied_version: u64,
    pub sequences: [i64; SEQUENCE_COUNT],
    pub next_seg_id: u64,
    pub segments: Vec<ManifestSegment>,
}

impl Manifest {
    pub fn encode(&self) -> Result<Vec<u8>, String> {
        let ver_str = self.format_version.to_string();
        let ver_len = u16::try_from(ver_str.len())
            .map_err(|_| "format_version string too long".to_string())?;
        let seg_count = u32::try_from(self.segments.len())
            .map_err(|_| "manifest segment count exceeds u32::MAX".to_string())?;

        let mut buf = Vec::with_capacity(128 + self.segments.len() * 17);
        buf.extend_from_slice(&MANIFEST_MAGIC);
        buf.extend_from_slice(&MANIFEST_FORMAT_VERSION.to_le_bytes());
        buf.extend_from_slice(&0u16.to_le_bytes()); // flags
        buf.extend_from_slice(&self.generation.to_le_bytes());
        buf.extend_from_slice(&self.log_id);
        buf.extend_from_slice(&ver_len.to_le_bytes());
        buf.extend_from_slice(ver_str.as_bytes());
        buf.extend_from_slice(&self.applied_version.to_le_bytes());
        for &seq in &self.sequences {
            buf.extend_from_slice(&seq.to_le_bytes());
        }
        buf.extend_from_slice(&self.next_seg_id.to_le_bytes());
        buf.extend_from_slice(&seg_count.to_le_bytes());
        for seg in &self.segments {
            buf.extend_from_slice(&seg.seg_id.to_le_bytes());
            buf.push(seg.tier as u8);
            buf.extend_from_slice(&seg.size_bytes.to_le_bytes());
        }
        let crc = crc32fast::hash(&buf);
        buf.extend_from_slice(&crc.to_le_bytes());
        Ok(buf)
    }

    pub fn decode(buf: &[u8]) -> Result<Self, String> {
        if buf.len() < 40 {
            return Err(format!("truncated manifest ({} bytes)", buf.len()));
        }
        if buf[0..8] != MANIFEST_MAGIC {
            return Err("invalid manifest magic".to_string());
        }
        let payload_len = buf.len() - 4;
        let expected_crc = crc32fast::hash(&buf[..payload_len]);
        let stored_crc = u32::from_le_bytes(buf[payload_len..].try_into().unwrap());
        if expected_crc != stored_crc {
            return Err(format!(
                "manifest CRC mismatch (expected {expected_crc:#x}, got {stored_crc:#x})"
            ));
        }

        let mut pos = 8usize;
        let read_exact = |pos: &mut usize, n: usize| -> Result<&[u8], String> {
            if *pos + n > payload_len {
                return Err("truncated manifest payload".to_string());
            }
            let slice = &buf[*pos..*pos + n];
            *pos += n;
            Ok(slice)
        };

        let format_ver = u16::from_le_bytes(read_exact(&mut pos, 2)?.try_into().unwrap());
        if format_ver != MANIFEST_FORMAT_VERSION {
            return Err(format!(
                "unsupported manifest format version {format_ver} (expected {MANIFEST_FORMAT_VERSION})"
            ));
        }
        let flags = u16::from_le_bytes(read_exact(&mut pos, 2)?.try_into().unwrap());
        if flags != 0 {
            return Err(format!("unsupported manifest flags {flags:#x}"));
        }
        let generation = u64::from_le_bytes(read_exact(&mut pos, 8)?.try_into().unwrap());
        let mut log_id = [0u8; 16];
        log_id.copy_from_slice(read_exact(&mut pos, 16)?);
        let ver_len = u16::from_le_bytes(read_exact(&mut pos, 2)?.try_into().unwrap()) as usize;
        let ver_bytes = read_exact(&mut pos, ver_len)?;
        let ver_str = std::str::from_utf8(ver_bytes)
            .map_err(|e| format!("invalid UTF-8 in manifest db version: {e}"))?;
        let format_version = Version::parse(ver_str)
            .map_err(|e| format!("invalid semver in manifest db version '{ver_str}': {e}"))?;
        let applied_version = u64::from_le_bytes(read_exact(&mut pos, 8)?.try_into().unwrap());
        let mut sequences = [-1i64; SEQUENCE_COUNT];
        for slot in &mut sequences {
            *slot = i64::from_le_bytes(read_exact(&mut pos, 8)?.try_into().unwrap());
        }
        let next_seg_id = u64::from_le_bytes(read_exact(&mut pos, 8)?.try_into().unwrap());
        let seg_count = u32::from_le_bytes(read_exact(&mut pos, 4)?.try_into().unwrap()) as usize;
        let mut segments = Vec::with_capacity(seg_count);
        let mut prev_id = 0u64;
        for _ in 0..seg_count {
            let seg_id = u64::from_le_bytes(read_exact(&mut pos, 8)?.try_into().unwrap());
            if seg_id == 0 || seg_id <= prev_id {
                return Err(format!(
                    "manifest segment IDs must be strictly increasing positive integers (got {seg_id} after {prev_id})"
                ));
            }
            prev_id = seg_id;
            let tier = SegmentTier::from_u8(read_exact(&mut pos, 1)?[0])?;
            let size_bytes = u64::from_le_bytes(read_exact(&mut pos, 8)?.try_into().unwrap());
            segments.push(ManifestSegment {
                seg_id,
                tier,
                size_bytes,
            });
        }
        if pos != payload_len {
            return Err(format!(
                "trailing bytes in manifest ({} unexpected bytes)",
                payload_len - pos
            ));
        }

        Ok(Self {
            generation,
            log_id,
            format_version,
            applied_version,
            sequences,
            next_seg_id,
            segments,
        })
    }
}
