//! Text processing pipeline: normalization, tokenization, and stop-word
//! removal. Every document's content and every search query pass through
//! the same pipeline so that indexing and querying stay consistent.

mod forms;
mod normalizer;
mod stopwords;
mod tokenizer;

pub use forms::{is_synonym, other_forms};
pub use normalizer::normalize;
pub use stopwords::{is_question_word, is_stopword};
pub use tokenizer::{tokenize, words, Token};

/// Returns `true` if `term` can never appear in the index: a stop word, or
/// something with no letters or digits. Requiring such a term to match would
/// make an otherwise good query return nothing.
pub fn is_unindexable(term: &str) -> bool {
    is_stopword(term) || !term.chars().any(char::is_alphanumeric)
}
