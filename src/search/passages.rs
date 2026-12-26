//! The parts of a page that say most about a search, for programs that read
//! excerpts instead of opening pages.
//!
//! [`crate::search::snippet`] makes the short highlighted line under a
//! result. A passage is longer and is made of whole sentences, list entries
//! and lines of code, so that it often answers the question by itself.

use crate::text;
use std::ops::Range;

/// A stretch of a page, as a byte range of its text.
#[derive(Debug, Clone, PartialEq)]
pub struct Passage {
    pub range: Range<usize>,
    pub score: f32,
}

/// The words of a search, in the order they were written, each with how much
/// it says about a page. Rare words say more than common ones.
pub struct Wanted {
    /// The word or another form of it, and which word of the search it is.
    forms: Vec<(String, usize)>,
    weights: Vec<f32>,
}

impl Wanted {
    pub fn new(query: &str, weight: impl Fn(&str) -> f32) -> Self {
        let mut wanted = Wanted { forms: Vec::new(), weights: Vec::new() };
        // "-word" says what to leave out, and "site:" where to look.
        let is_about = |part: &&str| !part.starts_with('-') && !part.starts_with("site:") && !part.starts_with("filetype:");
        let query = query.split_whitespace().filter(is_about).collect::<Vec<_>>().join(" ");
        let mut words: Vec<String> = text::words(&query)
            .map(|(_, word)| text::normalize(word))
            .filter(|word| !text::is_unindexable(word))
            .collect();
        if words.iter().any(|word| !text::is_question_word(word)) {
            words.retain(|word| !text::is_question_word(word));
        }
        for word in words {
            if wanted.forms.iter().any(|(form, _)| *form == word) {
                continue;
            }
            let term = wanted.weights.len();
            wanted.weights.push(weight(&word).max(0.1));
            wanted.forms.extend(text::other_forms(&word).into_iter().map(|form| (form, term)));
            wanted.forms.push((word, term));
        }
        wanted
    }

    pub fn is_empty(&self) -> bool {
        self.weights.is_empty()
    }

    fn find(&self, word: &str) -> Option<usize> {
        let found = if word.is_ascii() {
            self.forms.iter().find(|(form, _)| form.eq_ignore_ascii_case(word))
        } else {
            let word = text::normalize(word);
            self.forms.iter().find(|(form, _)| *form == word)
        };
        found.map(|(_, term)| *term)
    }
}

/// The best passages of `content`, best first, each at most about `longest`
/// bytes. Empty if none of the words occur.
pub fn best(content: &str, wanted: &Wanted, count: usize, longest: usize) -> Vec<Passage> {
    if wanted.is_empty() || count == 0 {
        return Vec::new();
    }
    let units = units(content, longest);
    let mut hits: Vec<(usize, usize, usize)> = Vec::new();
    // Text runs through the units in order, and so do its words.
    for (start, word) in text::words(content) {
        if let Some(term) = wanted.find(word) {
            hits.push((start, start + word.len(), term));
        }
    }
    if hits.is_empty() {
        return Vec::new();
    }
    let mut candidates = Vec::new();
    for (first, unit) in units.iter().enumerate() {
        // A heading says what the text under it is about.
        let heading = first.checked_sub(1).map(|before| units[before].start).filter(|&at| content[at..].starts_with('#'));
        let start = heading.unwrap_or(unit.start);
        let mut last = first;
        while units.get(last + 1).is_some_and(|next| next.end - start <= longest) {
            last += 1;
        }
        let range = start..units[last].end;
        let from = hits.partition_point(|hit| hit.0 < range.start);
        let to = hits.partition_point(|hit| hit.0 < range.end);
        // Starting with a sentence that has nothing to do with the search
        // only pushes the useful ones back.
        if from == to || hits[from].0 >= unit.end {
            continue;
        }
        let score = score(content, &hits[from..to], wanted);
        candidates.push(Passage { range, score });
    }
    // Of equals, what comes first on a page is the more general.
    candidates.sort_by(|a, b| b.score.total_cmp(&a.score).then(a.range.start.cmp(&b.range.start)));
    let enough = candidates.first().map_or(0.0, |best| best.score * 0.4);
    let mut chosen: Vec<Passage> = Vec::new();
    for candidate in candidates {
        if chosen.len() == count || candidate.score < enough {
            break;
        }
        let overlaps = |other: &Passage| candidate.range.start < other.range.end && other.range.start < candidate.range.end;
        if !chosen.iter().any(overlaps) {
            chosen.push(candidate);
        }
    }
    chosen
}

fn score(content: &str, hits: &[(usize, usize, usize)], wanted: &Wanted) -> f32 {
    let mut counts = vec![0u32; wanted.weights.len()];
    let mut together = 0.0f32;
    for (i, &(start, _, term)) in hits.iter().enumerate() {
        counts[term] += 1;
        // Words next to each other, as they are in the search, are one idea:
        // "list comprehension" is not a list here and a comprehension there.
        let Some(&(_, end, before)) = i.checked_sub(1).and_then(|i| hits.get(i)) else { continue };
        if before + 1 == term && !content[end..start].contains(|c: char| c.is_alphanumeric() || c == '\n') {
            together = together.max((wanted.weights[before] + wanted.weights[term]) / 2.0);
        }
    }
    let words: f32 = counts
        .iter()
        .zip(&wanted.weights)
        .filter(|(count, _)| **count > 0)
        .map(|(count, weight)| weight * (1.0 + 0.1 * (count.min(&4) - 1) as f32))
        .sum();
    words + together
}

/// Splits `content` into sentences and lines, none longer than `longest`.
fn units(content: &str, longest: usize) -> Vec<Range<usize>> {
    let mut units = Vec::new();
    let mut line_start = 0;
    for line in content.split_inclusive('\n') {
        let mut start = line_start;
        let mut previous = ' ';
        for (at, c) in line.char_indices() {
            let at = line_start + at;
            let ends_sentence = c == ' ' && matches!(previous, '.' | '!' | '?') || matches!(previous, '。' | '।' | '？' | '！');
            let too_long = at - start >= longest && (c == ' ' || at - start >= longest + 40);
            // "e.g. this" and "J. Smith" are not the ends of sentences.
            if too_long || ends_sentence && at - start >= 25 {
                push_trimmed(content, start..at, &mut units);
                start = at;
            }
            previous = c;
        }
        line_start += line.len();
        push_trimmed(content, start..line_start, &mut units);
    }
    units
}

fn push_trimmed(content: &str, range: Range<usize>, units: &mut Vec<Range<usize>>) {
    let text = &content[range.clone()];
    let start = range.start + (text.len() - text.trim_start().len());
    let end = start + text.trim().len();
    if start < end {
        units.push(start..end);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn find<'a>(content: &'a str, query: &str, count: usize, longest: usize) -> Vec<&'a str> {
        best(content, &Wanted::new(query, |_| 1.0), count, longest).into_iter().map(|p| &content[p.range]).collect()
    }

    #[test]
    fn finds_the_sentences_that_answer() {
        let page = "The tower is a landmark in Paris that everyone knows. It has three levels for visitors to see. \
            The tower was built from 1887 to 1889 by the company of Gustave Eiffel. It is painted every seven years.";
        let found = find(page, "when was the tower built", 1, 90);
        assert_eq!(found, ["The tower was built from 1887 to 1889 by the company of Gustave Eiffel."]);
        assert!(find(page, "submarine", 3, 90).is_empty());
        assert!(find(page, "the", 3, 90).is_empty());
        assert!(find("", "tower", 3, 90).is_empty());
    }

    #[test]
    fn prefers_words_that_stand_together() {
        let page = "Bytecodes are kept in a list, and their comprehension is up to you.\n\
            Something else is written in this line.\n\
            A list comprehension makes a list from another one.";
        assert_eq!(find(page, "python list comprehension", 1, 70), ["A list comprehension makes a list from another one."]);
    }

    #[test]
    fn gives_several_that_do_not_overlap() {
        let line = "Rust has ownership and this sentence says so.\n";
        let found = best(&line.repeat(9), &Wanted::new("rust ownership", |_| 1.0), 3, 100);
        assert_eq!(found.len(), 3);
        assert!(found.windows(2).all(|pair| pair[0].range.end <= pair[1].range.start));
    }

    #[test]
    fn copes_with_any_text() {
        for text in ["नई दिल्ली भारत की राजधानी है। यह एक बड़ा शहर है।", &"字".repeat(3000), &"a ".repeat(3000), "\n\n . . \n"] {
            for unit in units(text, 50) {
                assert!(text.get(unit.clone()).is_some() && unit.len() <= 100, "{unit:?}");
            }
        }
        assert_eq!(find("यह एक बड़ा शहर है। नई दिल्ली भारत की राजधानी है।", "राजधानी", 1, 60).len(), 1);
        // What a search leaves out is not worth showing.
        assert!(Wanted::new("-java", |_| 1.0).is_empty());
        assert_eq!(Wanted::new("utf-8 text -java", |_| 1.0).weights.len(), 3);
    }
}
