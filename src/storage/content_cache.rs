//! A simple disk-backed cache mapping [`DocId`] to the extracted plain
//! text of a crawled web page. Local filesystem documents don't need
//! this — their content is just re-read from disk on demand — but a web
//! page's content only exists because we fetched it once, so it has to
//! be cached somewhere for snippet generation and re-indexing to work
//! without re-crawling.

use crate::document::DocId;
use crate::error::{NexusError, Result};
use log::{debug, warn};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};

static CONTENT_CACHE_SAVE_COUNTER: AtomicU64 = AtomicU64::new(0);

/// A directory of `{doc_id}.txt` files holding cached page text, plus
/// `*.pack` files that each hold the text of many pages. Bulk imports write
/// packs, because hundreds of thousands of small files are slow to copy.
#[derive(Debug, Clone)]
pub struct ContentCache {
    dir: PathBuf,
    packs: Arc<OnceLock<Vec<Pack>>>,
}

const PACK_MAGIC: &[u8; 8] = b"NXPACK01";
/// Document ID, offset and length.
const PACK_ENTRY: usize = 4 + 8 + 4;

/// A pack is the texts one after another, then an entry for each in ID
/// order, then where the entries start, then the magic bytes.
#[derive(Debug)]
struct Pack {
    path: PathBuf,
    entries: Vec<(DocId, u64, u32)>,
}

impl Pack {
    fn open(path: PathBuf) -> std::io::Result<Self> {
        let invalid = || std::io::Error::new(std::io::ErrorKind::InvalidData, "not a page pack");
        let mut file = std::fs::File::open(&path)?;
        let length = file.metadata()?.len();
        let mut trailer = [0u8; 16];
        let trailer_at = length.checked_sub(16).ok_or_else(invalid)?;
        file.seek(SeekFrom::Start(trailer_at))?;
        file.read_exact(&mut trailer)?;
        let entries_at = u64::from_le_bytes(trailer[..8].try_into().expect("8 bytes"));
        if &trailer[8..] != PACK_MAGIC || entries_at > trailer_at {
            return Err(invalid());
        }
        file.seek(SeekFrom::Start(entries_at))?;
        let mut bytes = Vec::new();
        file.take(trailer_at - entries_at).read_to_end(&mut bytes)?;
        let entries = bytes
            .chunks_exact(PACK_ENTRY)
            .map(|entry| {
                (
                    DocId::from_le_bytes(entry[..4].try_into().expect("4 bytes")),
                    u64::from_le_bytes(entry[4..12].try_into().expect("8 bytes")),
                    u32::from_le_bytes(entry[12..].try_into().expect("4 bytes")),
                )
            })
            .collect();
        Ok(Pack { path, entries })
    }

    fn load(&self, doc_id: DocId) -> Option<std::io::Result<String>> {
        let at = self.entries.binary_search_by_key(&doc_id, |(id, _, _)| *id).ok()?;
        let (_, offset, length) = self.entries[at];
        let read = || {
            let mut file = std::fs::File::open(&self.path)?;
            file.seek(SeekFrom::Start(offset))?;
            let mut text = String::new();
            file.take(u64::from(length)).read_to_string(&mut text)?;
            Ok(text)
        };
        Some(read())
    }
}

/// Writes a new pack. Nothing is visible until [`PackWriter::finish`].
pub struct PackWriter {
    file: std::io::BufWriter<std::fs::File>,
    temp_path: PathBuf,
    path: PathBuf,
    offset: u64,
    entries: Vec<(DocId, u64, u32)>,
}

impl PackWriter {
    pub fn add(&mut self, doc_id: DocId, text: &str) -> Result<()> {
        self.file.write_all(text.as_bytes()).map_err(|e| NexusError::io(&self.temp_path, e))?;
        self.entries.push((doc_id, self.offset, text.len() as u32));
        self.offset += text.len() as u64;
        Ok(())
    }

    pub fn finish(mut self) -> Result<()> {
        self.entries.sort_unstable();
        let write = |file: &mut std::io::BufWriter<std::fs::File>| {
            for (id, offset, length) in &self.entries {
                file.write_all(&id.to_le_bytes())?;
                file.write_all(&offset.to_le_bytes())?;
                file.write_all(&length.to_le_bytes())?;
            }
            file.write_all(&self.offset.to_le_bytes())?;
            file.write_all(PACK_MAGIC)?;
            file.flush()?;
            file.get_ref().sync_all()
        };
        write(&mut self.file).map_err(|e| NexusError::io(&self.temp_path, e))?;
        drop(self.file);
        std::fs::rename(&self.temp_path, &self.path).map_err(|e| NexusError::io(&self.path, e))
    }
}

impl ContentCache {
    /// Creates a cache rooted at `dir` (created lazily on first write).
    pub fn new(dir: PathBuf) -> Self {
        ContentCache { dir, packs: Arc::default() }
    }

    /// Starts a new pack in this cache.
    pub fn new_pack(&self) -> Result<PackWriter> {
        std::fs::create_dir_all(&self.dir).map_err(|e| NexusError::io(&self.dir, e))?;
        let path = (0..)
            .map(|n| self.dir.join(format!("{n}.pack")))
            .find(|path| !path.exists())
            .expect("some number is free");
        let temp_path = path.with_extension("tmp");
        let file = std::fs::File::create(&temp_path).map_err(|e| NexusError::io(&temp_path, e))?;
        Ok(PackWriter {
            file: std::io::BufWriter::new(file),
            temp_path,
            path,
            offset: 0,
            entries: Vec::new(),
        })
    }

    fn packs(&self) -> &[Pack] {
        self.packs.get_or_init(|| {
            let Ok(files) = std::fs::read_dir(&self.dir) else { return Vec::new() };
            files
                .flatten()
                .map(|file| file.path())
                .filter(|path| path.extension().is_some_and(|extension| extension == "pack"))
                .filter_map(|path| {
                    Pack::open(path.clone())
                        .map_err(|error| warn!("ignoring {}: {error}", path.display()))
                        .ok()
                })
                .collect()
        })
    }

    fn path_for(&self, doc_id: DocId) -> PathBuf {
        self.dir.join(format!("{doc_id}.txt"))
    }

    /// Stores `text` for `doc_id`, overwriting any previous content.
    pub fn store(&self, doc_id: DocId, text: &str) -> Result<()> {
        debug!("storing doc_id={} ({} bytes)", doc_id, text.len());
        std::fs::create_dir_all(&self.dir).map_err(|e| NexusError::io(&self.dir, e))?;
        let path = self.path_for(doc_id);
        let (temp_path, mut file) = loop {
            let suffix = CONTENT_CACHE_SAVE_COUNTER.fetch_add(1, Ordering::Relaxed);
            let candidate = self.dir.join(format!(
                ".{doc_id}.{}.{}.tmp",
                std::process::id(),
                suffix
            ));
            match std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&candidate)
            {
                Ok(file) => break (candidate, file),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(NexusError::io(candidate, error)),
            }
        };
        if let Err(error) = file.write_all(text.as_bytes()).and_then(|_| file.sync_all()) {
            drop(file);
            let _ = std::fs::remove_file(&temp_path);
            return Err(NexusError::io(&temp_path, error));
        }
        drop(file);
        if let Err(error) = std::fs::rename(&temp_path, &path) {
            let _ = std::fs::remove_file(&temp_path);
            return Err(NexusError::io(&path, error));
        }
        Ok(())
    }

    /// Loads cached text for `doc_id`, if present.
    pub fn load(&self, doc_id: DocId) -> Result<String> {
        debug!("loading doc_id={}", doc_id);
        let path = self.path_for(doc_id);
        match std::fs::read_to_string(&path) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let packed = self.packs().iter().find_map(|pack| pack.load(doc_id));
                packed.unwrap_or(Err(error))
            }
            read => read,
        }
        .map_err(|e| NexusError::io(&path, e))
    }

    /// Removes cached text for `doc_id`, if present. Errors from a
    /// missing file are swallowed, since "already gone" is an acceptable
    /// outcome for a cleanup operation.
    pub fn remove(&self, doc_id: DocId) {
        debug!("removing doc_id={}", doc_id);
        let _ = std::fs::remove_file(self.path_for(doc_id));
    }

    /// Root directory this cache stores files under.
    pub fn dir(&self) -> &Path {
        &self.dir
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stores_and_loads_content() {
        let dir =
            std::env::temp_dir().join(format!("nexus-content-cache-test-{}", std::process::id()));
        let cache = ContentCache::new(dir.clone());
        cache.store(42, "hello world").unwrap();
        assert_eq!(cache.load(42).unwrap(), "hello world");
        cache.remove(42);
        assert!(cache.load(42).is_err());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn store_replaces_existing_content_without_temp_files() {
        let dir = std::env::temp_dir().join(format!(
            "nexus-content-cache-atomic-test-{}-{}",
            std::process::id(),
            CONTENT_CACHE_SAVE_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let cache = ContentCache::new(dir.clone());
        cache.store(42, "old content").unwrap();
        cache.store(42, "new content").unwrap();
        assert_eq!(cache.load(42).unwrap(), "new content");
        let entries: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(entries, vec![std::ffi::OsString::from("42.txt")]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn packs_hold_many_pages_and_single_files_win() {
        let dir = std::env::temp_dir().join(format!("nexus-pack-test-{}", std::process::id()));
        let cache = ContentCache::new(dir.clone());
        let mut pack = cache.new_pack().unwrap();
        pack.add(7, "seven é").unwrap();
        pack.add(3, "").unwrap();
        pack.add(5, "five").unwrap();
        pack.finish().unwrap();
        cache.store(5, "newer five").unwrap();
        std::fs::write(dir.join("9.pack"), "damaged").unwrap();
        assert_eq!(cache.load(7).unwrap(), "seven é");
        assert_eq!(cache.load(3).unwrap(), "");
        assert_eq!(cache.load(5).unwrap(), "newer five");
        assert!(cache.load(4).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
