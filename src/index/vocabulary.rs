//! Vocabulary: the bidirectional mapping between terms (strings) and the
//! compact integer term IDs used everywhere else in the index for speed
//! and memory efficiency.
//!
//! Terms live in one shared buffer. Reading goes through an ID list sorted by
//! term, which gives exact lookups and prefix ranges by binary search and
//! needs no per-term work at load time. The hash map used for fast inserts is
//! only built once something is actually being indexed.

use crate::index::compact::Blob;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::OnceLock;

/// A unique identifier assigned to each distinct term in the vocabulary.
pub type TermId = u32;

/// Bidirectional term <-> ID mapping.
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(into = "Stored", try_from = "Stored")]
pub struct Vocabulary {
    /// Every term, concatenated in ID order.
    text: String,
    /// `ends[id]` is where term `id` stops in `text`.
    ends: Vec<u32>,
    /// Term IDs ordered by term; rebuilt after an insert.
    sorted: OnceLock<Vec<TermId>>,
    /// Only present while terms are being added.
    ids: Option<HashMap<Box<str>, TermId>>,
}

/// On-disk form.
#[derive(Serialize, Deserialize)]
struct Stored {
    text: Blob,
    ends: Vec<u32>,
    sorted: Vec<TermId>,
}

impl Clone for Vocabulary {
    fn clone(&self) -> Self {
        Vocabulary {
            text: self.text.clone(),
            ends: self.ends.clone(),
            sorted: self.sorted.clone(),
            ids: None,
        }
    }
}

impl From<Vocabulary> for Stored {
    fn from(vocabulary: Vocabulary) -> Self {
        vocabulary.sorted();
        Stored {
            text: Blob::new(vocabulary.text.into_bytes()),
            ends: vocabulary.ends,
            sorted: vocabulary.sorted.into_inner().unwrap_or_default(),
        }
    }
}

impl TryFrom<Stored> for Vocabulary {
    type Error = &'static str;

    fn try_from(stored: Stored) -> Result<Self, Self::Error> {
        let text = String::from_utf8(stored.text.to_vec()).map_err(|_| "vocabulary is not UTF-8")?;
        let count = stored.ends.len();
        let ordered = stored.ends.windows(2).all(|pair| pair[0] <= pair[1]);
        let on_boundaries = stored.ends.iter().all(|&end| text.is_char_boundary(end as usize));
        if !ordered || !on_boundaries {
            return Err("vocabulary offsets are invalid");
        }
        if stored.sorted.len() != count || stored.sorted.iter().any(|&id| id as usize >= count) {
            return Err("vocabulary order is invalid");
        }
        Ok(Vocabulary {
            text,
            ends: stored.ends,
            sorted: OnceLock::from(stored.sorted),
            ids: None,
        })
    }
}

impl Vocabulary {
    /// Creates an empty vocabulary.
    pub fn new() -> Self {
        Vocabulary::default()
    }

    /// Returns the ID for `term`, allocating a new one if it has not been
    /// seen before.
    pub fn get_or_insert(&mut self, term: &str) -> TermId {
        if self.ids.is_none() {
            self.ids = Some(self.iter().map(|(term, id)| (term.into(), id)).collect());
        }
        let ids = self.ids.as_mut().expect("initialized above");
        if let Some(&id) = ids.get(term) {
            return id;
        }
        let id = self.ends.len() as TermId;
        ids.insert(term.into(), id);
        self.text.push_str(term);
        self.ends
            .push(u32::try_from(self.text.len()).expect("vocabulary text exceeds 4 GiB"));
        self.sorted = OnceLock::new();
        id
    }

    /// Looks up the ID for `term` without inserting it.
    pub fn get(&self, term: &str) -> Option<TermId> {
        if let Some(ids) = &self.ids {
            return ids.get(term).copied();
        }
        let sorted = self.sorted();
        sorted
            .binary_search_by(|&id| self.term(id).cmp(term))
            .ok()
            .map(|at| sorted[at])
    }

    /// Resolves a term ID back to its string form.
    pub fn term_for_id(&self, id: TermId) -> Option<&str> {
        ((id as usize) < self.ends.len()).then(|| self.term(id))
    }

    fn term(&self, id: TermId) -> &str {
        let id = id as usize;
        let start = if id == 0 { 0 } else { self.ends[id - 1] };
        &self.text[start as usize..self.ends[id] as usize]
    }

    /// Every term ID, ordered alphabetically by term.
    pub fn sorted(&self) -> &[TermId] {
        self.sorted.get_or_init(|| {
            let mut ids: Vec<TermId> = (0..self.ends.len() as TermId).collect();
            ids.sort_unstable_by(|&a, &b| self.term(a).cmp(self.term(b)));
            ids
        })
    }

    /// IDs of every term starting with `prefix`, ordered by term.
    pub fn with_prefix(&self, prefix: &str) -> &[TermId] {
        let sorted = self.sorted();
        let from = sorted.partition_point(|&id| self.term(id) < prefix);
        let matching = sorted[from..].partition_point(|&id| self.term(id).starts_with(prefix));
        &sorted[from..from + matching]
    }

    /// Number of distinct terms in the vocabulary.
    pub fn len(&self) -> usize {
        self.ends.len()
    }

    /// Returns `true` if the vocabulary contains no terms.
    pub fn is_empty(&self) -> bool {
        self.ends.is_empty()
    }

    /// Iterates over every term in the vocabulary, in ID order.
    pub fn iter(&self) -> impl Iterator<Item = (&str, TermId)> {
        (0..self.ends.len() as TermId).map(|id| (self.term(id), id))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reuses_ids_for_repeated_terms() {
        let mut vocab = Vocabulary::new();
        let a = vocab.get_or_insert("rust");
        let b = vocab.get_or_insert("parser");
        let c = vocab.get_or_insert("rust");
        assert_eq!(a, c);
        assert_ne!(a, b);
        assert_eq!(vocab.term_for_id(a), Some("rust"));
        assert_eq!(vocab.term_for_id(99), None);
    }

    #[test]
    fn a_reloaded_vocabulary_answers_the_same_and_accepts_new_terms() {
        let mut vocab = Vocabulary::new();
        for term in ["rust", "parser", "rusty", "élan", "ru"] {
            vocab.get_or_insert(term);
        }
        let bytes = bincode::serialize(&vocab).unwrap();
        let mut loaded: Vocabulary = bincode::deserialize(&bytes).unwrap();
        for (term, id) in vocab.iter() {
            assert_eq!(loaded.get(term), Some(id));
        }
        assert_eq!(loaded.get("missing"), None);
        assert_eq!(loaded.get_or_insert("rusty"), 2);
        assert_eq!(loaded.get_or_insert("new"), 5);
        assert_eq!(loaded.get("new"), Some(5));
    }

    #[test]
    fn prefix_lookup_returns_exactly_the_matching_terms() {
        let mut vocab = Vocabulary::new();
        for term in ["rust", "ruby", "rusty", "rut", "zebra", "rus"] {
            vocab.get_or_insert(term);
        }
        let terms = |prefix| -> Vec<&str> {
            vocab.with_prefix(prefix).iter().map(|&id| vocab.term_for_id(id).unwrap()).collect()
        };
        assert_eq!(terms("rus"), vec!["rus", "rust", "rusty"]);
        assert_eq!(terms("").len(), 6);
        assert!(terms("x").is_empty());
    }
}
