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
use std::sync::OnceLock;

/// Maps term IDs to their posting lists.
#[derive(Debug, Default)]
pub struct InvertedIndex {
    /// Indexed by [`TermId`], which the vocabulary assigns sequentially.
    /// Lists of the loaded index file are looked up when first needed, as
    /// most of its millions of terms never are.
    postings: Vec<OnceLock<Box<PostingList>>>,
    /// The lists of that file one after the other, and where each one stops.
    loaded: (Blob, Vec<u64>),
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
            self.postings.resize_with(slot + 1, OnceLock::new);
        }
        self.list_mut(slot).insert(doc_id, positions);
    }

    /// The list at `slot` as it is in the loaded file.
    fn from_file(&self, slot: usize) -> PostingList {
        let (bytes, ends) = &self.loaded;
        let start = if slot == 0 { 0 } else { ends.get(slot - 1).map_or(0, |&end| end as usize) };
        let range = ends.get(slot).map(|&end| start..end as usize);
        range.and_then(|range| PostingList::from_packed(bytes.part(range)?)).unwrap_or_default()
    }

    fn list_mut(&mut self, slot: usize) -> &mut PostingList {
        if self.postings[slot].get().is_none() {
            self.postings[slot] = OnceLock::from(Box::new(self.from_file(slot)));
        }
        self.postings[slot].get_mut().expect("initialized above")
    }

    /// Calls `f` with every list, without keeping those not in use.
    fn for_each(&self, mut f: impl FnMut(&PostingList)) {
        for (slot, list) in self.postings.iter().enumerate() {
            match list.get() {
                Some(list) => f(list),
                None => f(&self.from_file(slot)),
            }
        }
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
        for slot in 0..self.postings.len() {
            self.list_mut(slot).remove_document(doc_id);
        }
        self.total_token_count = self
            .total_token_count
            .saturating_sub(u64::from(removed_token_count));
        self.document_count = self.document_count.saturating_sub(1);
    }

    /// Looks up the posting list for a term ID.
    pub fn postings_for(&self, term_id: TermId) -> Option<&PostingList> {
        let slot = term_id as usize;
        Some(self.postings.get(slot)?.get_or_init(|| Box::new(self.from_file(slot))))
    }

    /// Calls `f` with the list for a term ID, without keeping it in memory if
    /// it is not in use. For going through all of them.
    pub fn peek<T>(&self, term_id: TermId, f: impl FnOnce(&PostingList) -> T) -> Option<T> {
        let slot = term_id as usize;
        Some(match self.postings.get(slot)?.get() {
            Some(list) => f(list),
            None => f(&self.from_file(slot)),
        })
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
        let mut count = 0;
        self.for_each(|list| count += list.document_frequency());
        count
    }
}

impl Serialize for InvertedIndex {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut bytes = Vec::new();
        let mut ends = Vec::with_capacity(self.postings.len());
        self.for_each(|list| {
            list.pack_into(&mut bytes);
            ends.push(bytes.len() as u64);
        });
        (Blob::new(bytes), ends, self.total_token_count, self.document_count).serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for InvertedIndex {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let (bytes, ends, total_token_count, document_count) =
            <(Blob, Vec<u64>, u64, u32)>::deserialize(deserializer)?;
        let ordered = ends.windows(2).all(|pair| pair[0] <= pair[1]);
        if !ordered || ends.last().is_some_and(|&end| end > bytes.len() as u64) {
            return Err(serde::de::Error::custom("invalid posting list offsets"));
        }
        let postings = std::iter::repeat_with(OnceLock::new).take(ends.len()).collect();
        Ok(InvertedIndex { postings, loaded: (bytes, ends), total_token_count, document_count })
    }
}
