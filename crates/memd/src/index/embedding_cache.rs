use crate::error::{MemdError, Result};
use byteorder::{LittleEndian, ReadBytesExt, WriteBytesExt};
use crc32fast::Hasher;
use std::fs::{File, OpenOptions};
use std::io::{BufReader, BufWriter, Read, Write};
use std::path::Path;

const MAGIC: &[u8; 4] = b"MEMB";
const VERSION: u32 = 1;
/// Floats per read or write block (64 KiB).
const IO_BLOCK_FLOATS: usize = 16 * 1024;

/// The validated fixed header of an embeddings file.
struct Header {
    dimension: usize,
    count: usize,
    next_id: usize,
}

/// Read and validate the fixed header: exactly 24 bytes (magic, version,
/// dimension, count, next id and the header CRC, 4 bytes each).
fn read_header(reader: &mut impl Read) -> Result<Header> {
    let mut magic_buf = [0u8; 4];
    reader
        .read_exact(&mut magic_buf)
        .map_err(|e| MemdError::StorageError(format!("Failed to read magic: {}", e)))?;

    if &magic_buf != MAGIC {
        return Err(MemdError::ValidationError(
            "Embedding cache corrupted: invalid magic bytes. \
            Delete warm_index/embeddings.bin to rebuild."
                .to_string(),
        ));
    }

    let version = reader
        .read_u32::<LittleEndian>()
        .map_err(|e| MemdError::StorageError(format!("Failed to read version: {}", e)))?;

    if version != VERSION {
        return Err(MemdError::ValidationError(format!(
            "Embedding cache version {} not supported (expected {}). \
            Delete warm_index/embeddings.bin to rebuild.",
            version, VERSION
        )));
    }

    let dimension = reader
        .read_u32::<LittleEndian>()
        .map_err(|e| MemdError::StorageError(format!("Failed to read dimension: {}", e)))?
        as usize;

    let count = reader
        .read_u32::<LittleEndian>()
        .map_err(|e| MemdError::StorageError(format!("Failed to read count: {}", e)))?
        as usize;

    let next_id = reader
        .read_u32::<LittleEndian>()
        .map_err(|e| MemdError::StorageError(format!("Failed to read next_id: {}", e)))?
        as usize;

    let stored_header_crc = reader
        .read_u32::<LittleEndian>()
        .map_err(|e| MemdError::StorageError(format!("Failed to read header CRC: {}", e)))?;

    // Verify header CRC
    let mut header_hasher = Hasher::new();
    header_hasher.update(&magic_buf);
    header_hasher.update(&version.to_le_bytes());
    header_hasher.update(&(dimension as u32).to_le_bytes());
    header_hasher.update(&(count as u32).to_le_bytes());
    header_hasher.update(&(next_id as u32).to_le_bytes());
    let calculated_header_crc = header_hasher.finalize();

    if stored_header_crc != calculated_header_crc {
        return Err(MemdError::ValidationError(
            "Embedding cache corrupted: header CRC mismatch. \
            Delete warm_index/embeddings.bin to rebuild."
                .to_string(),
        ));
    }

    Ok(Header {
        dimension,
        count,
        next_id,
    })
}

/// Cache of embeddings for HNSW index rebuild
#[derive(Debug)]
pub struct EmbeddingCache {
    /// Flat embedding storage (internal_id * dimension -> embedding)
    embeddings: Vec<f32>,
    /// Embedding dimension
    dimension: usize,
    /// Number of valid embeddings
    count: usize,
    /// Validity bitmap (1 byte per ID)
    valid_ids: Vec<bool>,
}

impl EmbeddingCache {
    pub fn new(dimension: usize) -> Self {
        Self {
            embeddings: Vec::new(),
            dimension,
            count: 0,
            valid_ids: Vec::new(),
        }
    }

    pub fn insert(&mut self, internal_id: usize, embedding: &[f32]) -> Result<()> {
        if embedding.len() != self.dimension {
            return Err(MemdError::ValidationError(format!(
                "Embedding dimension mismatch: expected {}, got {}",
                self.dimension,
                embedding.len()
            )));
        }

        // Expand storage if needed
        let required_size = (internal_id + 1) * self.dimension;
        if self.embeddings.len() < required_size {
            self.embeddings.resize(required_size, 0.0);
        }

        // Expand validity bitmap if needed
        if self.valid_ids.len() <= internal_id {
            self.valid_ids.resize(internal_id + 1, false);
        }

        // Store embedding
        let start_idx = internal_id * self.dimension;
        self.embeddings[start_idx..start_idx + self.dimension].copy_from_slice(embedding);

        // Mark as valid and update count if new
        if !self.valid_ids[internal_id] {
            self.valid_ids[internal_id] = true;
            self.count += 1;
        }

        Ok(())
    }

    pub fn get(&self, internal_id: usize) -> Option<&[f32]> {
        if internal_id < self.valid_ids.len() && self.valid_ids[internal_id] {
            let start_idx = internal_id * self.dimension;
            Some(&self.embeddings[start_idx..start_idx + self.dimension])
        } else {
            None
        }
    }

    /// Mark an internal_id as invalid. Subsequent `iter_valid` / `get`
    /// calls ignore the slot.
    ///
    /// Phase 3.2 durability: the HNSW graph swap on compaction must
    /// be persisted across restarts. Without this helper, `save()`
    /// persisted the full embedding cache (including rows the new
    /// graph excluded) and `load()` rebuilt the graph from the whole
    /// cache — resurrecting compacted-away points. Callers flip the
    /// valid bit here during swap so save/load reflects reality.
    ///
    /// Idempotent: marking an already-invalid slot is a no-op.
    pub fn mark_invalid(&mut self, internal_id: usize) {
        if internal_id < self.valid_ids.len() && self.valid_ids[internal_id] {
            self.valid_ids[internal_id] = false;
            self.count = self.count.saturating_sub(1);
        }
    }

    pub fn iter_valid(&self) -> impl Iterator<Item = (usize, &[f32])> + '_ {
        self.valid_ids
            .iter()
            .enumerate()
            .filter_map(|(id, &valid)| {
                if valid {
                    let start_idx = id * self.dimension;
                    Some((id, &self.embeddings[start_idx..start_idx + self.dimension]))
                } else {
                    None
                }
            })
    }

    pub fn len(&self) -> usize {
        self.count
    }

    pub fn is_empty(&self) -> bool {
        self.count == 0
    }

    pub fn dimension(&self) -> usize {
        self.dimension
    }

    pub fn next_id(&self) -> usize {
        self.valid_ids.len()
    }

    /// Validate cache consistency with index metadata
    pub fn validate_consistency(
        &self,
        expected_dimension: usize,
        expected_next_id: usize,
    ) -> Result<()> {
        if self.dimension != expected_dimension {
            return Err(MemdError::ValidationError(format!(
                "Embedding cache dimension mismatch: cache has {}, config expects {}. \
                Delete warm_index/embeddings.bin to rebuild.",
                self.dimension, expected_dimension
            )));
        }

        if self.next_id() != expected_next_id {
            return Err(MemdError::ValidationError(format!(
                "Embedding cache count mismatch: cache has {} IDs, mapping expects {}. \
                Delete warm_index/embeddings.bin to rebuild.",
                self.next_id(),
                expected_next_id
            )));
        }

        Ok(())
    }

    /// Save embeddings to binary file with atomic write
    pub fn save_to(&self, path: &Path) -> Result<()> {
        let temp_path = path.with_extension("tmp");

        // Create parent directory if needed
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| {
                MemdError::StorageError(format!("Failed to create directory: {}", e))
            })?;
        }

        // Write to temp file
        let file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&temp_path)
            .map_err(|e| MemdError::StorageError(format!("Failed to create temp file: {}", e)))?;

        let mut writer = BufWriter::new(file);

        // Write header
        writer
            .write_all(MAGIC)
            .map_err(|e| MemdError::StorageError(format!("Failed to write magic: {}", e)))?;
        writer
            .write_u32::<LittleEndian>(VERSION)
            .map_err(|e| MemdError::StorageError(format!("Failed to write version: {}", e)))?;
        writer
            .write_u32::<LittleEndian>(self.dimension as u32)
            .map_err(|e| MemdError::StorageError(format!("Failed to write dimension: {}", e)))?;
        writer
            .write_u32::<LittleEndian>(self.count as u32)
            .map_err(|e| MemdError::StorageError(format!("Failed to write count: {}", e)))?;
        writer
            .write_u32::<LittleEndian>(self.next_id() as u32)
            .map_err(|e| MemdError::StorageError(format!("Failed to write next_id: {}", e)))?;

        // Calculate header CRC
        let mut header_hasher = Hasher::new();
        header_hasher.update(MAGIC);
        header_hasher.update(&VERSION.to_le_bytes());
        header_hasher.update(&(self.dimension as u32).to_le_bytes());
        header_hasher.update(&(self.count as u32).to_le_bytes());
        header_hasher.update(&(self.next_id() as u32).to_le_bytes());
        let header_crc = header_hasher.finalize();

        writer
            .write_u32::<LittleEndian>(header_crc)
            .map_err(|e| MemdError::StorageError(format!("Failed to write header CRC: {}", e)))?;

        // The data CRC covers the valid flags, then the embeddings, as little
        // endian bytes in file order. Both are written in blocks, and the CRC
        // is computed on the same blocks.
        let mut data_hasher = Hasher::new();

        let flags: Vec<u8> = self
            .valid_ids
            .iter()
            .map(|&valid| u8::from(valid))
            .collect();
        data_hasher.update(&flags);
        writer
            .write_all(&flags)
            .map_err(|e| MemdError::StorageError(format!("Failed to write valid flags: {}", e)))?;

        let mut block = Vec::with_capacity(IO_BLOCK_FLOATS * 4);
        for values in self.embeddings.chunks(IO_BLOCK_FLOATS) {
            block.clear();
            for value in values {
                block.extend_from_slice(&value.to_le_bytes());
            }
            data_hasher.update(&block);
            writer.write_all(&block).map_err(|e| {
                MemdError::StorageError(format!("Failed to write embeddings: {}", e))
            })?;
        }

        // Write data CRC
        writer
            .write_u32::<LittleEndian>(data_hasher.finalize())
            .map_err(|e| MemdError::StorageError(format!("Failed to write data CRC: {}", e)))?;

        // Flush and sync
        writer
            .flush()
            .map_err(|e| MemdError::StorageError(format!("Failed to flush: {}", e)))?;
        let file = writer
            .into_inner()
            .map_err(|e| MemdError::StorageError(format!("Failed to get file handle: {}", e)))?;
        file.sync_all()
            .map_err(|e| MemdError::StorageError(format!("Failed to sync file: {}", e)))?;

        // Atomic rename
        std::fs::rename(&temp_path, path)
            .map_err(|e| MemdError::StorageError(format!("Failed to rename file: {}", e)))?;

        // Sync parent directory
        if let Some(parent) = path.parent() {
            if let Ok(dir) = File::open(parent) {
                let _ = dir.sync_all();
            }
        }

        Ok(())
    }

    /// The vector width recorded in the header of an embeddings file.
    ///
    /// Reads and validates the fixed header only (magic, version, header CRC):
    /// no valid flags, no vector data, no data CRC. The cost does not grow
    /// with the cache. `load_from` validates the body where the index loads.
    pub fn read_dimension(path: &Path) -> Result<usize> {
        let mut file = File::open(path)
            .map_err(|e| MemdError::StorageError(format!("Failed to open cache file: {}", e)))?;
        Ok(read_header(&mut file)?.dimension)
    }

    /// Load embeddings from binary file
    pub fn load_from(path: &Path) -> Result<Self> {
        let file = File::open(path)
            .map_err(|e| MemdError::StorageError(format!("Failed to open cache file: {}", e)))?;

        let mut reader = BufReader::new(file);

        let Header {
            dimension,
            count,
            next_id,
        } = read_header(&mut reader)?;

        // Read valid flags. Any nonzero byte counts as valid, and the CRC is
        // computed over the normalized 0/1 flags.
        let mut flags = vec![0u8; next_id];
        reader
            .read_exact(&mut flags)
            .map_err(|e| MemdError::StorageError(format!("Failed to read valid flags: {}", e)))?;
        for flag in &mut flags {
            *flag = u8::from(*flag != 0);
        }
        let valid_ids: Vec<bool> = flags.iter().map(|&flag| flag != 0).collect();

        // Verify count matches actual valid flags
        let actual_count = valid_ids.iter().filter(|&&v| v).count();
        if actual_count != count {
            return Err(MemdError::ValidationError(format!(
                "Cache count mismatch: header says {}, actual is {}. \
                Delete warm_index/embeddings.bin to rebuild.",
                count, actual_count
            )));
        }

        // Read embeddings data in blocks, hashing each block after the flags.
        let mut data_hasher = Hasher::new();
        data_hasher.update(&flags);
        let total_floats = next_id * dimension;
        let mut embeddings = Vec::with_capacity(total_floats);
        let mut block = vec![0u8; IO_BLOCK_FLOATS.min(total_floats) * 4];
        while embeddings.len() < total_floats {
            let floats = IO_BLOCK_FLOATS.min(total_floats - embeddings.len());
            let bytes = &mut block[..floats * 4];
            reader.read_exact(bytes).map_err(|e| {
                MemdError::StorageError(format!("Failed to read embedding data: {}", e))
            })?;
            data_hasher.update(bytes);
            embeddings.extend(
                bytes
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .map(|b| f32::from_le_bytes(*b)),
            );
        }

        // Verify data CRC
        let stored_data_crc = reader
            .read_u32::<LittleEndian>()
            .map_err(|e| MemdError::StorageError(format!("Failed to read data CRC: {}", e)))?;

        let calculated_data_crc = data_hasher.finalize();

        if stored_data_crc != calculated_data_crc {
            return Err(MemdError::ValidationError(
                "Embedding cache corrupted: data CRC mismatch. \
                Delete warm_index/embeddings.bin to rebuild."
                    .to_string(),
            ));
        }

        Ok(Self {
            embeddings,
            dimension,
            count,
            valid_ids,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HEADER_LEN: usize = 24;

    fn reference_bytes(cache: &EmbeddingCache) -> Vec<u8> {
        let mut header = Vec::new();
        header.extend_from_slice(MAGIC);
        header.extend_from_slice(&VERSION.to_le_bytes());
        header.extend_from_slice(&(cache.dimension as u32).to_le_bytes());
        header.extend_from_slice(&(cache.count as u32).to_le_bytes());
        header.extend_from_slice(&(cache.next_id() as u32).to_le_bytes());
        let mut data: Vec<u8> = cache.valid_ids.iter().map(|&v| u8::from(v)).collect();
        for value in &cache.embeddings {
            data.extend_from_slice(&value.to_le_bytes());
        }
        let mut bytes = header.clone();
        bytes.extend_from_slice(&crc32fast::hash(&header).to_le_bytes());
        bytes.extend_from_slice(&data);
        bytes.extend_from_slice(&crc32fast::hash(&data).to_le_bytes());
        bytes
    }

    fn large_sparse_cache() -> EmbeddingCache {
        let mut cache = EmbeddingCache::new(384);
        for id in (0..300).filter(|id| id % 7 != 3) {
            let vector: Vec<f32> = (0..384)
                .map(|j| ((id * 31 + j * 7) % 1000) as f32 / 7.0 - 50.0)
                .collect();
            cache.insert(id, &vector).unwrap();
        }
        for id in [0, 11, 299] {
            cache.mark_invalid(id);
        }
        cache
    }

    struct CountingReader<R> {
        inner: R,
        bytes_read: usize,
    }

    impl<R: Read> Read for CountingReader<R> {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            let n = self.inner.read(buf)?;
            self.bytes_read += n;
            Ok(n)
        }
    }

    #[test]
    fn in_memory_insert_sparse_overwrite_iter_and_dimension_validation() {
        let empty = EmbeddingCache::new(384);
        assert_eq!(empty.dimension(), 384);
        assert_eq!(empty.len(), 0);
        assert!(empty.is_empty());

        let mut cache = EmbeddingCache::new(4);
        cache.insert(0, &[1.0, 2.0, 3.0, 4.0]).unwrap();
        cache.insert(2, &[5.0, 6.0, 7.0, 8.0]).unwrap();
        cache.insert(5, &[9.0, 10.0, 11.0, 12.0]).unwrap();
        assert_eq!(cache.len(), 3);
        assert_eq!(cache.get(0).unwrap(), &[1.0, 2.0, 3.0, 4.0]);
        assert_eq!(cache.get(5).unwrap(), &[9.0, 10.0, 11.0, 12.0]);
        assert!(cache.get(1).is_none());
        assert!(cache.get(3).is_none());

        let ids: Vec<usize> = cache.iter_valid().map(|(id, _)| id).collect();
        assert_eq!(ids, vec![0, 2, 5]);

        // Overwriting existing ID updates vector without changing count.
        cache.insert(0, &[5.0, 6.0, 7.0, 8.0]).unwrap();
        assert_eq!(cache.len(), 3);
        assert_eq!(cache.get(0).unwrap(), &[5.0, 6.0, 7.0, 8.0]);

        // Wrong vector length fails with dimension mismatch.
        let err = cache.insert(0, &[1.0, 2.0, 3.0]).unwrap_err().to_string();
        assert!(err.contains("dimension mismatch"), "{err}");
    }

    #[test]
    fn validate_consistency_checks_dimension_and_count() {
        let mut cache = EmbeddingCache::new(384);
        cache.insert(0, &vec![0.0; 384]).unwrap();
        cache.insert(1, &vec![1.0; 384]).unwrap();

        assert!(cache.validate_consistency(384, 2).is_ok());
        assert!(cache
            .validate_consistency(256, 2)
            .unwrap_err()
            .to_string()
            .contains("dimension mismatch"));
        assert!(cache
            .validate_consistency(384, 5)
            .unwrap_err()
            .to_string()
            .contains("count mismatch"));
    }

    #[test]
    fn save_and_load_empty_sparse_and_large_caches() {
        let dir = tempfile::tempdir().unwrap();

        // Empty cache round-trips and matches wire format.
        let empty_path = dir.path().join("empty.bin");
        let empty = EmbeddingCache::new(384);
        empty.save_to(&empty_path).unwrap();
        assert_eq!(std::fs::read(&empty_path).unwrap(), reference_bytes(&empty));
        let loaded_empty = EmbeddingCache::load_from(&empty_path).unwrap();
        assert!(loaded_empty.is_empty());
        assert_eq!(loaded_empty.dimension(), 384);

        // Small sparse cache.
        let sparse_path = dir.path().join("sparse.bin");
        let mut sparse = EmbeddingCache::new(4);
        sparse.insert(0, &[1.0, 2.0, 3.0, 4.0]).unwrap();
        sparse.insert(2, &[5.0, 6.0, 7.0, 8.0]).unwrap();
        sparse.save_to(&sparse_path).unwrap();
        let loaded_sparse = EmbeddingCache::load_from(&sparse_path).unwrap();
        assert_eq!((loaded_sparse.dimension(), loaded_sparse.len()), (4, 2));
        assert_eq!(loaded_sparse.get(0).unwrap(), &[1.0, 2.0, 3.0, 4.0]);
        assert_eq!(loaded_sparse.get(2).unwrap(), &[5.0, 6.0, 7.0, 8.0]);
        assert!(loaded_sparse.get(1).is_none());

        // 100 x 384 dense cache.
        let large_path = dir.path().join("large.bin");
        let mut large = EmbeddingCache::new(384);
        for i in 0..100 {
            let emb: Vec<f32> = (0..384).map(|j| (i * 384 + j) as f32).collect();
            large.insert(i, &emb).unwrap();
        }
        large.save_to(&large_path).unwrap();
        let loaded_large = EmbeddingCache::load_from(&large_path).unwrap();
        assert_eq!((loaded_large.dimension(), loaded_large.len()), (384, 100));
        for i in 0..100 {
            let expected: Vec<f32> = (0..384).map(|j| (i * 384 + j) as f32).collect();
            assert_eq!(loaded_large.get(i).unwrap(), &expected[..]);
        }
    }

    #[test]
    fn saved_bytes_match_wire_format_and_load_back_exactly() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("embeddings.bin");
        let cache = large_sparse_cache();
        cache.save_to(&path).unwrap();

        assert_eq!(std::fs::read(&path).unwrap(), reference_bytes(&cache));
        let loaded = EmbeddingCache::load_from(&path).unwrap();
        assert_eq!(loaded.len(), cache.len());
        assert_eq!(loaded.next_id(), cache.next_id());
        assert_eq!(loaded.valid_ids, cache.valid_ids);
        assert_eq!(loaded.embeddings, cache.embeddings);
    }

    #[test]
    fn load_rejects_corrupted_header_data_and_truncation() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("small.bin");
        let mut small = EmbeddingCache::new(4);
        small.insert(0, &[1.0, 2.0, 3.0, 4.0]).unwrap();
        small.save_to(&path).unwrap();
        let valid = std::fs::read(&path).unwrap();

        // Corrupt magic, version, header CRC, and payload data CRC.
        type Mutation<'a> = (&'a str, fn(&mut Vec<u8>), &'a str);
        let mutations: &[Mutation<'_>] = &[
            ("magic", |b| *b = b"WRONG".to_vec(), "magic"),
            ("version", |b| b[4] = 99, "version"),
            ("header_crc", |b| b[20] ^= 0xFF, "header CRC"),
            ("data_crc", |b| b[HEADER_LEN + 1] ^= 0xFF, "data CRC"),
        ];
        for (label, mutate, needle) in mutations {
            let mut bytes = valid.clone();
            mutate(&mut bytes);
            std::fs::write(&path, &bytes).unwrap();
            let err = EmbeddingCache::load_from(&path).unwrap_err().to_string();
            assert!(err.contains(needle), "{label}: got {err}");
        }

        // Large file: half truncation and late-byte corruption both fail.
        let large_path = dir.path().join("large.bin");
        large_sparse_cache().save_to(&large_path).unwrap();
        let large_bytes = std::fs::read(&large_path).unwrap();

        std::fs::write(&large_path, &large_bytes[..large_bytes.len() / 2]).unwrap();
        assert!(EmbeddingCache::load_from(&large_path).is_err());

        let mut flipped = large_bytes;
        let late = flipped.len() - 1000;
        flipped[late] ^= 0xFF;
        std::fs::write(&large_path, &flipped).unwrap();
        let err = EmbeddingCache::load_from(&large_path)
            .unwrap_err()
            .to_string();
        assert!(err.contains("data CRC"), "got {err}");
    }

    #[test]
    fn header_reader_takes_the_header_and_no_vector_data() {
        let bytes = reference_bytes(&large_sparse_cache());
        assert!(bytes.len() > 100 * HEADER_LEN);
        let mut reader = CountingReader {
            inner: std::io::Cursor::new(bytes),
            bytes_read: 0,
        };
        let header = read_header(&mut reader).unwrap();
        assert_eq!(header.dimension, 384);
        assert_eq!(reader.bytes_read, HEADER_LEN);
    }

    #[test]
    fn read_dimension_succeeds_with_damaged_body_and_rejects_bad_header() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("embeddings.bin");
        large_sparse_cache().save_to(&path).unwrap();
        assert_eq!(EmbeddingCache::read_dimension(&path).unwrap(), 384);
        let bytes = std::fs::read(&path).unwrap();

        // Body corruption or body truncation fails load_from but still yields dimension.
        let mut corrupt = bytes.clone();
        let last = corrupt.len() - 1;
        corrupt[last] ^= 0xFF;
        std::fs::write(&path, &corrupt).unwrap();
        assert!(EmbeddingCache::load_from(&path).is_err());
        assert_eq!(EmbeddingCache::read_dimension(&path).unwrap(), 384);

        std::fs::write(&path, &bytes[..HEADER_LEN + 5]).unwrap();
        assert!(EmbeddingCache::load_from(&path).is_err());
        assert_eq!(EmbeddingCache::read_dimension(&path).unwrap(), 384);

        // Header faults (magic, version, header CRC, truncated header, missing file) fail.
        for (offset, expected) in [(0, "magic"), (4, "version"), (8, "header CRC")] {
            let mut bad = bytes.clone();
            bad[offset] ^= 0xFF;
            std::fs::write(&path, &bad).unwrap();
            let err = EmbeddingCache::read_dimension(&path)
                .unwrap_err()
                .to_string();
            assert!(err.contains(expected), "{expected}: got {err}");
        }
        std::fs::write(&path, &bytes[..10]).unwrap();
        assert!(EmbeddingCache::read_dimension(&path).is_err());
        std::fs::remove_file(&path).unwrap();
        assert!(EmbeddingCache::read_dimension(&path).is_err());
    }
}
