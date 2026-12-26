//! Levenshtein edit distance.
//!
//! Used both for fuzzy query matching (`term~2`) and "did you mean"
//! spelling suggestions. Implemented with the classic two-row dynamic
//! programming approach, which is O(n*m) time and O(min(n,m)) space.

/// Computes the Levenshtein edit distance between two strings, i.e. the
/// minimum number of single-character insertions, deletions, or
/// substitutions required to turn `a` into `b`.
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

    for i in 1..=a.len() {
        curr_row[0] = i as u32;
        for j in 1..=b.len() {
            let cost = if a[i - 1] == b[j - 1] { 0 } else { 1 };
            curr_row[j] = (prev_row[j] + 1) // deletion
                .min(curr_row[j - 1] + 1) // insertion
                .min(prev_row[j - 1] + cost); // substitution
        }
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
}

impl BoundedLevenshtein {
    /// Prepares to find strings within `max_distance` edits of `pattern`.
    pub fn new(pattern: &str, max_distance: u32) -> Self {
        BoundedLevenshtein {
            pattern: pattern.chars().collect(),
            max_distance: max_distance as usize,
            text: Vec::new(),
            row: Vec::new(),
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
        for (i, &p) in self.pattern.iter().enumerate() {
            let mut diagonal = self.row[0];
            self.row[0] = i + 1;
            let mut smallest = self.row[0];
            for (j, &t) in self.text.iter().enumerate() {
                let above = self.row[j + 1];
                let cell = (diagonal + usize::from(p != t)).min(above + 1).min(self.row[j] + 1);
                self.row[j + 1] = cell;
                diagonal = above;
                smallest = smallest.min(cell);
            }
            // Later rows can never get below the smallest value in this one.
            if smallest > max {
                return None;
            }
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
        let words = ["", "a", "rust", "rusty", "trust", "crust", "élan", "elan", "kitten", "sitting"];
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
}
