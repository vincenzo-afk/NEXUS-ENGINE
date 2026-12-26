//! Result snippets: a short excerpt of a matched document with the query
//! terms highlighted, generated on demand at search time.
//!
//! Nexus does not persist full document text in the index (only postings
//! and metadata), so snippet generation re-reads the content for the
//! handful of top-ranked results being displayed: from disk for local
//! files, or from the [`crate::storage::content_cache::ContentCache`] for
//! crawled web pages. This keeps the index itself small while still
//! providing rich, contextual previews. Rather than simply centering on
//! the first occurrence of a query term, the generator scans every
//! candidate window and picks the one containing the most distinct query
//! terms, which in practice lands on the sentence that best represents why
//! the document matched.

use crate::error::{NexusError, Result};
use crate::text;
use std::collections::HashSet;
use std::path::Path;

/// Number of characters of context to include on each side of a match.
const CONTEXT_CHARS: usize = 90;
/// Excerpts are extended to whole words up to this many bytes long.
const MAX_WORD: usize = 40;

/// A highlighted snippet plus the character offsets (within the snippet)
/// of every highlighted match, so a UI can render highlighting without
/// re-parsing marker syntax.
#[derive(Debug, Clone)]
pub struct Snippet {
    /// The excerpt text, with matches wrapped in `**...**` markers.
    pub text: String,
    /// Total number of times any query term occurs in the full document.
    pub total_matches: usize,
}

/// Generates a highlighted snippet for the file at `path`.
pub fn generate(path: &Path, terms: &HashSet<String>) -> Result<Snippet> {
    let raw = std::fs::read(path).map_err(|e| NexusError::io(path, e))?;
    let content = String::from_utf8_lossy(&raw).into_owned();
    Ok(generate_from_content(&content, terms))
}

/// Generates a highlighted snippet directly from already-loaded `content`
/// (used for web pages, whose text comes from the content cache rather
/// than a re-readable file path).
pub fn generate_from_content(content: &str, terms: &HashSet<String>) -> Snippet {
    // The excerpt keeps the document's own capitalisation; only the comparison
    // with the (normalized) query terms ignores it.
    let (content, sentences) = join_lines(content);
    let mut words: Vec<&str> = terms
        .iter()
        .map(String::as_str)
        .filter(|term| !text::is_unindexable(term))
        .collect();
    // "who invented it" is not about the word "who".
    if words.iter().any(|word| !text::is_question_word(word)) {
        words.retain(|word| !text::is_question_word(word));
    }
    words.sort_unstable();
    // "vaccines" is found as "vaccine" too, and highlighted the same way.
    let wanted: Vec<(String, usize)> = words
        .iter()
        .enumerate()
        .flat_map(|(term, word)| {
            let forms = std::iter::once(word.to_string()).chain(text::other_forms(word));
            forms.map(move |form| (form, term))
        })
        .collect();
    let matches: Vec<TermMatch> = text::words(&content)
        .filter_map(|(start, word)| {
            let (_, term) = if word.is_ascii() {
                wanted.iter().find(|(w, _)| w.eq_ignore_ascii_case(word))?
            } else {
                let word = text::normalize(word);
                wanted.iter().find(|(w, _)| *w == word)?
            };
            Some(TermMatch { start, end: start + word.len(), term: *term })
        })
        .collect();

    if matches.is_empty() {
        let start = sentences.first().map_or(0, |sentence| sentence.start);
        let preview: String = content[start..].chars().take(CONTEXT_CHARS * 2).collect();
        return Snippet {
            text: preview,
            total_matches: 0,
        };
    }

    let anchor = best_anchor(&matches, words.len(), &sentences);
    let mut start = anchor.start.saturating_sub(CONTEXT_CHARS);
    let mut end = anchor.end + CONTEXT_CHARS;
    if let Some(sentence) = containing(&sentences, anchor.start) {
        // Begin where the text begins, if that is near, and never with the
        // menu or heading in front of it.
        if start < sentence.start + CONTEXT_CHARS / 2 {
            start = sentence.start;
            end = end.max(start + 2 * CONTEXT_CHARS);
        }
    }

    // Clamp to char boundaries since we're slicing a UTF-8 string by byte offset.
    let start = word_start(&content, clamp_to_char_boundary(&content, start, false));
    let end = word_end(&content, clamp_to_char_boundary(&content, end, true));

    Snippet {
        text: highlight_window(&content, start..end, &matches, sentences.iter().any(|s| s.start == start)),
        total_matches: matches.len(),
    }
}

/// The opening paragraph of a page, for showing what its subject is without
/// opening it. `None` if the page has no running text.
pub fn opening(content: &str) -> Option<String> {
    const SHORTEST: usize = 80;
    const LONGEST: usize = 420;
    let (content, sentences) = join_lines(content);
    let range = sentences.into_iter().find(|range| range.len() >= SHORTEST)?;
    let paragraph = &content[range];
    if paragraph.len() <= LONGEST {
        return Some(paragraph.to_string());
    }
    let cut = &paragraph[..clamp_to_char_boundary(paragraph, LONGEST, false)];
    // End with a whole sentence, unless that leaves next to nothing.
    Some(match cut.rfind(". ").filter(|&at| at >= SHORTEST) {
        Some(at) => cut[..=at].to_string(),
        None => format!("{}...", &cut[..cut.rfind(' ').unwrap_or(cut.len())]),
    })
}

/// Joins the lines of `content` with single spaces. Also returns where the
/// lines ended up that are running text rather than headings, menu entries or
/// table rows.
fn join_lines(content: &str) -> (String, Vec<std::ops::Range<usize>>) {
    let mut joined = String::with_capacity(content.len());
    let mut sentences = Vec::new();
    let mut in_code = false;
    for line in content.lines() {
        // Saved pages mark headings, list entries and code.
        if line == "```" {
            in_code = !in_code;
            continue;
        }
        let line = if in_code { line } else { line.trim_start_matches("## ").trim_start_matches("- ") };
        let mut words = 0;
        let mut start = joined.len();
        for word in line.split_whitespace() {
            if !joined.is_empty() {
                joined.push(' ');
            }
            if words == 0 {
                start = joined.len();
            }
            joined.push_str(word);
            words += 1;
        }
        if !in_code && words >= 8 && joined.ends_with(['.', '!', '?', ':', ')', '"', '\u{201d}']) {
            sentences.push(start..joined.len());
        }
    }
    (joined, sentences)
}

fn containing(sentences: &[std::ops::Range<usize>], offset: usize) -> Option<&std::ops::Range<usize>> {
    let next = sentences.partition_point(|sentence| sentence.start <= offset);
    sentences[..next].last().filter(|sentence| offset < sentence.end)
}

/// One occurrence of a query term, as a byte range of the text.
#[derive(Debug, Clone, Copy)]
struct TermMatch {
    start: usize,
    end: usize,
    /// Which query term matched.
    term: usize,
}

/// Picks the match whose `CONTEXT_CHARS`-radius window contains the
/// greatest number of *distinct* query terms (ties broken in favour of
/// running text, then the earliest position), so the returned snippet reads like the sentence most
/// representative of the match rather than just wherever the first term
/// happened to appear. Matches are in text order, so the window's edges only
/// move forward and the whole scan is linear.
fn best_anchor(
    matches: &[TermMatch],
    term_count: usize,
    sentences: &[std::ops::Range<usize>],
) -> TermMatch {
    let mut occurrences = vec![0usize; term_count];
    let mut distinct = 0;
    let (mut first, mut past) = (0, 0);
    let (mut best, mut best_score) = (matches[0], 0);
    for (at, candidate) in matches.iter().enumerate() {
        while past < matches.len() && matches[past].end <= candidate.end + CONTEXT_CHARS {
            let count = &mut occurrences[matches[past].term];
            distinct += usize::from(*count == 0);
            *count += 1;
            past += 1;
        }
        while matches[first].start < candidate.start.saturating_sub(CONTEXT_CHARS) {
            let count = &mut occurrences[matches[first].term];
            *count -= 1;
            distinct -= usize::from(*count == 0);
            first += 1;
        }
        // "list comprehension" says more than a list and, later, a comprehension.
        let adjacent = matches.get(at + 1).is_some_and(|m| m.term != candidate.term && m.start <= candidate.end + 1);
        let in_sentence = containing(sentences, candidate.start).is_some();
        let score = 4 * distinct + 2 * usize::from(adjacent) + usize::from(in_sentence);
        if score > best_score {
            best_score = score;
            best = *candidate;
        }
    }
    best
}

/// Moves `offset` to the nearest valid UTF-8 char boundary, searching
/// forward if `forward` is true, otherwise backward.
fn clamp_to_char_boundary(s: &str, mut offset: usize, forward: bool) -> usize {
    offset = offset.min(s.len());
    while offset > 0 && offset < s.len() && !s.is_char_boundary(offset) {
        if forward {
            offset += 1;
        } else {
            offset -= 1;
        }
    }
    offset
}

/// The start of the word `offset` falls in, so excerpts don't begin mid-word.
fn word_start(s: &str, offset: usize) -> usize {
    // Text without spaces (Chinese, minified code) is cut where it is.
    let space = s[..offset].rfind(' ').map_or(0, |space| space + 1);
    if offset - space <= MAX_WORD { space } else { offset }
}

/// The end of the word `offset` falls in.
fn word_end(s: &str, offset: usize) -> usize {
    let space = s[offset..].find(' ').map_or(s.len(), |space| offset + space);
    if space - offset <= MAX_WORD { space } else { offset }
}

/// Copies `range` of `content`, wrapping each match in `**...**` markers and
/// marking the ends that were cut off.
fn highlight_window(
    content: &str,
    range: std::ops::Range<usize>,
    matches: &[TermMatch],
    starts_sentence: bool,
) -> String {
    let mut result = String::with_capacity(range.len() + 16);
    if range.start > 0 && !starts_sentence {
        result.push_str("...");
    }
    let mut cursor = range.start;
    let from = matches.partition_point(|m| m.start < range.start);
    for m in matches[from..].iter().take_while(|m| m.end <= range.end) {
        result.push_str(&content[cursor..m.start]);
        result.push_str("**");
        result.push_str(&content[m.start..m.end]);
        result.push_str("**");
        cursor = m.end;
    }
    result.push_str(&content[cursor..range.end]);
    if range.end < content.len() {
        result.push_str("...");
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picks_window_with_most_distinct_terms() {
        let sparse_prefix = "In the beginning there was only rust, alone and quiet, \
            far from anything else nearby at all in this part of the document. ";
        let filler = "This filler text does not contain any of the target keywords at all, \
            it is only here to add distance between the two interesting spots. ";
        let dense_cluster = "Now consider rust and parser together: rust parser rust parser \
            combine here in a rich flurry of matches for testing purposes.";
        let content = format!("{sparse_prefix}{filler}{dense_cluster}");

        let terms: HashSet<String> = ["rust", "parser"].iter().map(|s| s.to_string()).collect();
        let snippet = generate_from_content(&content, &terms);
        // The dense cluster should be chosen over the sparse opening
        // sentence, which is far enough away (> CONTEXT_CHARS) that a
        // window anchored there cannot see the dense cluster at all.
        assert!(snippet.text.contains("combine"), "got: {}", snippet.text);
        assert!(!snippet.text.contains("beginning"), "got: {}", snippet.text);
    }

    #[test]
    fn highlights_matched_terms() {
        let content = "The rust programming language is fast and safe.";
        let terms: HashSet<String> = ["rust"].iter().map(|s| s.to_string()).collect();
        let snippet = generate_from_content(content, &terms);
        assert!(snippet.text.contains("**rust**"));
        assert_eq!(snippet.total_matches, 1);
    }

    #[test]
    fn empty_match_falls_back_to_preview() {
        let content = "Nothing relevant here at all.";
        let terms: HashSet<String> = ["rust"].iter().map(|s| s.to_string()).collect();
        let snippet = generate_from_content(content, &terms);
        assert_eq!(snippet.total_matches, 0);
    }

    #[test]
    fn keeps_original_case_and_whole_words() {
        let terms = HashSet::from(["rust".to_string()]);
        let text = format!("{}The Rust\n  Programming Language {}", "Alpha ".repeat(40), "Omega ".repeat(40));
        let snippet = generate_from_content(&text, &terms).text;
        assert!(snippet.contains("The **Rust** Programming Language"), "{snippet}");
        assert!(snippet.starts_with("...Alpha ") && snippet.ends_with(" Omega..."), "{snippet}");
        assert_eq!(generate_from_content("Rust", &terms).text, "**Rust**");
    }

    #[test]
    fn prefers_sentences_to_menus_and_highlights_other_forms() {
        let page = "Contents \n Vaccine history \n A vaccine is a preparation that provides immunity to a disease. \n More";
        let terms = HashSet::from(["vaccines".to_string()]);
        let text = generate_from_content(page, &terms).text;
        assert!(text.starts_with("A **vaccine** is a preparation"), "{text}");
        assert_eq!(opening(page), None);
    }

    #[test]
    fn opening_ends_with_a_whole_sentence() {
        let first = "The tower is a wrought-iron lattice tower on the Champ de Mars in Paris, France, named after its engineer.";
        let page = format!("Tower \n Height 330 m \n {first} {}end.", "It is known all over the world. é ".repeat(20));
        let text = opening(&page).unwrap();
        assert!(text.starts_with(first) && text.ends_with('.') && text.len() <= 420, "{text}");
        assert_eq!(opening("Menu \n Home"), None);
    }

    #[test]
    fn leaves_out_the_marks_of_saved_pages() {
        let page = "## About rust\n- Rust is fast\n```\nlet rust = 1;\n```\nEnd";
        let text = generate_from_content(page, &HashSet::from(["rust".to_string()])).text;
        assert_eq!(text.replace("**", ""), "About rust Rust is fast let rust = 1; End");
    }
}
