//! Persistent binary storage for the index.
//!
//! The on-disk format is: a fixed 4-byte magic number, a 4-byte format
//! version, a 4-byte CRC32 checksum of the payload, an 8-byte payload
//! length, and then the bincode-serialized [`Index`] payload itself.
//! Storing the checksum and length up front lets [`load`] detect
//! truncation or corruption before attempting to deserialize, producing a
//! clear error instead of a confusing panic deep inside bincode.

pub mod content_cache;
mod v3;

use crate::error::{NexusError, Result};
use crate::index::compact::Blob;
use crate::index::{Index, INDEX_FORMAT_VERSION};
use log::{debug, info, warn};
use std::io::{Read, Write};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

/// Magic bytes identifying a Nexus index file ("NXI\0").
const MAGIC: [u8; 4] = [0x4E, 0x58, 0x49, 0x00];
const HEADER_LEN: u64 = 20;

static INDEX_SAVE_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Serializes `index` and writes it to `path`, creating parent directories
/// as needed. Writes to a temporary file first and renames it into place so
/// a crash mid-write cannot corrupt a previously-good index.
pub fn save(index: &Index, path: &Path) -> Result<()> {
    info!("saving index to {}", path.display());
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent).map_err(|e| NexusError::io(parent, e))?;

    let payload = bincode::serialize(index).map_err(NexusError::Serialize)?;
    let checksum = crc32fast::hash(&payload);
    debug!("payload checksum: {:#010x}", checksum);

    let file_name = path.file_name().ok_or_else(|| {
        NexusError::Other(format!("index path has no file name: {}", path.display()))
    })?;
    let mut attempts = 0u8;
    let (tmp_path, mut file) = loop {
        let suffix = INDEX_SAVE_COUNTER.fetch_add(1, Ordering::Relaxed);
        let candidate = parent.join(format!(
            ".{}.{}.{}.tmp",
            file_name.to_string_lossy(),
            std::process::id(),
            suffix
        ));
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(file) => break (candidate, file),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists && attempts < 32 => {
                attempts += 1;
            }
            Err(error) => return Err(NexusError::io(candidate, error)),
        }
    };
    if let Ok(metadata) = std::fs::metadata(path) {
        if let Err(error) = file.set_permissions(metadata.permissions()) {
            drop(file);
            let _ = std::fs::remove_file(&tmp_path);
            return Err(NexusError::io(&tmp_path, error));
        }
    }
    let write_result = (|| {
        file.write_all(&MAGIC)
            .map_err(|e| NexusError::io(&tmp_path, e))?;
        file.write_all(&INDEX_FORMAT_VERSION.to_le_bytes())
            .map_err(|e| NexusError::io(&tmp_path, e))?;
        file.write_all(&checksum.to_le_bytes())
            .map_err(|e| NexusError::io(&tmp_path, e))?;
        file.write_all(&(payload.len() as u64).to_le_bytes())
            .map_err(|e| NexusError::io(&tmp_path, e))?;
        file.write_all(&payload)
            .map_err(|e| NexusError::io(&tmp_path, e))?;
        file.sync_all().map_err(|e| NexusError::io(&tmp_path, e))
    })();
    if let Err(error) = write_result {
        drop(file);
        let _ = std::fs::remove_file(&tmp_path);
        return Err(error);
    }
    drop(file);
    if let Err(error) = std::fs::rename(&tmp_path, path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(NexusError::io(path, error));
    }
    info!("index saved to {}", path.display());
    Ok(())
}

/// Loads and validates an index from `path`, returning
/// [`NexusError::CorruptIndex`] if the magic number, version, checksum, or
/// declared length do not match what is actually on disk.
pub fn load(path: &Path) -> Result<Index> {
    load_from(path, false)
}

/// Like [`load`], but leaves most of the index on disk, where the system
/// reads the parts that searches need. For servers with little memory whose
/// index does not change while they run. Reading all of it to compare its
/// checksum would defeat the purpose; `nexus stats` does that beforehand.
pub fn load_from_disk(path: &Path) -> Result<Index> {
    load_from(path, true)
}

fn load_from(path: &Path, from_disk: bool) -> Result<Index> {
    info!("loading index from {}", path.display());
    let mut file = std::fs::File::open(path).map_err(|e| NexusError::io(path, e))?;

    let mut magic = [0u8; 4];
    file.read_exact(&mut magic)
        .map_err(|e| NexusError::io(path, e))?;
    if magic != MAGIC {
        return Err(NexusError::CorruptIndex(
            "invalid magic number: not a Nexus index file".to_string(),
        ));
    }

    let mut version_bytes = [0u8; 4];
    file.read_exact(&mut version_bytes)
        .map_err(|e| NexusError::io(path, e))?;
    let version = u32::from_le_bytes(version_bytes);
    if version != INDEX_FORMAT_VERSION && version != 3 {
        return Err(NexusError::CorruptIndex(format!(
            "index format version {} is not supported (expected {})",
            version, INDEX_FORMAT_VERSION
        )));
    }

    let mut checksum_bytes = [0u8; 4];
    file.read_exact(&mut checksum_bytes)
        .map_err(|e| NexusError::io(path, e))?;
    let expected_checksum = u32::from_le_bytes(checksum_bytes);
    debug!("expected checksum: {:#010x}", expected_checksum);

    let mut len_bytes = [0u8; 8];
    file.read_exact(&mut len_bytes)
        .map_err(|e| NexusError::io(path, e))?;
    let payload_len = u64::from_le_bytes(len_bytes);

    let file_len = file.metadata().map_err(|e| NexusError::io(path, e))?.len();
    if file_len < HEADER_LEN {
        return Err(NexusError::CorruptIndex(
            "file shorter than index header".to_string(),
        ));
    }
    let remaining_len = file_len - HEADER_LEN;
    if payload_len != remaining_len || payload_len > usize::MAX as u64 {
        return Err(NexusError::CorruptIndex(format!(
            "declared payload length {payload_len} does not match available payload bytes {remaining_len}",
        )));
    }
    #[cfg(not(target_arch = "wasm32"))]
    if from_disk && version == INDEX_FORMAT_VERSION {
        // SAFETY: Nexus never changes an index file, but puts a new one in its
        // place, and whoever hosts it is told not to either.
        let map = unsafe { memmap2::MmapOptions::new().map(&file) }.map_err(|e| NexusError::io(path, e))?;
        let payload = Blob::from_file(map).part(HEADER_LEN as usize..file_len as usize);
        let mut index: Index = payload.unwrap_or_default().decode().map_err(NexusError::Deserialize)?;
        index.web.forget_links();
        return Ok(index);
    }
    let mut payload = vec![0u8; payload_len as usize];
    file.read_exact(&mut payload).map_err(|_| {
        NexusError::CorruptIndex("payload shorter than declared length".to_string())
    })?;

    let actual_checksum = crc32fast::hash(&payload);
    debug!("actual checksum: {:#010x}", actual_checksum);
    if actual_checksum != expected_checksum {
        return Err(NexusError::CorruptIndex(format!(
            "checksum mismatch: expected {:#010x}, got {:#010x}",
            expected_checksum, actual_checksum
        )));
    }

    if version == 3 {
        info!("upgrading index from format v3; the next save writes v{INDEX_FORMAT_VERSION}");
        return v3::decode(&payload).map_err(NexusError::Deserialize);
    }
    Blob::new(payload).decode().map_err(NexusError::Deserialize)
}

/// Decodes a bare payload with no file header, as the browser build keeps in
/// IndexedDB. There is no version number there, so the current format is
/// tried first and v3 second.
pub fn decode_payload(payload: &[u8]) -> Result<Index> {
    bincode::deserialize(payload)
        .or_else(|error| v3::decode(payload).map_err(|_| error))
        .map_err(NexusError::Deserialize)
}

/// Returns `true` if an index file already exists at `path`.
pub fn exists(path: &Path) -> bool {
    let exists = path.exists();
    if !exists {
        warn!("index file does not exist: {}", path.display());
    }
    exists
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::document::{Document, DocumentMetadata};
    use std::path::PathBuf;

    fn unique_test_dir(label: &str) -> PathBuf {
        let suffix = INDEX_SAVE_COUNTER.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!("nexus-storage-{label}-{}-{suffix}", std::process::id()))
    }

    #[test]
    fn round_trips_an_index() {
        let mut index = Index::new();
        let doc = Document {
            metadata: DocumentMetadata {
                path: PathBuf::from("/tmp/example.txt"),
                file_name: "example.txt".to_string(),
                extension: "txt".to_string(),
                size_bytes: 42,
                modified_unix: 0,
                token_count: 0,
                acl: crate::entity::Acl::public(),
            },
            content: "rust search engine".to_string(),
        };
        index.index_document(doc);

        let dir = unique_test_dir("round-trip");
        let path = dir.join("index.nxi");
        save(&index, &path).unwrap();
        let loaded = load(&path).unwrap();
        assert_eq!(loaded.document_count(), 1);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn upgrades_a_v3_file_without_losing_anything() {
        let payload = v3::sample_payload();
        let mut file = MAGIC.to_vec();
        file.extend(3u32.to_le_bytes());
        file.extend(crc32fast::hash(&payload).to_le_bytes());
        file.extend((payload.len() as u64).to_le_bytes());
        file.extend(&payload);
        let dir = unique_test_dir("v3");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("index.nxi");
        std::fs::write(&path, file).unwrap();

        let check = |index: &Index| {
            let found = |query: &str| -> Vec<u32> {
                let query = crate::query::parse(query).unwrap();
                let config = crate::config::RankingConfig::default();
                let mode = crate::search::SearchMode::Local;
                let outcome = crate::search::search(index, &query, &config, 0, 10, None, mode, None);
                let mut ids: Vec<u32> = outcome.results.iter().map(|r| r.doc_id).collect();
                ids.sort_unstable();
                ids
            };
            assert_eq!(index.document_count(), 2);
            assert_eq!(found("rust"), vec![0, 4]);
            assert_eq!(found("\"rust engine\""), vec![4]);
            assert_eq!(found("@person:sarah"), vec![0, 4]);
            assert_eq!(index.inverted.average_document_length(), 2.0);
            assert_eq!(index.duplicates.find_duplicate("rust parser"), Some(0));
            assert_eq!(index.graph.related_to("Sarah Chen", 5), vec![("John Smith".to_string(), 2)]);
            assert_eq!(index.store.id_bound(), 9);
        };
        let upgraded = load(&path).unwrap();
        check(&upgraded);
        save(&upgraded, &path).unwrap();
        assert_eq!(std::fs::read(&path).unwrap()[4], INDEX_FORMAT_VERSION as u8);
        check(&load(&path).unwrap());
        check(&decode_payload(&payload).unwrap());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn detects_corruption() {
        let mut index = Index::new();
        index.vocabulary.get_or_insert("test");
        let dir = unique_test_dir("corrupt");
        let path = dir.join("index.nxi");
        save(&index, &path).unwrap();

        // Flip a byte in the middle of the file to corrupt the payload.
        let mut bytes = std::fs::read(&path).unwrap();
        let mid = bytes.len() / 2;
        bytes[mid] ^= 0xFF;
        std::fs::write(&path, &bytes).unwrap();

        let result = load(&path);
        assert!(matches!(result, Err(NexusError::CorruptIndex(_))));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn rejects_impossible_declared_payload_length_before_allocating() {
        let mut index = Index::new();
        index.vocabulary.get_or_insert("test");
        let dir = unique_test_dir("declared-length");
        let path = dir.join("index.nxi");
        save(&index, &path).unwrap();

        let mut bytes = std::fs::read(&path).unwrap();
        bytes[12..20].copy_from_slice(&u64::MAX.to_le_bytes());
        std::fs::write(&path, &bytes).unwrap();

        assert!(matches!(load(&path), Err(NexusError::CorruptIndex(_))));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn concurrent_saves_leave_one_complete_index_without_temp_files() {
        let mut first = Index::new();
        first.vocabulary.get_or_insert("first");
        let mut second = Index::new();
        second.vocabulary.get_or_insert("second");
        let dir = unique_test_dir("concurrent-save");
        let path = dir.join("index.nxi");

        std::thread::scope(|scope| {
            let first_path = path.clone();
            scope.spawn(move || save(&first, &first_path).unwrap());
            let second_path = path.clone();
            scope.spawn(move || save(&second, &second_path).unwrap());
        });

        let loaded = load(&path).unwrap();
        assert_eq!(loaded.vocabulary.len(), 1);
        let terms: Vec<_> = loaded.vocabulary.iter().map(|(term, _)| term).collect();
        assert!(terms == vec!["first"] || terms == vec!["second"]);
        let entries: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(entries, vec![std::ffi::OsString::from("index.nxi")]);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
