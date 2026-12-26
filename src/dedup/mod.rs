//! Near-duplicate detection.
//!
//! Exact duplicates (byte-identical content, e.g. the same article served
//! from a mirror) are caught with a plain content hash. Near-duplicates
//! (the same article with a different ad banner, a tracking parameter, or
//! minor edits) need something fuzzier: this module builds w-shingles
//! (overlapping windows of tokens) over the extracted text and combines
//! them into a 64-bit SimHash fingerprint, so that two documents whose
//! fingerprints differ in only a handful of bits are almost certainly the
//! same underlying content.

use crate::document::DocId;
use crate::index::compact::DocMap;
use serde::{Deserialize, Serialize};
use std::collections::hash_map::DefaultHasher;
use std::collections::HashMap;
use std::hash::{Hash, Hasher};

/// Number of consecutive tokens per shingle. 4-5 is a common choice: long
/// enough that common short phrases don't dominate, short enough to still
/// catch near-duplicates with localized edits.
const SHINGLE_SIZE: usize = 5;

/// Two fingerprints whose Hamming distance is at or below this threshold
/// are considered near-duplicates.
///
/// Every new page is compared with every known one, so the threshold has to
/// hold up against chance: fingerprints of unrelated pages differ in 32 bits
/// on average, yet one pair in about 3,200 differs in 18 or fewer, which in
/// an index of 700 pages would discard one new page in five. For 6 bits it is
/// less than one pair in a hundred billion, while a copy of an article with a
/// different banner still falls within it.
pub const SIMHASH_DUPLICATE_THRESHOLD: u32 = 6;

/// A 64-bit SimHash fingerprint of a document's content.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SimHash(pub u64);

impl SimHash {
    /// Computes the SimHash of `text`: normalized, tokenized, shingled,
    /// then each shingle's hash is folded into a 64-dimension weighted
    /// vote, which is finally collapsed to a bit pattern.
    pub fn compute(text: &str) -> SimHash {
        let normalized = crate::text::normalize(text);
        let words: Vec<&str> = crate::text::words(&normalized).map(|(_, word)| word).collect();
        SimHash::from_words(&words)
    }

    /// Computes the SimHash of already normalized and tokenized text. Text
    /// shorter than one shingle is treated as a single shingle, so very
    /// short documents still get a usable fingerprint.
    pub fn from_words(words: &[&str]) -> SimHash {
        if words.is_empty() {
            return SimHash(0);
        }
        // Each bit starts one vote per shingle down and gains two for every
        // shingle that sets it, i.e. +1 if set and -1 if not.
        let mut votes = [0i32; 64];
        let mut shingle_count = 0i32;
        for shingle in words.windows(SHINGLE_SIZE.min(words.len())) {
            let hash = hash_shingle(shingle);
            shingle_count += 1;
            for (bit, vote) in votes.iter_mut().enumerate() {
                *vote += ((hash >> bit) & 1) as i32;
            }
        }
        let fingerprint = votes
            .iter()
            .enumerate()
            .filter(|(_, &vote)| 2 * vote > shingle_count)
            .fold(0u64, |bits, (bit, _)| bits | 1 << bit);
        SimHash(fingerprint)
    }

    /// Hamming distance to another fingerprint: the number of differing bits.
    pub fn hamming_distance(&self, other: &SimHash) -> u32 {
        (self.0 ^ other.0).count_ones()
    }

    /// Expresses the fingerprint distance to `other` as a similarity
    /// fraction in `[0.0, 1.0]`, where `1.0` is identical and `0.0` is
    /// maximally different (all 64 bits differ). This is a coarse,
    /// SimHash-specific notion of "percent similar" — useful for a
    /// human-facing threshold like "hide it if it's more than 80% similar
    /// to a result we're already showing" — not a rigorous content-overlap
    /// percentage.
    pub fn similarity(&self, other: &SimHash) -> f32 {
        1.0 - (self.hamming_distance(other) as f32 / 64.0)
    }

    /// `true` if this fingerprint is within [`SIMHASH_DUPLICATE_THRESHOLD`]
    /// bits of `other`.
    pub fn is_near_duplicate_of(&self, other: &SimHash) -> bool {
        self.hamming_distance(other) <= SIMHASH_DUPLICATE_THRESHOLD
    }
}

fn hash_shingle(shingle: &[&str]) -> u64 {
    let mut hasher = DefaultHasher::new();
    for token in shingle {
        token.hash(&mut hasher);
        // Separator so "ab" + "c" doesn't collide with "a" + "bc".
        0xFFu8.hash(&mut hasher);
    }
    hasher.finish()
}

/// A plain hash of the normalized text, used to catch exact duplicates
/// cheaply before falling back to the more expensive SimHash comparison
/// against every other crawled page.
pub fn exact_content_hash(text: &str) -> u64 {
    hash_normalized(&crate::text::normalize(text))
}

/// [`exact_content_hash`] for text that is already normalized.
pub fn hash_normalized(normalized: &str) -> u64 {
    let mut hasher = DefaultHasher::new();
    normalized.hash(&mut hasher);
    hasher.finish()
}

/// Fingerprints of every indexed document, used to check new pages during a
/// crawl against everything seen so far. Registering, removing, and looking
/// up a document are constant-time. A near-duplicate check compares against
/// every stored fingerprint, which is one XOR and popcount each.
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct DuplicateIndex {
    exact: HashMap<u64, DocId>,
    doc_ids: Vec<DocId>,
    fingerprints: Vec<SimHash>,
    content_hashes: Vec<u64>,
    /// Position of each document in the three arrays above.
    slots: DocMap<u32>,
}

impl DuplicateIndex {
    /// Creates an empty duplicate index.
    pub fn new() -> Self {
        DuplicateIndex::default()
    }

    /// Checks whether `text` duplicates (exactly or near-) a
    /// previously-registered document, returning that document's ID if so.
    /// Among several near-duplicates the oldest document wins.
    pub fn find_duplicate(&self, text: &str) -> Option<DocId> {
        if let Some(&doc_id) = self.exact.get(&exact_content_hash(text)) {
            return Some(doc_id);
        }
        let fingerprint = SimHash::compute(text);
        self.fingerprints
            .iter()
            .zip(&self.doc_ids)
            .filter(|(existing, _)| fingerprint.is_near_duplicate_of(existing))
            .map(|(_, &doc_id)| doc_id)
            .min()
    }

    /// Registers `doc_id`'s content so future documents can be checked
    /// against it, replacing whatever was registered for it before.
    pub fn register(&mut self, doc_id: DocId, text: &str) {
        self.insert(doc_id, exact_content_hash(text), SimHash::compute(text));
    }

    /// [`DuplicateIndex::register`] with hashes that were already computed.
    pub fn insert(&mut self, doc_id: DocId, content_hash: u64, fingerprint: SimHash) {
        self.remove(doc_id);
        self.exact.insert(content_hash, doc_id);
        self.slots.insert(doc_id, self.doc_ids.len() as u32);
        self.doc_ids.push(doc_id);
        self.fingerprints.push(fingerprint);
        self.content_hashes.push(content_hash);
    }

    /// Returns the registered fingerprint for `doc_id`, if it has been
    /// registered. Used for cross-source (local vs. web) similarity
    /// comparisons, e.g. by hybrid search mode's dedup step.
    pub fn simhash_of(&self, doc_id: DocId) -> Option<SimHash> {
        let slot = *self.slots.get(&doc_id)?;
        self.fingerprints.get(slot as usize).copied()
    }

    /// Removes a previously-registered document (e.g. on re-crawl/removal).
    pub fn remove(&mut self, doc_id: DocId) {
        let Some(slot) = self.slots.remove(&doc_id) else { return };
        let slot = slot as usize;
        self.doc_ids.swap_remove(slot);
        self.fingerprints.swap_remove(slot);
        let content_hash = self.content_hashes.swap_remove(slot);
        if let Some(&moved) = self.doc_ids.get(slot) {
            self.slots.insert(moved, slot as u32);
        }
        // A later document with identical content may own this entry.
        if self.exact.get(&content_hash) == Some(&doc_id) {
            self.exact.remove(&content_hash);
        }
    }

    /// Number of documents currently registered.
    pub fn len(&self) -> usize {
        self.doc_ids.len()
    }

    /// Returns `true` if no documents are registered.
    pub fn is_empty(&self) -> bool {
        self.doc_ids.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unrelated_pages_are_not_mistaken_for_duplicates_in_a_large_index() {
        // Deterministic pseudo-random articles with nothing in common.
        let mut state = 1u64;
        let mut word = || {
            state = state.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            format!("w{}", (state >> 33) % 5000)
        };
        let prints: Vec<SimHash> = (0..1500)
            .map(|_| SimHash::compute(&(0..80).map(|_| word()).collect::<Vec<_>>().join(" ")))
            .collect();
        for (i, a) in prints.iter().enumerate() {
            assert!(prints[..i].iter().all(|b| !a.is_near_duplicate_of(b)));
        }
    }

    #[test]
    fn a_long_article_with_another_banner_is_still_a_duplicate() {
        let article: String = (0..600).map(|i| format!("word{} ", i * 7919 % 1000)).collect();
        let a = SimHash::compute(&format!("Subscribe now for updates {article}"));
        let b = SimHash::compute(&format!("Holiday sale ends on Friday {article}"));
        assert!(a.is_near_duplicate_of(&b), "{} bits apart", a.hamming_distance(&b));
    }

    #[test]
    fn identical_text_hashes_identically() {
        let a = SimHash::compute("The quick brown fox jumps over the lazy dog");
        let b = SimHash::compute("The quick brown fox jumps over the lazy dog");
        assert_eq!(a, b);
        assert_eq!(a.hamming_distance(&b), 0);
    }

    #[test]
    fn a_short_text_with_a_banner_stays_closer_than_unrelated_text() {
        // Too short to be called a duplicate safely: the banner is a quarter
        // of it. Longer pages are covered by the test above.
        let original = "Rust is a systems programming language that runs blazingly fast, \
             prevents segfaults, and guarantees thread safety. Many developers \
             love its expressive type system and ownership model.";
        let with_ad_banner = "SPONSORED: Buy now! Rust is a systems programming language that \
             runs blazingly fast, prevents segfaults, and guarantees thread \
             safety. Many developers love its expressive type system and \
             ownership model. Click here to subscribe!";

        let a = SimHash::compute(original);
        let b = SimHash::compute(with_ad_banner);
        assert!(a.hamming_distance(&b) < 20, "distance was {}", a.hamming_distance(&b));
    }

    #[test]
    fn unrelated_text_is_not_duplicate() {
        let a = SimHash::compute(
            "Rust is a systems programming language focused on safety and performance.",
        );
        let b = SimHash::compute(
            "The recipe calls for two cups of flour, a teaspoon of salt, and fresh basil.",
        );
        assert!(!a.is_near_duplicate_of(&b));
    }

    #[test]
    fn duplicate_index_finds_exact_and_fuzzy_matches() {
        let mut index = DuplicateIndex::new();
        index.register(1, "Rust is a systems programming language.");
        assert_eq!(
            index.find_duplicate("Rust is a systems programming language."),
            Some(1)
        );
        assert_eq!(
            index.find_duplicate("Completely unrelated content about gardening tips."),
            None
        );
    }

    #[test]
    fn re_registering_same_doc_id_replaces_rather_than_accumulates() {
        let mut index = DuplicateIndex::new();
        index.register(1, "original content about rust programming");
        index.register(1, "updated content about python programming");
        assert_eq!(index.len(), 1, "re-registering the same doc_id should not grow the fuzzy list");
        let sim = index.simhash_of(1).unwrap();
        assert_eq!(sim, SimHash::compute("updated content about python programming"));
    }

    #[test]
    fn simhash_of_returns_none_for_unregistered_doc() {
        let index = DuplicateIndex::new();
        assert!(index.simhash_of(999).is_none());
    }

    #[test]
    fn similarity_is_one_for_identical_hashes() {
        let a = SimHash::compute("some shared content");
        assert_eq!(a.similarity(&a), 1.0);
    }

    #[test]
    fn similarity_reflects_hamming_distance() {
        let a = SimHash(0b0000_0000);
        let b = SimHash(0b0000_1111); // 4 bits differ out of 64
        let expected = 1.0 - (4.0 / 64.0);
        assert!((a.similarity(&b) - expected).abs() < 1e-6);
    }

    #[test]
    fn removal_keeps_the_other_documents_reachable() {
        let mut index = DuplicateIndex::new();
        for id in 0..5 {
            index.insert(id, u64::from(id), SimHash(u64::from(id)));
        }
        index.remove(1);
        index.remove(4);
        assert_eq!(index.len(), 3);
        for id in [0, 2, 3] {
            assert_eq!(index.simhash_of(id), Some(SimHash(u64::from(id))));
        }
        assert_eq!(index.simhash_of(1), None);
    }
}
