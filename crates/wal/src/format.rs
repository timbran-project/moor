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

//! On-disk binary format for `moor-wal` segment headers and commit records.
//!
//! ## Segment header (64 bytes, little-endian)
//! ```text
//! Offset  Size  Field
//! 0       8     magic           = b"MOORWAL\0"
//! 8       2     format_version  = 1
//! 10      2     flags           = 0 (unknown non-zero bits fail open)
//! 12      4     reserved        = 0
//! 16      16    log_id          = 128-bit database log identity
//! 32      8     first_version   = first commit version allowed in segment
//! 40      8     prev_last_ver   = last version of preceding segment (0 for first)
//! 48      12    reserved2       = 0
//! 60      4     header_crc32    = CRC32 of bytes [0..60]
//! ```
//!
//! ## Record header (24 bytes, little-endian)
//! ```text
//! Offset  Size  Field
//! 0       4     record_magic    = "MWRC" (commit) | "MWSE" (segment end)
//! 4       4     payload_len     = u32 payload byte length (0 for SegmentEnd)
//! 8       8     version         = u64 commit version (or last_version for SegmentEnd)
//! 16      4     header_crc32    = CRC32 of bytes [0..16]
//! 20      4     payload_crc32   = CRC32 of payload bytes [24..24+payload_len]
//! ```
//!
//! An all-zero 24-byte header at the tail of the final segment marks clean end-of-log
//! so pre-extended segments can be introduced later without a format version bump.

use std::path::Path;

pub const SEGMENT_MAGIC: [u8; 8] = *b"MOORWAL\0";
pub const FORMAT_VERSION: u16 = 1;
pub const SEGMENT_HEADER_LEN: usize = 64;

pub const RECORD_MAGIC_COMMIT: u32 = 0x4D57_5243; // "MWRC"
pub const RECORD_MAGIC_SEGMENT_END: u32 = 0x4D57_5345; // "MWSE"
pub const RECORD_HEADER_LEN: usize = 24;

/// Upper bound on a single WAL record payload (limited only by the on-disk `u32` payload length).
///
/// Full-world imports commit in a single transaction, so a single commit record can exceed
/// hundreds of MiB.
pub const MAX_RECORD_PAYLOAD_BYTES: u32 = u32::MAX;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SegmentHeader {
    pub format_version: u16,
    pub flags: u16,
    pub log_id: [u8; 16],
    pub first_version: u64,
    pub prev_last_version: u64,
}

impl SegmentHeader {
    pub fn new(log_id: [u8; 16], first_version: u64, prev_last_version: u64) -> Self {
        Self {
            format_version: FORMAT_VERSION,
            flags: 0,
            log_id,
            first_version,
            prev_last_version,
        }
    }

    pub fn encode(&self) -> [u8; SEGMENT_HEADER_LEN] {
        let mut buf = [0u8; SEGMENT_HEADER_LEN];
        buf[0..8].copy_from_slice(&SEGMENT_MAGIC);
        buf[8..10].copy_from_slice(&self.format_version.to_le_bytes());
        buf[10..12].copy_from_slice(&self.flags.to_le_bytes());
        // [12..16] reserved = 0
        buf[16..32].copy_from_slice(&self.log_id);
        buf[32..40].copy_from_slice(&self.first_version.to_le_bytes());
        buf[40..48].copy_from_slice(&self.prev_last_version.to_le_bytes());
        // [48..60] reserved2 = 0
        let crc = crc32fast::hash(&buf[0..60]);
        buf[60..64].copy_from_slice(&crc.to_le_bytes());
        buf
    }

    pub fn decode(buf: &[u8; SEGMENT_HEADER_LEN]) -> Result<Self, String> {
        if buf[0..8] != SEGMENT_MAGIC {
            return Err("invalid WAL segment magic".to_string());
        }
        let expected_crc = crc32fast::hash(&buf[0..60]);
        let stored_crc = u32::from_le_bytes(buf[60..64].try_into().unwrap());
        if expected_crc != stored_crc {
            return Err(format!(
                "WAL segment header checksum mismatch (expected {expected_crc:#x}, got {stored_crc:#x})"
            ));
        }
        let format_version = u16::from_le_bytes(buf[8..10].try_into().unwrap());
        if format_version != FORMAT_VERSION {
            return Err(format!(
                "unsupported WAL format version {format_version} (expected {FORMAT_VERSION})"
            ));
        }
        let flags = u16::from_le_bytes(buf[10..12].try_into().unwrap());
        if flags != 0 {
            return Err(format!("unsupported WAL header flags {flags:#x}"));
        }
        let mut log_id = [0u8; 16];
        log_id.copy_from_slice(&buf[16..32]);
        let first_version = u64::from_le_bytes(buf[32..40].try_into().unwrap());
        let prev_last_version = u64::from_le_bytes(buf[40..48].try_into().unwrap());
        Ok(Self {
            format_version,
            flags,
            log_id,
            first_version,
            prev_last_version,
        })
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RecordKind {
    Commit,
    SegmentEnd,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RecordHeader {
    pub kind: RecordKind,
    pub payload_len: u32,
    pub version: u64,
    pub payload_crc32: u32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HeaderDecode {
    Header(RecordHeader),
    ZeroEnd,
    Corrupt,
}

impl RecordHeader {
    pub fn commit(version: u64, payload: &[u8]) -> Result<Self, String> {
        let payload_len = u32::try_from(payload.len()).map_err(|_| {
            format!(
                "WAL payload too large: {} bytes exceeds maximum {MAX_RECORD_PAYLOAD_BYTES}",
                payload.len()
            )
        })?;
        Ok(Self {
            kind: RecordKind::Commit,
            payload_len,
            version,
            payload_crc32: crc32fast::hash(payload),
        })
    }

    pub fn segment_end(last_version: u64) -> Self {
        Self {
            kind: RecordKind::SegmentEnd,
            payload_len: 0,
            version: last_version,
            payload_crc32: crc32fast::hash(&[]),
        }
    }

    pub fn encode(&self) -> [u8; RECORD_HEADER_LEN] {
        let mut buf = [0u8; RECORD_HEADER_LEN];
        let magic = match self.kind {
            RecordKind::Commit => RECORD_MAGIC_COMMIT,
            RecordKind::SegmentEnd => RECORD_MAGIC_SEGMENT_END,
        };
        buf[0..4].copy_from_slice(&magic.to_le_bytes());
        buf[4..8].copy_from_slice(&self.payload_len.to_le_bytes());
        buf[8..16].copy_from_slice(&self.version.to_le_bytes());
        let header_crc = crc32fast::hash(&buf[0..16]);
        buf[16..20].copy_from_slice(&header_crc.to_le_bytes());
        buf[20..24].copy_from_slice(&self.payload_crc32.to_le_bytes());
        buf
    }

    pub fn decode(buf: &[u8; RECORD_HEADER_LEN]) -> HeaderDecode {
        if *buf == [0u8; RECORD_HEADER_LEN] {
            return HeaderDecode::ZeroEnd;
        }
        let expected_crc = crc32fast::hash(&buf[0..16]);
        let stored_crc = u32::from_le_bytes(buf[16..20].try_into().unwrap());
        if expected_crc != stored_crc {
            return HeaderDecode::Corrupt;
        }
        let magic = u32::from_le_bytes(buf[0..4].try_into().unwrap());
        let kind = match magic {
            RECORD_MAGIC_COMMIT => RecordKind::Commit,
            RECORD_MAGIC_SEGMENT_END => RecordKind::SegmentEnd,
            _ => return HeaderDecode::Corrupt,
        };
        let payload_len = u32::from_le_bytes(buf[4..8].try_into().unwrap());
        if kind == RecordKind::SegmentEnd && payload_len != 0 {
            return HeaderDecode::Corrupt;
        }
        let version = u64::from_le_bytes(buf[8..16].try_into().unwrap());
        let payload_crc32 = u32::from_le_bytes(buf[20..24].try_into().unwrap());
        HeaderDecode::Header(Self {
            kind,
            payload_len,
            version,
            payload_crc32,
        })
    }
}

pub fn segment_file_name(first_version: u64) -> String {
    format!("{first_version:020}.wal")
}

pub fn segment_tmp_file_name(first_version: u64) -> String {
    format!("{first_version:020}.wal.tmp")
}

pub fn parse_segment_file_name(path: &Path) -> Option<u64> {
    let name = path.file_name()?.to_str()?;
    let stem = name.strip_suffix(".wal")?;
    if stem.len() != 20 || !stem.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    stem.parse::<u64>().ok()
}

pub fn is_temp_segment_file(path: &Path) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|name| name.ends_with(".wal.tmp"))
}
