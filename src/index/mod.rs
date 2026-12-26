//! The Nexus index: the combination of a [`Vocabulary`], an
//! [`InvertedIndex`], and a [`DocumentStore`] that together answer "which
//! documents contain this term" and "what do I know about this document".

pub mod compact;
pub mod inverted;
pub mod posting;
pub mod prepare;
pub mod store;
pub mod vocabulary;

use crate::dedup::DuplicateIndex;
use crate::document::{DocId, Document};
use crate::index::compact::Lazy;
use crate::index::inverted::InvertedIndex;
use crate::index::prepare::PreparedDocument;
use crate::index::store::DocumentStore;
use crate::index::vocabulary::Vocabulary;
use crate::vector::VectorIndex;
use crate::webdoc::WebMetaStore;
use log::debug;
use serde::{Deserialize, Serialize};
use std::path::Path;

/// The current on-disk format version. Bumped whenever the serialized
/// layout of [`Index`] changes in an incompatible way.
///
/// v2 added `web`, the per-page crawl/link-graph metadata store, and
/// `duplicates`, the near-duplicate detection index, to support web
/// crawling. v3 added `vectors`, the per-document lexical hashing-trick
/// vector used for hybrid BM25 + vector re-ranking. v4 stores the same
/// information compactly (packed postings, lazily decoded sections); v3
/// files are still readable and are upgraded the next time the index is
/// saved. Files older than v3 need `nexus rebuild`.
pub const INDEX_FORMAT_VERSION: u32 = 4;

/// The complete, persistable search index.
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Index {
    /// Term <-> ID mapping.
    pub vocabulary: Vocabulary,
    /// Term ID -> posting list mapping.
    pub inverted: InvertedIndex,
    /// Document ID -> metadata mapping.
    pub store: DocumentStore,
    /// Crawl and link-graph metadata for documents sourced from the web
    /// (empty/unused for purely filesystem-indexed documents).
    pub web: WebMetaStore,
    /// Near-duplicate / exact-duplicate detection index, consulted while
    /// crawling so mirrors and boilerplate-only-differs pages don't get
    /// indexed twice.
    pub duplicates: Lazy<DuplicateIndex>,
    /// Per-document lexical hashing-trick vectors, used to complement
    /// BM25 with a second, differently-shaped similarity signal (see
    /// `crate::vector`'s module doc comment for exactly what this is —
    /// and isn't).
    pub vectors: Lazy<VectorIndex>,
    /// Per-chunk vectors for documents long enough that a single
    /// whole-document vector would blur together unrelated sections
    /// (see `crate::vector::ChunkVectorIndex`'s doc comment). Only
    /// populated for documents over `ChunkConfig::default().max_words`;
    /// most documents never get an entry here, only `vectors` above.
    pub chunk_vectors: Lazy<crate::vector::ChunkVectorIndex>,
    /// Entity mentions extracted from every indexed document's content,
    /// linked by co-occurrence — see `crate::graph`'s module doc comment
    /// for exactly what "entity extraction" means here (rule-based, not
    /// a trained NER model). Populated incrementally at index time by
    /// `index_document`, the same as `vectors`/`chunk_vectors` above.
    pub graph: Lazy<crate::graph::GraphBuilder>,
}

impl Index {
    /// Creates a new, empty index.
    pub fn new() -> Self {
        Index::default()
    }

    /// Analyzes and indexes a single document. If its path is already
    /// indexed, the previous version is replaced.
    ///
    /// To index many documents, run [`PreparedDocument::new`] in parallel and
    /// pass the results to [`Index::commit`]; this is the two in sequence.
    pub fn index_document(&mut self, document: Document) -> DocId {
        self.commit(PreparedDocument::new(document))
    }

    /// Adds an analyzed document to the index, replacing any document
    /// previously indexed under the same path.
    pub fn commit(&mut self, document: PreparedDocument) -> DocId {
        if let Some(existing_id) = self.store.id_for_path(&document.metadata.path) {
            // Also retracts the old version's graph mentions, so they do not
            // pile up across edits of the same file.
            self.remove_document(existing_id);
        }

        let doc_id = self.store.allocate_id();
        let mut start = 0;
        for (term, end) in &document.terms {
            let term_id = self.vocabulary.get_or_insert(term);
            let positions = &document.positions[start as usize..*end as usize];
            self.inverted.add_postings(term_id, doc_id, positions);
            start = *end;
        }
        self.inverted.finish_document(document.metadata.token_count);
        self.duplicates
            .insert(doc_id, document.content_hash, document.simhash);
        if !document.vector.0.is_empty() {
            self.vectors.set(doc_id, document.vector);
        }
        if !document.chunks.is_empty() {
            self.chunk_vectors.set(doc_id, document.chunks);
        }
        self.graph.ingest_entities(
            &doc_id.to_string(),
            document.entities,
            document.metadata.modified_unix,
        );
        debug!("indexed document {} -> {:?}", doc_id, document.metadata.path);
        self.store.insert(doc_id, document.metadata);
        doc_id
    }

    /// Removes a document (by ID) from the inverted index and document
    /// store. Vocabulary entries are intentionally left in place: removing
    /// terms would require a full posting-list scan to know if they are
    /// still referenced elsewhere, which is unnecessary overhead for a
    /// single deletion. A `rebuild` compacts the vocabulary if desired.
    pub fn remove_document(&mut self, doc_id: DocId) -> bool {
        if let Some(meta) = self.store.remove(doc_id) {
            debug!(
                "removing document {} ({:?})",
                doc_id, meta.path
            );
            self.inverted.remove_document(doc_id, meta.token_count);
            self.web.remove(doc_id);
            self.duplicates.remove(doc_id);
            self.vectors.remove(doc_id);
            self.chunk_vectors.remove(doc_id);
            self.graph.remove_source(&doc_id.to_string());
            true
        } else {
            false
        }
    }

    /// Removes whatever document currently lives at `path`, if any.
    /// Returns `true` if a document was found and removed.
    pub fn remove_by_path(&mut self, path: &Path) -> bool {
        if let Some(id) = self.store.id_for_path(path) {
            debug!("removing by path {:?} (doc_id {})", path, id);
            self.remove_document(id)
        } else {
            false
        }
    }

    /// Total number of documents currently indexed.
    pub fn document_count(&self) -> usize {
        self.store.len()
    }
}
