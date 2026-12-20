//! WAL record format definitions
//!
//! Defines the binary format for WAL records:
//! - Header: Magic(4B) | Type(1B) | Length(4B) | CRC32(4B) = 13 bytes
//! - Payload: Variable length serialized data

use std::io;

use byteorder::{LittleEndian, ReadBytesExt, WriteBytesExt};
use serde::{Deserialize, Serialize};

use crate::task_memory::TaskArtifact;

/// Magic bytes identifying a WAL file: "MWAL"
pub const WAL_MAGIC: &[u8; 4] = b"MWAL";

/// Header size in bytes: magic(4) + type(1) + length(4) + crc(4) = 13
pub const WAL_HEADER_SIZE: usize = 13;

/// WAL record types
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[repr(u8)]
pub enum WalRecordType {
    /// Add a new chunk
    Add = 1,
    /// Delete (soft-delete) a chunk
    Delete = 2,
    /// Checkpoint marker - segment flush complete
    Checkpoint = 3,
    /// Rebuild canonical task side tables and artifact links
    TaskArtifact = 4,
}

impl WalRecordType {
    /// Convert from u8, returns None for invalid values
    pub fn from_u8(value: u8) -> Option<Self> {
        match value {
            1 => Some(WalRecordType::Add),
            2 => Some(WalRecordType::Delete),
            3 => Some(WalRecordType::Checkpoint),
            4 => Some(WalRecordType::TaskArtifact),
            _ => None,
        }
    }
}

/// WAL payload for one canonical task artifact bundle.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TaskArtifactWalPayload {
    pub artifact: TaskArtifact,
    pub projection_chunk_ids: Vec<String>,
    pub projection_kinds: Vec<String>,
    /// Continuation rows of split projections, in write order. Absent in
    /// records written before part links existed.
    #[serde(default)]
    pub projection_part_chunk_ids: Vec<String>,
}

/// WAL record containing operation data
///
/// Serialized with bincode for the payload portion.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WalRecord {
    /// Type of operation
    pub record_type: WalRecordType,
    /// Tenant identifier
    pub tenant_id: String,
    /// Chunk identifier (UUIDv7 string)
    pub chunk_id: String,
    /// Timestamp of the operation (Unix milliseconds)
    pub timestamp: i64,
    /// Serialized chunk data for Add, empty for Delete/Checkpoint
    pub payload: Vec<u8>,
}

impl WalRecord {
    /// Create a new Add record
    pub fn add(tenant_id: String, chunk_id: String, timestamp: i64, payload: Vec<u8>) -> Self {
        Self {
            record_type: WalRecordType::Add,
            tenant_id,
            chunk_id,
            timestamp,
            payload,
        }
    }

    /// Create a new Delete record
    pub fn delete(tenant_id: String, chunk_id: String, timestamp: i64) -> Self {
        Self {
            record_type: WalRecordType::Delete,
            tenant_id,
            chunk_id,
            timestamp,
            payload: Vec::new(),
        }
    }

    /// Create a new Checkpoint record
    pub fn checkpoint(tenant_id: String, timestamp: i64) -> Self {
        Self {
            record_type: WalRecordType::Checkpoint,
            tenant_id,
            chunk_id: String::new(),
            timestamp,
            payload: Vec::new(),
        }
    }

    /// Create a new TaskArtifact record.
    pub fn task_artifact(
        tenant_id: String,
        artifact_id: String,
        timestamp: i64,
        payload: Vec<u8>,
    ) -> Self {
        Self {
            record_type: WalRecordType::TaskArtifact,
            tenant_id,
            chunk_id: artifact_id,
            timestamp,
            payload,
        }
    }

    /// Encode the record to bytes
    ///
    /// Format: Magic(4B) | Type(1B) | Length(4B) | CRC32(4B) | Payload(variable)
    pub fn encode_to_bytes(&self) -> Vec<u8> {
        // Serialize the record payload with bincode
        let payload_bytes =
            bincode::serde::encode_to_vec(self, bincode::config::standard()).unwrap();

        // Compute CRC-32 of the serialized payload
        let crc = crc32fast::hash(&payload_bytes);

        // Build the full record
        let total_size = WAL_HEADER_SIZE + payload_bytes.len();
        let mut result = Vec::with_capacity(total_size);

        // Write header
        result.extend_from_slice(WAL_MAGIC);
        result.push(self.record_type as u8);
        result
            .write_u32::<LittleEndian>(payload_bytes.len() as u32)
            .unwrap();
        result.write_u32::<LittleEndian>(crc).unwrap();

        // Write payload
        result.extend_from_slice(&payload_bytes);

        result
    }

    /// Decode a record from bytes
    ///
    /// Returns the decoded record and the number of bytes consumed.
    /// Returns an error if the magic is invalid, CRC doesn't match, or data is truncated.
    pub fn decode_from_bytes(bytes: &[u8]) -> io::Result<(Self, usize)> {
        if bytes.len() < WAL_HEADER_SIZE {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "not enough bytes for WAL header",
            ));
        }

        // Validate magic
        if &bytes[0..4] != WAL_MAGIC {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "invalid WAL magic: expected {:?}, got {:?}",
                    WAL_MAGIC,
                    &bytes[0..4]
                ),
            ));
        }

        // Read record type
        let type_byte = bytes[4];
        let record_type = WalRecordType::from_u8(type_byte).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("invalid WAL record type: {}", type_byte),
            )
        })?;

        // Read length and CRC
        let mut cursor = &bytes[5..WAL_HEADER_SIZE];
        let length = cursor.read_u32::<LittleEndian>()? as usize;
        let expected_crc = cursor.read_u32::<LittleEndian>()?;

        // Verify we have enough bytes for the payload
        let total_size = WAL_HEADER_SIZE + length;
        if bytes.len() < total_size {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                format!(
                    "truncated WAL record: expected {} bytes, have {}",
                    total_size,
                    bytes.len()
                ),
            ));
        }

        // Extract and verify payload
        let payload_bytes = &bytes[WAL_HEADER_SIZE..total_size];
        let computed_crc = crc32fast::hash(payload_bytes);
        if computed_crc != expected_crc {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "WAL CRC mismatch: expected {:08X}, computed {:08X}",
                    expected_crc, computed_crc
                ),
            ));
        }

        // Deserialize the record
        let (record, _): (WalRecord, _) =
            bincode::serde::decode_from_slice(payload_bytes, bincode::config::standard()).map_err(
                |e| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("failed to deserialize WAL record: {}", e),
                    )
                },
            )?;

        // Verify the record type matches what we read from the header
        if record.record_type != record_type {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "WAL record type mismatch between header and payload",
            ));
        }

        Ok((record, total_size))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::TenantId;

    #[test]
    fn wal_record_roundtrips_sequence_and_large_payload() {
        assert_eq!(WAL_HEADER_SIZE, 13);
        assert_eq!(WalRecordType::from_u8(1), Some(WalRecordType::Add));
        assert_eq!(WalRecordType::from_u8(2), Some(WalRecordType::Delete));
        assert_eq!(WalRecordType::from_u8(3), Some(WalRecordType::Checkpoint));
        assert_eq!(WalRecordType::from_u8(4), Some(WalRecordType::TaskArtifact));
        assert_eq!(WalRecordType::from_u8(0), None);
        assert_eq!(WalRecordType::from_u8(255), None);

        let artifact = TaskArtifact::new_task_start(TenantId::new("tenant_1").unwrap());
        let payload = TaskArtifactWalPayload {
            artifact: artifact.clone(),
            projection_chunk_ids: vec!["chunk-1".to_string()],
            projection_kinds: vec!["task_goal".to_string()],
            projection_part_chunk_ids: Vec::new(),
        };
        let records = vec![
            WalRecord::add("t1".to_string(), "c1".to_string(), 1000, b"data1".to_vec()),
            WalRecord::delete("t1".to_string(), "c2".to_string(), 2000),
            WalRecord::checkpoint("t1".to_string(), 3000),
            WalRecord::task_artifact(
                "tenant_1".to_string(),
                artifact.artifact_id.clone(),
                artifact.timestamp_created,
                serde_json::to_vec(&payload).unwrap(),
            ),
            WalRecord::add(
                "t_big".to_string(),
                "big".to_string(),
                4000,
                vec![0xAB; 100_000],
            ),
        ];

        let mut buffer = Vec::new();
        for record in &records {
            let encoded = record.encode_to_bytes();
            assert!(encoded.len() >= WAL_HEADER_SIZE);
            assert_eq!(&encoded[0..4], WAL_MAGIC);
            assert_eq!(encoded[4], record.record_type as u8);
            buffer.extend(encoded);
        }

        let mut offset = 0;
        for expected in &records {
            let (decoded, consumed) = WalRecord::decode_from_bytes(&buffer[offset..]).unwrap();
            assert_eq!(&decoded, expected);
            offset += consumed;
        }
        assert_eq!(offset, buffer.len());
    }

    #[test]
    fn wal_decode_rejects_corruption_truncation_and_bad_headers() {
        let valid = WalRecord::add(
            "t1".to_string(),
            "c1".to_string(),
            1000,
            b"important data".to_vec(),
        )
        .encode_to_bytes();

        let mut bad_crc = valid.clone();
        bad_crc[WAL_HEADER_SIZE] ^= 0xFF;
        let err = WalRecord::decode_from_bytes(&bad_crc).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(err.to_string().contains("CRC mismatch"));

        let mut bad_magic = vec![0u8; 20];
        bad_magic[0..4].copy_from_slice(b"XXXX");
        assert!(WalRecord::decode_from_bytes(&bad_magic)
            .unwrap_err()
            .to_string()
            .contains("invalid WAL magic"));

        assert_eq!(
            WalRecord::decode_from_bytes(&[0u8; 10]).unwrap_err().kind(),
            io::ErrorKind::UnexpectedEof
        );
        assert!(WalRecord::decode_from_bytes(&valid[..valid.len() - 5])
            .unwrap_err()
            .to_string()
            .contains("truncated"));

        let mut bad_type = valid.clone();
        bad_type[4] = 99;
        assert!(WalRecord::decode_from_bytes(&bad_type)
            .unwrap_err()
            .to_string()
            .contains("invalid WAL record type"));
    }
}
