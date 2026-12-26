//! The inverted index: term ID -> posting list.
//!
//! This is the core data structure that makes full-text search fast. Given
//! a term, it yields every document that contains it, with per-document term
//! frequency and positions ready for ranking and phrase matching.

use crate::document::DocId;
use crate::index::compact::Blob;
use crate::index::posting::PostingList;
use crate::index::vocabulary::TermId;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::sync::Arc;

/// Maps term IDs to their posting lists.
#[derive(Debug, Default)]
pub struct InvertedIndex {
    /// Indexed by [`TermId`], which the vocabulary assigns sequentially.
    postings: Vec<PostingList>,
    /// Running total of tokens indexed across all documents, used for BM25's
    /// average-document-length normalization.
    pub total_token_count: u64,
    /// Number of documents currently indexed.
    pub document_count: u32,
}

impl InvertedIndex {
    /// Creates an empty inverted index.
    pub fn new() -> Self {
        InvertedIndex::default()
    }

    /// Records every occurrence of `term_id` in `doc_id`.
    pub fn add_postings(&mut self, term_id: TermId, doc_id: DocId, positions: &[u32]) {
        let slot = term_id as usize;
        if slot >= self.postings.len() {
            self.postings.resize_with(slot + 1, PostingList::new);
        }
        self.postings[slot].insert(doc_id, positions);
    }

    /// Accounts for a document whose postings were added.
    pub fn finish_document(&mut self, token_count: u32) {
        self.total_token_count += u64::from(token_count);
        self.document_count += 1;
    }

    /// Removes every posting for `doc_id` from every term's posting list.
    /// Used for incremental re-indexing (delete-then-reinsert) and file
    /// deletions.
    pub fn remove_document(&mut self, doc_id: DocId, removed_token_count: u32) {
        for list in &mut self.postings {
            list.remove_document(doc_id);
        }
        self.total_token_count = self
            .total_token_count
            .saturating_sub(u64::from(removed_token_count));
        self.document_count = self.document_count.saturating_sub(1);
    }

    /// Looks up the posting list for a term ID.
    pub fn postings_for(&self, term_id: TermId) -> Option<&PostingList> {
        self.postings.get(term_id as usize)
    }

    /// Average document length in tokens, used by BM25. Returns 0.0 if the
    /// index is empty.
    pub fn average_document_length(&self) -> f32 {
        if self.document_count == 0 {
            0.0
        } else {
            self.total_token_count as f32 / self.document_count as f32
        }
    }

    /// Total number of postings (term, document) pairs across the whole index.
    pub fn posting_count(&self) -> usize {
        self.postings.iter().map(PostingList::document_frequency).sum()
    }
}

impl Serialize for InvertedIndex {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut bytes = Vec::new();
        let ends: Vec<u64> = self
            .postings
            .iter()
            .map(|list| {
                list.pack_into(&mut bytes);
                bytes.len() as u64
            })
            .collect();
        (Blob(bytes), ends, self.total_token_count, self.document_count).serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for InvertedIndex {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let (bytes, ends, total_token_count, document_count) =
            <(Blob, Vec<u64>, u64, u32)>::deserialize(deserializer)?;
        let bytes = Arc::new(bytes.0);
        let mut start = 0usize;
        let postings = ends
            .into_iter()
            .map(|end| {
                let range = start..end as usize;
                start = range.end;
                PostingList::from_packed(&bytes, range)
            })
            .collect::<Option<Vec<_>>>()
            .ok_or_else(|| serde::de::Error::custom("invalid posting list offsets"))?;
        Ok(InvertedIndex { postings, total_token_count, document_count })
    }
}
