//! Stop-word filtering.
//!
//! Common English function words carry little discriminative power in
//! full-text search and are excluded from the inverted index to keep the
//! vocabulary and posting lists smaller. They are *not* removed from the
//! token stream used for phrase-position tracking; filtering happens at
//! the point of indexing (see [`crate::index::inverted::InvertedIndex`]).

use log::trace;
use std::collections::HashSet;
use std::sync::OnceLock;

/// The default English stop-word list.
const STOPWORDS: &[&str] = &[
    "a", "an", "the", "and", "or", "but", "if", "then", "else", "of", "to", "in", "on", "at",
    "for", "with", "by", "from", "up", "down", "is", "are", "was", "were", "be", "been", "being",
    "this", "that", "these", "those", "it", "its", "as", "into", "than", "so", "such", "no", "nor",
    "not", "only", "own", "same", "too", "very", "can", "will", "just", "do", "does", "did",
    "doing", "have", "has", "had", "having", "i", "you", "he", "she", "we", "they", "them", "his",
    "her", "their", "our", "my", "your",
];

/// Words that make a question out of a search. They are indexed, so that
/// quoting them works, but a page need not contain them to be the answer.
const QUESTION_WORDS: &[&str] = &[
    "about", "am", "any", "could", "how", "me", "should", "some", "there", "versus", "vs", "what",
    "when", "where", "which", "who", "whom", "whose", "why", "would",
];

/// Whether `word` (normalized) only phrases the question: the "how" of "how
/// do vaccines work".
pub fn is_question_word(word: &str) -> bool {
    QUESTION_WORDS.contains(&word)
}

static STOPWORD_SET: OnceLock<HashSet<&'static str>> = OnceLock::new();

/// Returns `true` if `word` is a stop word. `word` is expected to already be
/// normalized (lowercase).
pub fn is_stopword(word: &str) -> bool {
    let result = STOPWORD_SET
        .get_or_init(|| STOPWORDS.iter().copied().collect())
        .contains(word);
    trace!("is_stopword('{}') = {}", word, result);
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognizes_common_stopwords() {
        assert!(is_stopword("the"));
        assert!(is_stopword("and"));
        assert!(!is_stopword("rust"));
    }
}
