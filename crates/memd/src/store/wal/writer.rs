//! WAL writer implementation
//!
//! Provides durable write operations with fsync after each record.
//! Critical for crash recovery: writes must be fsynced before being acknowledged.

use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::path::Path;

use super::format::WalRecord;
#[cfg(test)]
use super::format::WalRecordType;

/// Write-ahead log writer
///
/// Appends records to a WAL file with fsync durability.
/// Each write is followed by sync_all() to ensure data reaches disk.
pub struct WalWriter {
    /// The WAL file handle
    file: File,
}

impl WalWriter {
    /// Create a new WAL file
    ///
    /// Creates parent directories if needed.
    /// Fails if the file already exists.
    pub fn create(path: &Path) -> io::Result<Self> {
        // Create parent directories if needed
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }

        let file = OpenOptions::new()
            .create_new(true)
            .append(true)
            .open(path)?;

        Ok(Self { file })
    }

    /// Open an existing WAL file for append
    ///
    /// Fails if the file does not exist.
    pub fn open(path: &Path) -> io::Result<Self> {
        let file = OpenOptions::new().append(true).open(path)?;

        Ok(Self { file })
    }

    /// Open existing WAL or create new one
    ///
    /// This is the primary entry point for PersistentStore startup.
    /// If the file exists, opens for append. Otherwise creates new.
    pub fn open_or_create(path: &Path) -> io::Result<Self> {
        // Create parent directories if needed
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }

        if path.exists() {
            Self::open(path)
        } else {
            Self::create(path)
        }
    }

    /// Append a record to the WAL
    ///
    /// Encodes the record, writes to file, and calls sync_all() for durability.
    /// CRITICAL: sync_all() is called after EVERY write for crash safety.
    pub fn append(&mut self, record: &WalRecord) -> io::Result<()> {
        let bytes = record.encode_to_bytes();
        self.file.write_all(&bytes)?;

        // CRITICAL: Ensure data reaches disk before returning
        self.file.sync_all()?;

        Ok(())
    }

    /// Append a batch of records with one fsync at the end.
    ///
    /// This is useful for batch ingestion paths that can tolerate all-or-nothing
    /// durability per batch rather than per record.
    pub fn append_batch(&mut self, records: &[WalRecord]) -> io::Result<()> {
        if records.is_empty() {
            return Ok(());
        }

        for record in records {
            let bytes = record.encode_to_bytes();
            self.file.write_all(&bytes)?;
        }
        self.file.sync_all()?;
        Ok(())
    }

    /// Append multiple Add records with one fsync at the end.
    pub fn append_add_batch(
        &mut self,
        tenant_id: &str,
        records: &[(String, i64, Vec<u8>)],
    ) -> io::Result<()> {
        let batch: Vec<WalRecord> = records
            .iter()
            .map(|(chunk_id, timestamp, payload)| {
                WalRecord::add(
                    tenant_id.to_string(),
                    chunk_id.clone(),
                    *timestamp,
                    payload.clone(),
                )
            })
            .collect();
        self.append_batch(&batch)
    }

    /// Append a Delete record (convenience method)
    pub fn append_delete(
        &mut self,
        tenant_id: &str,
        chunk_id: &str,
        timestamp: i64,
    ) -> io::Result<()> {
        let record = WalRecord::delete(tenant_id.to_string(), chunk_id.to_string(), timestamp);
        self.append(&record)
    }

    /// Append a Checkpoint record (convenience method)
    ///
    /// Checkpoint marks that all preceding records have been committed to segments.
    /// After recovery, records before the last checkpoint can be skipped.
    pub fn append_checkpoint(&mut self, tenant_id: &str, timestamp: i64) -> io::Result<()> {
        let record = WalRecord::checkpoint(tenant_id.to_string(), timestamp);
        self.append(&record)
    }

    /// Truncate the WAL file to zero
    ///
    /// Called after successful checkpoint/recovery to start fresh.
    pub fn truncate(&mut self) -> io::Result<()> {
        self.file.set_len(0)?;
        self.file.sync_all()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn wal_writer_lifecycle_parent_dirs_and_truncate_append() {
        let temp_dir = TempDir::new().unwrap();
        let nested_path = temp_dir.path().join("a/b/c/test.wal");
        assert!(!nested_path.parent().unwrap().exists());
        assert!(WalWriter::open(&nested_path).is_err());

        {
            let mut writer = WalWriter::create(&nested_path).unwrap();
            assert!(WalWriter::create(&nested_path).is_err());
            writer
                .append(&WalRecord::add(
                    "t1".into(),
                    "c1".into(),
                    1000,
                    b"first".to_vec(),
                ))
                .unwrap();
            // Immediately readable without explicit flush (sync_all called).
            let contents = std::fs::read(&nested_path).unwrap();
            let (rec, _) = WalRecord::decode_from_bytes(&contents).unwrap();
            assert_eq!(rec.payload, b"first");
        }

        // open_or_create appends to existing and also creates missing parent dirs.
        let nested_new = temp_dir.path().join("x/y/z/new.wal");
        let _ = WalWriter::open_or_create(&nested_new).unwrap();
        assert!(nested_new.exists());

        let mut writer = WalWriter::open_or_create(&nested_path).unwrap();
        writer
            .append(&WalRecord::add(
                "t1".into(),
                "c2".into(),
                2000,
                b"second".to_vec(),
            ))
            .unwrap();
        let (records, _) = super::super::reader::WalReader::open(&nested_path)
            .unwrap()
            .read_all_records()
            .unwrap();
        assert_eq!(records.len(), 2);

        // Truncate clears file and subsequent append leaves no zero-filled hole.
        writer.truncate().unwrap();
        assert_eq!(std::fs::metadata(&nested_path).unwrap().len(), 0);
        writer
            .append(&WalRecord::add(
                "t1".into(),
                "new".into(),
                3000,
                b"new".to_vec(),
            ))
            .unwrap();
        let reader = super::super::reader::WalReader::open(&nested_path).unwrap();
        let (after, valid_bytes) = reader.read_all_records().unwrap();
        assert_eq!(valid_bytes, reader.len());
        assert_eq!(after.len(), 1);
        assert_eq!(after[0].chunk_id, "new");
    }

    #[test]
    fn wal_writer_append_convenience_batch_and_task_artifact() {
        let temp_dir = TempDir::new().unwrap();
        let wal_path = temp_dir.path().join("ops.wal");
        let mut writer = WalWriter::create(&wal_path).unwrap();

        writer
            .append(&WalRecord::add(
                "tenant".into(),
                "c_add".into(),
                1000,
                b"p".to_vec(),
            ))
            .unwrap();
        writer.append_delete("tenant", "c_del", 1001).unwrap();
        writer.append_checkpoint("tenant", 1002).unwrap();
        writer
            .append(&WalRecord::task_artifact(
                "tenant".into(),
                "artifact-1".into(),
                1003,
                b"art".to_vec(),
            ))
            .unwrap();
        writer
            .append_batch(&[
                WalRecord::add("tenant".into(), "b1".into(), 1004, b"a".to_vec()),
                WalRecord::delete("tenant".into(), "b2".into(), 1005),
                WalRecord::checkpoint("tenant".into(), 1006),
            ])
            .unwrap();
        writer
            .append_add_batch(
                "tenant",
                &[
                    ("ba1".to_string(), 1007, b"p1".to_vec()),
                    ("ba2".to_string(), 1008, b"p2".to_vec()),
                ],
            )
            .unwrap();

        let (records, _) = super::super::reader::WalReader::open(&wal_path)
            .unwrap()
            .read_all_records()
            .unwrap();
        let actual: Vec<(WalRecordType, &str, &[u8])> = records
            .iter()
            .map(|r| (r.record_type, r.chunk_id.as_str(), r.payload.as_slice()))
            .collect();
        assert_eq!(
            actual,
            vec![
                (WalRecordType::Add, "c_add", b"p".as_slice()),
                (WalRecordType::Delete, "c_del", b"".as_slice()),
                (WalRecordType::Checkpoint, "", b"".as_slice()),
                (WalRecordType::TaskArtifact, "artifact-1", b"art".as_slice()),
                (WalRecordType::Add, "b1", b"a".as_slice()),
                (WalRecordType::Delete, "b2", b"".as_slice()),
                (WalRecordType::Checkpoint, "", b"".as_slice()),
                (WalRecordType::Add, "ba1", b"p1".as_slice()),
                (WalRecordType::Add, "ba2", b"p2".as_slice()),
            ]
        );
    }
}
