//! Levenshtein edit distance.
//!
//! Used both for fuzzy query matching (`term~2`) and "did you mean"
//! spelling suggestions. Implemented with the classic two-row dynamic
//! programming approach, which is O(n*m) time and O(min(n,m)) space.

/// Computes the edit distance between two strings, i.e. the minimum number of
/// single-character insertions, deletions, substitutions, or swaps of two
/// neighbours required to turn `a` into `b`. Swaps are the most common typo.
pub fn levenshtein_distance(a: &str, b: &str) -> u32 {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();

    if a.is_empty() {
        return b.len() as u32;
    }
    if b.is_empty() {
        return a.len() as u32;
    }

    let mut prev_row: Vec<u32> = (0..=b.len() as u32).collect();
    let mut curr_row = vec![0u32; b.len() + 1];
    let mut older_row = curr_row.clone();

    for i in 1..=a.len() {
        curr_row[0] = i as u32;
        for j in 1..=b.len() {
            let cost = if a[i - 1] == b[j - 1] { 0 } else { 1 };
            curr_row[j] = (prev_row[j] + 1) // deletion
                .min(curr_row[j - 1] + 1) // insertion
                .min(prev_row[j - 1] + cost); // substitution
            if i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
                curr_row[j] = curr_row[j].min(older_row[j - 2] + 1);
            }
        }
        std::mem::swap(&mut older_row, &mut prev_row);
        std::mem::swap(&mut prev_row, &mut curr_row);
    }

    prev_row[b.len()]
}

/// Tests many strings against one pattern, giving up on each as soon as it
/// is known to be further than the allowed distance. Buffers are reused, so
/// scanning a whole vocabulary does not allocate per term.
pub struct BoundedLevenshtein {
    pattern: Vec<char>,
    max_distance: usize,
    text: Vec<char>,
    row: Vec<usize>,
    /// The rows before and after `row`.
    older: Vec<usize>,
    next: Vec<usize>,
}

impl BoundedLevenshtein {
    /// Prepares to find strings within `max_distance` edits of `pattern`.
    pub fn new(pattern: &str, max_distance: u32) -> Self {
        BoundedLevenshtein {
            pattern: pattern.chars().collect(),
            max_distance: max_distance as usize,
            text: Vec::new(),
            row: Vec::new(),
            older: Vec::new(),
            next: Vec::new(),
        }
    }

    /// The edit distance to `text`, or `None` if it exceeds the maximum.
    pub fn distance(&mut self, text: &str) -> Option<u32> {
        let max = self.max_distance;
        // Every char takes at least one byte, so this avoids decoding most
        // strings that are too short.
        if text.len() + max < self.pattern.len() {
            return None;
        }
        self.text.clear();
        self.text.extend(text.chars());
        if self.text.len().abs_diff(self.pattern.len()) > max {
            return None;
        }
        self.row.clear();
        self.row.extend(0..=self.text.len());
        let mut smallest_before = 0;
        for (i, &p) in self.pattern.iter().enumerate() {
            self.next.clear();
            self.next.push(i + 1);
            let mut smallest = i + 1;
            for (j, &t) in self.text.iter().enumerate() {
                let mut cell =
                    (self.row[j] + usize::from(p != t)).min(self.row[j + 1] + 1).min(self.next[j] + 1);
                if i > 0 && j > 0 && p == self.text[j - 1] && self.pattern[i - 1] == t {
                    cell = cell.min(self.older[j - 1] + 1);
                }
                self.next.push(cell);
                smallest = smallest.min(cell);
            }
            // Later rows build on this one and, for swaps, the one before.
            if smallest > max && smallest_before + 1 > max {
                return None;
            }
            smallest_before = smallest;
            std::mem::swap(&mut self.older, &mut self.row);
            std::mem::swap(&mut self.row, &mut self.next);
        }
        let distance = self.row[self.text.len()];
        (distance <= max).then_some(distance as u32)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identical_strings_have_zero_distance() {
        assert_eq!(levenshtein_distance("rust", "rust"), 0);
    }

    #[test]
    fn single_substitution() {
        assert_eq!(levenshtein_distance("rust", "rest"), 1);
    }

    #[test]
    fn insertion_and_deletion() {
        assert_eq!(levenshtein_distance("rust", "rusty"), 1);
        assert_eq!(levenshtein_distance("rusty", "rust"), 1);
    }

    #[test]
    fn classic_example() {
        assert_eq!(levenshtein_distance("kitten", "sitting"), 3);
    }

    #[test]
    fn bounded_distance_agrees_with_the_full_computation() {
        let words = ["", "a", "rust", "rusty", "trust", "crust", "élan", "elan", "kitten", "sitting", "rsut", "urts", "tikten"];
        for a in words {
            for max in 0..4 {
                let mut bounded = BoundedLevenshtein::new(a, max);
                for b in words {
                    let full = levenshtein_distance(a, b);
                    assert_eq!(bounded.distance(b), (full <= max).then_some(full), "{a} {b} {max}");
                }
            }
        }
    }

    #[test]
    fn swapped_letters_are_one_change() {
        assert_eq!(levenshtein_distance("pyhton", "python"), 1);
        assert_eq!(levenshtein_distance("memroy", "memory"), 1);
    }
}
