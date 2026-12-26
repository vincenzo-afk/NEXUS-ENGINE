//! Unicode-aware tokenizer.
//!
//! Splits normalized text into word tokens using Unicode word-boundary
//! rules (via `unicode-segmentation`), tracking each token's ordinal
//! position (for phrase queries) and byte offset (for snippet
//! highlighting).

use log::trace;
use unicode_segmentation::UnicodeSegmentation;

/// A single token extracted from text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Token {
    /// The normalized text of the token.
    pub text: String,
    /// Zero-based ordinal position of this token within the document
    /// (after stop-word removal has *not* yet been applied — positions are
    /// assigned pre-filtering so phrase queries remain meaningful even when
    /// stop words are skipped from the index).
    pub position: u32,
    /// Byte offset of the token's first character in the *normalized*
    /// source string.
    pub start_offset: u32,
    /// Byte offset one past the token's last character.
    pub end_offset: u32,
}

/// Returns `true` if a Unicode word (as segmented by `unicode-segmentation`)
/// should be treated as an indexable word, i.e. it contains at least one
/// alphanumeric character. This filters out pure punctuation/whitespace
/// segments that `unicode_word_indices` otherwise yields.
fn is_word_like(word: &str) -> bool {
    word.chars().any(|c| c.is_alphanumeric())
}

/// Iterates over the indexable words of already-normalized text as
/// `(byte_offset, word)` pairs, borrowing from `text`.
///
/// ASCII input takes a byte-level fast path that follows the same Unicode
/// word-boundary rules (UAX #29) restricted to ASCII; everything else goes
/// through `unicode-segmentation`. A differential test keeps the two in step.
pub fn words(text: &str) -> Words<'_> {
    if text.is_ascii() {
        Words::Ascii { text, at: 0 }
    } else {
        Words::Unicode { text, inner: text.unicode_word_indices() }
    }
}

/// Iterator returned by [`words`].
pub enum Words<'a> {
    #[doc(hidden)]
    Ascii { text: &'a str, at: usize },
    #[doc(hidden)]
    Unicode { text: &'a str, inner: unicode_segmentation::UnicodeWordIndices<'a> },
}

impl<'a> Iterator for Words<'a> {
    type Item = (usize, &'a str);

    fn next(&mut self) -> Option<Self::Item> {
        let (text, (start, word)) = match self {
            Words::Ascii { text, at } => (*text, next_ascii_word(text, at)?),
            Words::Unicode { text, inner } => (*text, inner.find(|(_, word)| is_word_like(word))?),
        };
        Some((start, with_symbols(text, start, word)))
    }
}

/// `word`, or all of "c++", "c#" and the like, whose signs tell them from "c".
fn with_symbols<'a>(text: &'a str, start: usize, word: &'a str) -> &'a str {
    if word.len() != 1 || !word.as_bytes()[0].is_ascii_alphabetic() {
        return word;
    }
    let rest = &text[start + 1..];
    let ends = |after: &str| !after.starts_with(|c: char| c.is_alphanumeric() || matches!(c, '+' | '#' | '_'));
    match ["++", "#"].iter().find(|signs| rest.strip_prefix(**signs).is_some_and(ends)) {
        Some(signs) => &text[start..start + 1 + signs.len()],
        None => word,
    }
}

fn next_ascii_word<'a>(text: &'a str, at: &mut usize) -> Option<(usize, &'a str)> {
    let bytes = text.as_bytes();
    let mut i = *at;
    while i < bytes.len() {
        if !(bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
            i += 1;
            continue;
        }
        let start = i;
        let mut has_alphanumeric = false;
        while i < bytes.len() {
            let c = bytes[i];
            if c.is_ascii_alphanumeric() {
                has_alphanumeric = true;
                i += 1;
            } else if c == b'_' {
                i += 1;
            } else {
                // Punctuation stays inside a word only between two letters
                // (`example.com`, `don't`) or two digits (`1,000`, `3.14`).
                let previous = bytes[i - 1];
                let joins = bytes.get(i + 1).is_some_and(|&next| match c {
                    b'.' | b'\'' => {
                        (previous.is_ascii_alphabetic() && next.is_ascii_alphabetic())
                            || (previous.is_ascii_digit() && next.is_ascii_digit())
                    }
                    b':' => previous.is_ascii_alphabetic() && next.is_ascii_alphabetic(),
                    b',' | b';' => previous.is_ascii_digit() && next.is_ascii_digit(),
                    _ => false,
                });
                if !joins {
                    break;
                }
                i += 1;
            }
        }
        if has_alphanumeric {
            *at = i;
            return Some((start, &text[start..i]));
        }
    }
    *at = i;
    None
}

/// Tokenizes already-normalized text into a sequence of [`Token`]s.
///
/// Callers should run [`crate::text::normalize`] on the input first so that
/// tokens are lowercase and Unicode-folded.
pub fn tokenize(text: &str) -> Vec<Token> {
    let tokens: Vec<Token> = words(text)
        .enumerate()
        .map(|(position, (start, word))| Token {
            text: word.to_string(),
            position: position as u32,
            start_offset: start as u32,
            end_offset: (start + word.len()) as u32,
        })
        .collect();
    trace!("tokenization complete: {} tokens", tokens.len());
    tokens
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::text::normalize;

    #[test]
    fn splits_simple_sentence() {
        let normalized = normalize("Hello, World! Rust is fun.");
        let tokens = tokenize(&normalized);
        let words: Vec<&str> = tokens.iter().map(|t| t.text.as_str()).collect();
        assert_eq!(words, vec!["hello", "world", "rust", "is", "fun"]);
    }

    #[test]
    fn positions_are_sequential() {
        let normalized = normalize("one two three");
        let tokens = tokenize(&normalized);
        assert_eq!(
            tokens.iter().map(|t| t.position).collect::<Vec<_>>(),
            vec![0, 1, 2]
        );
    }

    #[test]
    fn offsets_point_back_into_source() {
        let normalized = normalize("rust parser");
        let tokens = tokenize(&normalized);
        let second = &tokens[1];
        assert_eq!(
            &normalized[second.start_offset as usize..second.end_offset as usize],
            "parser"
        );
    }

    #[test]
    fn ascii_fast_path_agrees_with_unicode_segmentation() {
        use rand::{Rng, SeedableRng};
        const ALPHABET: &[u8] = b"abzAZ0193__..''::,,;;--++##  \t\n\r\"/@#*+(\x0b\x1c";
        let mut rng = rand::rngs::StdRng::seed_from_u64(7);
        for _ in 0..50_000 {
            let len = rng.gen_range(0..24);
            let text: String = (0..len)
                .map(|_| ALPHABET[rng.gen_range(0..ALPHABET.len())] as char)
                .collect();
            let expected: Vec<(usize, &str)> =
                Words::Unicode { text: &text, inner: text.unicode_word_indices() }.collect();
            assert_eq!(words(&text).collect::<Vec<_>>(), expected, "input: {text:?}");
        }
    }

    #[test]
    fn languages_named_with_signs_are_words_of_their_own() {
        let of = |text: &'static str| words(text).map(|(_, word)| word).collect::<Vec<_>>();
        assert_eq!(of("c++ vs c#, f# or c"), ["c++", "vs", "c#", "f#", "or", "c"]);
        assert_eq!(of("naïve c++."), ["naïve", "c++"]);
        assert_eq!(of("a+b c#x abc++"), ["a", "b", "c", "x", "abc"]);
    }
}
