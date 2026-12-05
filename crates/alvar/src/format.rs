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

//! On-disk binary framing for `AlvarStore` segment files and dual-copy manifests.

use std::path::Path;

use byteview::ByteView;

/// Upper bound on a single decompressed value or index block (1 GiB safety cap).
pub const MAX_DECOMPRESSED_BYTES: usize = 1 << 30;

/// Minimum savings required before storing a payload LZ4-compressed (64 bytes and 12.5%).
const MIN_COMPRESSION_SAVINGS_BYTES: usize = 64;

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

/// Logical table identifier stored on disk in records and index entries.
pub type TableId = u8;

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

/// On-disk payload compression codec for `DataRecord` values and `IndexBlock` trailers.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
#[repr(u8)]
pub enum ValueCodec {
    #[default]
    None = 0,
    Lz4 = 1,
}

impl ValueCodec {
    pub fn from_u8(v: u8) -> Result<Self, String> {
        match v {
            0 => Ok(Self::None),
            1 => Ok(Self::Lz4),
            other => Err(format!("unknown value compression codec {other}")),
        }
    }
}

/// Minimum input size before running the 16 KiB stack compressibility probe.
const PROBE_THRESHOLD_BYTES: usize = 64 * 1024;
const PROBE_HALF_BYTES: usize = 8 * 1024;
const PROBE_SAMPLE_BYTES: usize = PROBE_HALF_BYTES * 2;
const PROBE_OUT_BYTES: usize = lz4_flex::block::get_maximum_output_size(PROBE_SAMPLE_BYTES);

/// Attempt to LZ4-compress `input` into `out` (4-byte LE uncompressed length + raw LZ4 block).
///
/// Returns `Some(total_len)` (with compressed bytes in `&out[..total_len]`) only if
/// `input.len() >= min_bytes` and the compressed payload saves at least 64 bytes and 12.5%
/// compared to `input`. Does not shrink `out`, avoiding repeated zero-fill overhead across calls.
pub fn try_compress_lz4_into(input: &[u8], min_bytes: usize, out: &mut Vec<u8>) -> Option<usize> {
    if input.len() < min_bytes || input.len() > MAX_DECOMPRESSED_BYTES {
        return None;
    }
    let uncompressed_len = u32::try_from(input.len()).ok()?;

    // For large inputs (>= 64 KiB), probe two 8 KiB slices (at 1/4 and 3/4) on the stack first so
    // incompressible blobs (encrypted/media/PRNG) bail out in ~15 us without allocating or
    // scanning the full payload.
    if input.len() >= PROBE_THRESHOLD_BYTES {
        let mut sample = [0u8; PROBE_SAMPLE_BYTES];
        let q1 = input.len() / 4;
        let q3 = (input.len() * 3) / 4 - PROBE_HALF_BYTES;
        sample[..PROBE_HALF_BYTES].copy_from_slice(&input[q1..q1 + PROBE_HALF_BYTES]);
        sample[PROBE_HALF_BYTES..].copy_from_slice(&input[q3..q3 + PROBE_HALF_BYTES]);
        let mut probe_out = [0u8; PROBE_OUT_BYTES];
        let Ok(probe_written) = lz4_flex::block::compress_into(&sample, &mut probe_out) else {
            return None;
        };
        if probe_written.saturating_mul(16) > PROBE_SAMPLE_BYTES * 15 {
            return None;
        }
    }

    let needed = 4 + lz4_flex::block::get_maximum_output_size(input.len());
    if out.len() < needed {
        out.resize(needed, 0);
    }
    out[0..4].copy_from_slice(&uncompressed_len.to_le_bytes());
    let written = lz4_flex::block::compress_into(input, &mut out[4..needed]).ok()?;
    let total = 4 + written;
    if total.saturating_add(MIN_COMPRESSION_SAVINGS_BYTES) <= input.len()
        && total.saturating_mul(8) <= input.len().saturating_mul(7)
    {
        Some(total)
    } else {
        None
    }
}

/// Decompress a size-prepended LZ4 block into `out`, resizing `out` to the exact decoded length.
pub fn decompress_lz4_into(stored: &[u8], out: &mut Vec<u8>) -> Result<(), String> {
    if stored.len() < 4 {
        return Err(format!(
            "truncated LZ4 payload ({} bytes, need at least 4)",
            stored.len()
        ));
    }
    let uncompressed_len = u32::from_le_bytes(stored[0..4].try_into().unwrap()) as usize;
    if uncompressed_len > MAX_DECOMPRESSED_BYTES {
        return Err(format!(
            "LZ4 uncompressed length {uncompressed_len} exceeds cap {MAX_DECOMPRESSED_BYTES}"
        ));
    }
    out.resize(uncompressed_len, 0);
    if uncompressed_len == 0 {
        if stored.len() != 4 {
            return Err(format!(
                "non-empty LZ4 stream for 0-byte payload ({} bytes)",
                stored.len() - 4
            ));
        }
        return Ok(());
    }
    let actual = lz4_flex::block::decompress_into(&stored[4..], out)
        .map_err(|e| format!("LZ4 decompression failed: {e}"))?;
    if actual != uncompressed_len {
        return Err(format!(
            "LZ4 decompressed length mismatch: expected {uncompressed_len}, got {actual}"
        ));
    }
    Ok(())
}

/// Decompress a size-prepended LZ4 block directly into a newly allocated [`ByteView`].
pub fn decompress_lz4_to_byteview(stored: &[u8]) -> Result<ByteView, String> {
    if stored.len() < 4 {
        return Err(format!(
            "truncated LZ4 payload ({} bytes, need at least 4)",
            stored.len()
        ));
    }
    let uncompressed_len = u32::from_le_bytes(stored[0..4].try_into().unwrap()) as usize;
    if uncompressed_len > MAX_DECOMPRESSED_BYTES {
        return Err(format!(
            "LZ4 uncompressed length {uncompressed_len} exceeds cap {MAX_DECOMPRESSED_BYTES}"
        ));
    }
    let mut view = ByteView::with_size(uncompressed_len);
    if uncompressed_len == 0 {
        if stored.len() != 4 {
            return Err(format!(
                "non-empty LZ4 stream for 0-byte payload ({} bytes)",
                stored.len() - 4
            ));
        }
        return Ok(view);
    }
    {
        let mut mutator = view.get_mut().expect("fresh ByteView must be unique");
        let actual = lz4_flex::block::decompress_into(&stored[4..], &mut mutator)
            .map_err(|e| format!("LZ4 decompression failed: {e}"))?;
        if actual != uncompressed_len {
            return Err(format!(
                "LZ4 decompressed length mismatch: expected {uncompressed_len}, got {actual}"
            ));
        }
    }
    Ok(view)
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

/// Encode only the 28-byte `DataRecord` header (including CRC32 over header + key + stored value)
/// and return `(header, total_record_bytes)`.
pub fn encode_record_header(
    table: TableId,
    kind: RecordKind,
    codec: ValueCodec,
    origin_id: u64,
    key: &[u8],
    stored_value: &[u8],
) -> Result<([u8; RECORD_HEADER_LEN], u32), String> {
    let key_len =
        u32::try_from(key.len()).map_err(|_| "segment key exceeds u32::MAX".to_string())?;
    let val_len = u32::try_from(stored_value.len())
        .map_err(|_| "segment value exceeds u32::MAX".to_string())?;
    let total = (RECORD_HEADER_LEN as u64)
        .checked_add(key_len as u64)
        .and_then(|n| n.checked_add(val_len as u64))
        .and_then(|n| u32::try_from(n).ok())
        .ok_or_else(|| "segment record total length exceeds u32::MAX".to_string())?;

    let mut hdr = [0u8; RECORD_HEADER_LEN];
    hdr[0..4].copy_from_slice(&RECORD_MAGIC);
    hdr[4] = table;
    hdr[5] = kind as u8;
    hdr[6] = codec as u8;
    // [7] reserved = 0
    hdr[8..12].copy_from_slice(&key_len.to_le_bytes());
    hdr[12..16].copy_from_slice(&val_len.to_le_bytes());
    hdr[16..24].copy_from_slice(&origin_id.to_le_bytes());

    let mut hasher = crc32fast::Hasher::new();
    hasher.update(&hdr[0..24]);
    hasher.update(key);
    hasher.update(stored_value);
    let crc = hasher.finalize();
    hdr[24..28].copy_from_slice(&crc.to_le_bytes());
    Ok((hdr, total))
}

/// Encode a `DataRecord` header + key + stored value into `out` and return total bytes written.
pub fn encode_record_into(
    out: &mut Vec<u8>,
    table: TableId,
    kind: RecordKind,
    codec: ValueCodec,
    origin_id: u64,
    key: &[u8],
    stored_value: &[u8],
) -> Result<u32, String> {
    let (hdr, total) = encode_record_header(table, kind, codec, origin_id, key, stored_value)?;
    out.reserve(total as usize);
    out.extend_from_slice(&hdr);
    out.extend_from_slice(key);
    out.extend_from_slice(stored_value);
    Ok(total)
}

#[derive(Clone, Copy, Debug)]
pub struct DecodedRecord<'a> {
    pub table: TableId,
    pub kind: RecordKind,
    pub codec: ValueCodec,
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
    let table = buf[4];
    let kind = RecordKind::from_u8(buf[5])?;
    let codec = ValueCodec::from_u8(buf[6])?;
    if buf[7] != 0 {
        return Err(format!("unsupported segment record flags {:#x}", buf[7]));
    }
    if kind == RecordKind::Delete && codec != ValueCodec::None {
        return Err(format!("unexpected codec {codec:?} on Delete record"));
    }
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
        table,
        kind,
        codec,
        origin_id,
        key,
        value,
    })
}

/// One entry in a segment's embedded `IndexBlock` trailer.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct IndexEntry {
    pub table: TableId,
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
    table: TableId,
    kind: RecordKind,
    origin_id: u64,
    key: &[u8],
    val_len: u32,
    record_offset: u64,
) {
    let key_len = key.len() as u32;
    out.reserve(INDEX_ENTRY_FIXED_LEN + key.len());
    out.push(table);
    out.push(kind as u8);
    out.extend_from_slice(&origin_id.to_le_bytes());
    out.extend_from_slice(&key_len.to_le_bytes());
    out.extend_from_slice(&val_len.to_le_bytes());
    out.extend_from_slice(&record_offset.to_le_bytes());
    out.extend_from_slice(key);
}

/// Borrowed view of one entry in a segment's embedded `IndexBlock` trailer.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct IndexEntryRef<'a> {
    pub table: TableId,
    pub kind: RecordKind,
    #[allow(dead_code)]
    pub origin_id: u64,
    pub record_offset: u64,
    pub record_bytes: u32,
    pub val_len: u32,
    pub key: &'a [u8],
}

pub fn decode_index_block_borrowed(
    buf: &[u8],
    expected_count: u64,
) -> Result<Vec<IndexEntryRef<'_>>, String> {
    let mut entries = Vec::with_capacity(expected_count.min(1_000_000) as usize);
    let mut pos = 0usize;
    while pos < buf.len() {
        if pos + INDEX_ENTRY_FIXED_LEN > buf.len() {
            return Err(format!(
                "truncated index block entry at offset {pos} (len {})",
                buf.len()
            ));
        }
        let table = buf[pos];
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
        let key = &buf[pos..pos + key_len];
        pos += key_len;

        let record_bytes = (RECORD_HEADER_LEN as u64)
            .checked_add(key_len as u64)
            .and_then(|n| n.checked_add(val_len as u64))
            .and_then(|n| u32::try_from(n).ok())
            .ok_or_else(|| "index entry record_bytes overflow".to_string())?;

        entries.push(IndexEntryRef {
            table,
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

pub fn decode_index_block(buf: &[u8], expected_count: u64) -> Result<Vec<IndexEntry>, String> {
    let borrowed = decode_index_block_borrowed(buf, expected_count)?;
    Ok(borrowed
        .into_iter()
        .map(|e| IndexEntry {
            table: e.table,
            kind: e.kind,
            origin_id: e.origin_id,
            record_offset: e.record_offset,
            record_bytes: e.record_bytes,
            val_len: e.val_len,
            key: e.key.to_vec().into_boxed_slice(),
        })
        .collect())
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SegmentFooter {
    pub index_offset: u64,
    pub index_len: u64,
    pub record_count: u64,
    pub index_crc32: u32,
    pub index_codec: ValueCodec,
    pub total_file_bytes: u64,
}

impl SegmentFooter {
    pub fn encode(&self) -> [u8; SEGMENT_FOOTER_LEN] {
        let mut buf = [0u8; SEGMENT_FOOTER_LEN];
        buf[0..8].copy_from_slice(&self.index_offset.to_le_bytes());
        buf[8..16].copy_from_slice(&self.index_len.to_le_bytes());
        buf[16..24].copy_from_slice(&self.record_count.to_le_bytes());
        buf[24..28].copy_from_slice(&self.index_crc32.to_le_bytes());
        buf[28] = self.index_codec as u8;
        // [29..32] reserved = 0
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
        let index_codec = ValueCodec::from_u8(buf[28])?;
        if buf[29..32] != [0, 0, 0] {
            return Err("unsupported segment footer reserved flags".to_string());
        }
        Ok(Self {
            index_offset: u64::from_le_bytes(buf[0..8].try_into().unwrap()),
            index_len: u64::from_le_bytes(buf[8..16].try_into().unwrap()),
            record_count: u64::from_le_bytes(buf[16..24].try_into().unwrap()),
            index_crc32: u32::from_le_bytes(buf[24..28].try_into().unwrap()),
            index_codec,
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
    pub schema_version: String,
    pub applied_version: u64,
    pub user_meta: Vec<u8>,
    pub next_seg_id: u64,
    pub segments: Vec<ManifestSegment>,
}

impl Manifest {
    pub fn encode(&self) -> Result<Vec<u8>, String> {
        let ver_len = u16::try_from(self.schema_version.len())
            .map_err(|_| "schema_version string too long".to_string())?;
        let user_meta_len = u32::try_from(self.user_meta.len())
            .map_err(|_| "manifest user_meta exceeds u32::MAX".to_string())?;
        let seg_count = u32::try_from(self.segments.len())
            .map_err(|_| "manifest segment count exceeds u32::MAX".to_string())?;

        let mut buf = Vec::with_capacity(
            64 + self.schema_version.len() + self.user_meta.len() + self.segments.len() * 17,
        );
        buf.extend_from_slice(&MANIFEST_MAGIC);
        buf.extend_from_slice(&MANIFEST_FORMAT_VERSION.to_le_bytes());
        buf.extend_from_slice(&0u16.to_le_bytes()); // flags
        buf.extend_from_slice(&self.generation.to_le_bytes());
        buf.extend_from_slice(&self.log_id);
        buf.extend_from_slice(&ver_len.to_le_bytes());
        buf.extend_from_slice(self.schema_version.as_bytes());
        buf.extend_from_slice(&self.applied_version.to_le_bytes());
        buf.extend_from_slice(&user_meta_len.to_le_bytes());
        buf.extend_from_slice(&self.user_meta);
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
        let schema_version = std::str::from_utf8(ver_bytes)
            .map_err(|e| format!("invalid UTF-8 in manifest schema version: {e}"))?
            .to_string();
        let applied_version = u64::from_le_bytes(read_exact(&mut pos, 8)?.try_into().unwrap());
        let user_meta_len =
            u32::from_le_bytes(read_exact(&mut pos, 4)?.try_into().unwrap()) as usize;
        let user_meta = read_exact(&mut pos, user_meta_len)?.to_vec();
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
            schema_version,
            applied_version,
            user_meta,
            next_seg_id,
            segments,
        })
    }
}
