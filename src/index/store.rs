//! Document store: `DocId -> DocumentMetadata`, plus the reverse path
//! lookup needed for incremental re-indexing and deletion.

use log::{debug, trace};

use crate::document::{DocId, DocumentMetadata};
use serde::{Deserialize, Serialize};
use crate::index::compact::DocMap;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

/// One document's metadata plus lowercase copies of its name and path, which
/// ranking compares against every query term. The copies are derived on first
/// use and never written to disk.
#[derive(Debug, Serialize, Deserialize)]
struct StoredDocument {
    metadata: DocumentMetadata,
    #[serde(skip)]
    lowercase: OnceLock<(Box<str>, Box<str>)>,
}

/// Stores metadata for every indexed document and provides fast lookups by
/// ID or by path.
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct DocumentStore {
    /// Boxed, as up to half of the slots of a map are empty.
    documents: DocMap<Box<StoredDocument>>,
    next_id: DocId,
    /// Reverse lookup, derived from `documents` when first needed.
    #[serde(skip)]
    path_to_id: OnceLock<HashMap<PathBuf, DocId>>,
}

impl DocumentStore {
    /// Creates an empty document store.
    pub fn new() -> Self {
        DocumentStore::default()
    }

    fn paths(&self) -> &HashMap<PathBuf, DocId> {
        self.path_to_id.get_or_init(|| {
            self.iter().map(|(id, meta)| (meta.path.clone(), id)).collect()
        })
    }

    fn paths_mut(&mut self) -> &mut HashMap<PathBuf, DocId> {
        self.paths();
        self.path_to_id.get_mut().expect("initialized above")
    }

    /// Allocates a fresh document ID. IDs only ever increase.
    pub fn allocate_id(&mut self) -> DocId {
        let id = self.next_id;
        self.next_id += 1;
        trace!("allocated doc_id={}", id);
        id
    }

    /// One more than the largest ID handed out so far.
    pub fn id_bound(&self) -> DocId {
        self.next_id
    }

    /// Makes sure IDs below `bound` are never handed out again.
    pub(crate) fn reserve_ids(&mut self, bound: DocId) {
        self.next_id = self.next_id.max(bound);
    }

    /// Inserts or replaces the metadata for `doc_id`.
    pub fn insert(&mut self, doc_id: DocId, metadata: DocumentMetadata) {
        debug!("store insert doc_id={}", doc_id);
        self.paths_mut().insert(metadata.path.clone(), doc_id);
        self.reserve_ids(doc_id + 1);
        self.documents
            .insert(doc_id, Box::new(StoredDocument { metadata, lowercase: OnceLock::new() }));
    }

    /// Removes a document's metadata, returning it if present.
    pub fn remove(&mut self, doc_id: DocId) -> Option<DocumentMetadata> {
        let metadata = self.documents.remove(&doc_id)?.metadata;
        debug!("store remove doc_id={} ({:?})", doc_id, metadata.path);
        self.paths_mut().remove(&metadata.path);
        Some(metadata)
    }

    /// Looks up metadata by document ID.
    pub fn get(&self, doc_id: DocId) -> Option<&DocumentMetadata> {
        self.documents.get(&doc_id).map(|doc| &doc.metadata)
    }

    /// Lowercase `(file name, path)` of a document, for matching query terms.
    pub fn lowercase_names(&self, doc_id: DocId) -> Option<(&str, &str)> {
        let doc = self.documents.get(&doc_id)?;
        let (name, path) = doc.lowercase.get_or_init(|| {
            (
                doc.metadata.file_name.to_lowercase().into(),
                doc.metadata.path.to_string_lossy().to_lowercase().into(),
            )
        });
        Some((name, path))
    }

    /// Looks up the document ID currently assigned to `path`, if any.
    pub fn id_for_path(&self, path: &Path) -> Option<DocId> {
        self.paths().get(path).copied()
    }

    /// Number of documents currently stored.
    pub fn len(&self) -> usize {
        self.documents.len()
    }

    /// Returns `true` if the store holds no documents.
    pub fn is_empty(&self) -> bool {
        self.documents.is_empty()
    }

    /// Iterates over all `(DocId, &DocumentMetadata)` pairs, in no
    /// particular order.
    pub fn iter(&self) -> impl Iterator<Item = (DocId, &DocumentMetadata)> {
        self.documents.iter().map(|(&id, doc)| (id, &doc.metadata))
    }
}
