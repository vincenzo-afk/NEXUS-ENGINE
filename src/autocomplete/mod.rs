//! Autocomplete: prefix suggestions drawn from the index vocabulary, plus
//! tracking of recent and popular searches so the CLI can surface useful
//! completions even before the user finishes typing.

use crate::document::DocId;
use crate::error::{NexusError, Result};
use crate::index::Index;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::io::Write;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

const MAX_RECENT_SEARCHES: usize = 50;
static HISTORY_SAVE_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Persisted search history: recent queries (most-recent-first) and a
/// frequency count of every query ever run, used to rank "popular"
/// searches.
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct SearchHistory {
    recent: Vec<String>,
    popularity: HashMap<String, u32>,
}

impl SearchHistory {
    /// Loads search history from `path`, returning an empty history if the
    /// file does not exist yet.
    pub fn load(path: &Path) -> Result<SearchHistory> {
        if !path.exists() {
            return Ok(SearchHistory::default());
        }
        let bytes = std::fs::read(path).map_err(|e| NexusError::io(path, e))?;
        bincode::deserialize(&bytes).map_err(NexusError::Deserialize)
    }

    /// Saves search history to `path`.
    pub fn save(&self, path: &Path) -> Result<()> {
        let parent = path.parent().unwrap_or_else(|| Path::new("."));
        std::fs::create_dir_all(parent).map_err(|e| NexusError::io(parent, e))?;
        let bytes = bincode::serialize(self).map_err(NexusError::Serialize)?;
        let file_name = path.file_name().ok_or_else(|| {
            NexusError::Other(format!("search-history path has no file name: {}", path.display()))
        })?;
        let (temp_path, mut file) = loop {
            let suffix = HISTORY_SAVE_COUNTER.fetch_add(1, Ordering::Relaxed);
            let candidate = parent.join(format!(
                ".{}.{}.{}.tmp",
                file_name.to_string_lossy(),
                std::process::id(),
                suffix
            ));
            match std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&candidate)
            {
                Ok(file) => break (candidate, file),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(NexusError::io(candidate, error)),
            }
        };
        if let Err(error) = file.write_all(&bytes).and_then(|_| file.sync_all()) {
            drop(file);
            let _ = std::fs::remove_file(&temp_path);
            return Err(NexusError::io(&temp_path, error));
        }
        drop(file);
        if let Err(error) = std::fs::rename(&temp_path, path) {
            let _ = std::fs::remove_file(&temp_path);
            return Err(NexusError::io(path, error));
        }
        Ok(())
    }

    /// Records that `query` was searched, updating both recency and
    /// popularity tracking.
    pub fn record(&mut self, query: &str) {
        self.recent.retain(|q| q != query);
        self.recent.insert(0, query.to_string());
        self.recent.truncate(MAX_RECENT_SEARCHES);
        *self.popularity.entry(query.to_string()).or_insert(0) += 1;
    }

    /// Returns the `limit` most recent distinct searches, most recent first.
    pub fn recent(&self, limit: usize) -> Vec<String> {
        self.recent.iter().take(limit).cloned().collect()
    }

    /// Returns the `limit` most popular searches, most popular first.
    pub fn popular(&self, limit: usize) -> Vec<String> {
        let mut entries: Vec<(&String, &u32)> = self.popularity.iter().collect();
        entries.sort_by(|a, b| b.1.cmp(a.1).then_with(|| a.0.cmp(b.0)));
        entries
            .into_iter()
            .take(limit)
            .map(|(q, _)| q.clone())
            .collect()
    }
}

/// Provides prefix-based term suggestions backed by the index vocabulary.
pub struct Autocomplete {
    /// Terms with their document frequency, sorted by term. All completions
    /// of a prefix are therefore one contiguous range.
    terms: Terms,
    /// Page titles in lowercase with how sought after the page is, sorted by
    /// title. Whole subjects are better suggestions than single words.
    titles: Vec<(Box<str>, f32)>,
}

/// Millions of terms, sorted, each with its document frequency. In one piece,
/// as they would take several times the memory on their own.
#[derive(Default)]
struct Terms {
    text: String,
    /// Where each term stops in `text`, which the vocabulary keeps below 4 GB,
    /// and its frequency.
    ends: Vec<(u32, u32)>,
}

impl Terms {
    fn len(&self) -> usize {
        self.ends.len()
    }

    fn get(&self, at: usize) -> (&str, u32) {
        let start = if at == 0 { 0 } else { self.ends[at - 1].0 };
        let (end, frequency) = self.ends[at];
        (&self.text[start as usize..end as usize], frequency)
    }

    fn iter(&self) -> impl Iterator<Item = (&str, u32)> {
        (0..self.len()).map(|at| self.get(at))
    }

    /// The number of terms at the start that `is_before` holds for.
    fn partition_point(&self, is_before: impl Fn(&str) -> bool) -> usize {
        let (mut from, mut to) = (0, self.len());
        while from < to {
            let middle = from + (to - from) / 2;
            if is_before(self.get(middle).0) { from = middle + 1 } else { to = middle }
        }
        from
    }
}

impl<'a> FromIterator<(&'a str, u32)> for Terms {
    fn from_iter<I: IntoIterator<Item = (&'a str, u32)>>(terms: I) -> Self {
        let mut all = Terms::default();
        for (term, frequency) in terms {
            all.text.push_str(term);
            all.ends.push((all.text.len() as u32, frequency));
        }
        all.text.shrink_to_fit();
        all.ends.shrink_to_fit();
        all
    }
}

/// Longer titles are headlines, which nobody types.
const LONGEST_TITLE: usize = 40;

/// Hindi words often typed in Latin letters. No page has many of them, but they
/// are not misspelled English either.
const HINGLISH: &[&str] = &[
    "aaya", "accha", "acchi", "achha", "achhe", "acha", "ache", "achi", "apna", "apne", "aur", "banaye", "banane",
    "bahut", "batao", "bataye", "chahiye", "gharelu", "hain", "hota", "hoti", "hote", "iska", "iske", "kaam", "kahan",
    "kaise", "kaisa", "kaisi", "kare", "karen", "karna", "karne", "karta", "karte", "kaun", "kaunsa", "kaunse", "kaunsi",
    "konsa", "konsi", "kitna", "kitne", "kitni", "kiska", "kisko", "kisne", "kyon", "kyun", "kyunki", "liye", "matlab",
    "mein", "mera", "mere", "meri", "nahi", "nahin", "naya", "nuskhe", "raha", "rahe", "rahi", "sabse", "sasta", "saste",
    "upay", "wala", "wale", "wali", "yahan",
];

impl Autocomplete {
    /// Builds suggestions from every term that still occurs in a document.
    /// Terms are weighted by how many documents contain them (a cheap proxy
    /// for how "common" / useful a completion is).
    pub fn build(index: &Index) -> Self {
        Self::build_from(index, |_| true)
    }

    /// Like [`Autocomplete::build`], but only from the documents `include`
    /// accepts, so that suggestions for one source never reveal words that
    /// occur only in another.
    pub fn build_from(index: &Index, include: impl Fn(DocId) -> bool) -> Self {
        // Reading the documents of every word of a large index is slow. If
        // hardly any are left out, a word in more documents than that is
        // certainly in one that stays, and how many it is in barely changes.
        let left_out = index.store.iter().filter(|(id, _)| !include(*id)).count();
        let hardly_any = left_out * 1000 <= index.store.len();
        let terms = index
            .vocabulary
            .sorted()
            .iter()
            .filter_map(|&id| {
                let frequency = index.inverted.peek(id, |postings| {
                    if left_out == 0 || hardly_any && postings.document_frequency() > left_out {
                        postings.document_frequency()
                    } else {
                        postings.doc_ids().iter().filter(|&&doc| include(doc)).count()
                    }
                })? as u32;
                let term = index.vocabulary.term_for_id(id)?;
                (frequency > 0).then_some((term, frequency))
            })
            .collect();
        let mut titles: Vec<(Box<str>, f32)> = index
            .web
            .iter()
            .filter(|(id, _)| include(*id))
            .filter_map(|(_, page)| {
                let ends = [" - ", " | ", " (", " — "];
                let end = ends.iter().filter_map(|end| page.title.find(end)).min().unwrap_or(page.title.len());
                let title = crate::text::normalize(page.title[..end].trim());
                (!title.is_empty() && title.len() <= LONGEST_TITLE).then(|| (title.into(), page.pagerank))
            })
            .collect();
        titles.sort_unstable_by(|a, b| a.0.cmp(&b.0).then_with(|| b.1.total_cmp(&a.1)));
        titles.dedup_by(|next, kept| next.0 == kept.0);
        Autocomplete { terms, titles }
    }

    /// Returns up to `limit` vocabulary terms starting with `prefix`, most
    /// widely used first, then alphabetically.
    pub fn suggest(&self, prefix: &str, limit: usize) -> Vec<String> {
        let prefix = crate::text::normalize(prefix);
        let from = self.terms.partition_point(|term| term < &*prefix);
        let to = self.terms.partition_point(|term| term < &*prefix || term.starts_with(&prefix));
        let mut matches: Vec<(&str, u32)> = (from..to).map(|at| self.terms.get(at)).collect();
        let order = |a: &(&str, u32), b: &(&str, u32)| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0));
        if limit < matches.len() {
            matches.select_nth_unstable_by(limit, order);
            matches.truncate(limit);
        }
        matches.sort_unstable_by(order);
        let mut suggestions = self.titles_starting_with(&prefix, limit);
        for (term, _) in matches {
            if suggestions.len() >= limit {
                break;
            }
            if !suggestions.iter().any(|title| title == term) {
                suggestions.push(term.to_string());
            }
        }
        suggestions
    }

    fn titles_starting_with(&self, prefix: &str, limit: usize) -> Vec<String> {
        // One letter says too little to rank thousands of titles for.
        if prefix.chars().count() < 2 {
            return Vec::new();
        }
        let from = self.titles.partition_point(|(title, _)| **title < *prefix);
        let count = self.titles[from..].partition_point(|(title, _)| title.starts_with(prefix));
        let mut matches: Vec<&(Box<str>, f32)> = self.titles[from..from + count].iter().collect();
        matches.sort_unstable_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        matches.into_iter().take(limit).map(|(title, _)| title.to_string()).collect()
    }

    /// Subjects that start with the whole query and go on: "solar" leads to
    /// "solar eclipse".
    pub fn continuations(&self, query: &str, limit: usize) -> Vec<String> {
        self.titles_starting_with(&format!("{} ", crate::text::normalize(query.trim())), limit)
    }

    /// The query with every unknown word replaced by the closest known one,
    /// or `None` if there is nothing to correct. Only plain words change:
    /// quotes, filters and operators stay exactly as typed.
    pub fn correct(&self, query: &str) -> Option<String> {
        let mut changed = false;
        let words: Vec<String> = query
            .split_whitespace()
            .map(|word| match self.closest(word) {
                Some(better) => {
                    changed = true;
                    better.to_string()
                }
                None => word.to_string(),
            })
            .collect();
        changed.then(|| words.join(" "))
    }

    fn closest(&self, word: &str) -> Option<&str> {
        let length = word.chars().count();
        if length < 4 || !word.chars().all(char::is_alphabetic) || matches!(word, "NEAR") || HINGLISH.contains(&&*word.to_lowercase()) {
            return None;
        }
        let word = crate::text::normalize(word);
        let frequency_of = |word: &str| {
            let at = self.terms.partition_point(|term| term < word);
            if at < self.terms.len() && self.terms.get(at).0 == word { self.terms.get(at).1 } else { 0 }
        };
        // In a large index, a word on a page or two is most likely a typo
        // itself, unless some page is called that.
        let too_rare = (self.titles.len() / 20_000) as u32;
        let is_title = || self.titles.binary_search_by(|(title, _)| (**title).cmp(&word)).is_ok();
        let own_frequency = frequency_of(&word);
        let is_typo = own_frequency <= too_rare && !is_title();
        // A real word can be rare too, so only much more common ones count.
        const MUCH_MORE: u32 = 200;
        let least = if own_frequency > 0 { own_frequency * MUCH_MORE } else { too_rare + 1 };
        // Searching for "vaccines" finds "vaccine", so it needs no correction.
        if !is_typo || crate::text::other_forms(&word).iter().any(|form| frequency_of(form) > too_rare) {
            return None;
        }
        // Two changes in a short word make a different word, not a typo.
        let mut matcher = crate::spellcheck::BoundedLevenshtein::new(&word, if length < 7 { 1 } else { 2 });
        let first = word.chars().next();
        let letters_of = |word: &str| {
            let mut letters: Vec<char> = word.chars().collect();
            letters.sort_unstable();
            letters
        };
        let letters = letters_of(&word);
        self.terms
            .iter()
            .filter(|(_, frequency)| *frequency >= least)
            .filter(|(term, _)| term.chars().all(char::is_alphabetic))
            .filter_map(|(term, frequency)| {
                // A word ten times as common is worth one more change:
                // "langauge" means "language", not the French "langage".
                // People also rarely get the first letter wrong.
                let mut changes = matcher.distance(term)? as i32;
                changes += i32::from(term.chars().next() != first);
                // Letters in the wrong order are a typo, not another word.
                changes -= i32::from(letters_of(term) == letters);
                Some((10f64.powi(changes) / frequency.max(1) as f64, term))
            })
            .min_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(b.1)))
            .map(|(_, term)| term)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn corrects_only_unknown_plain_words() {
        let words = Autocomplete {
            terms: [("langage", 1), ("language", 90), ("languages", 2), ("programming", 5), ("rest", 1), ("rust", 7)]
                .into_iter()
                .collect(),
            titles: [("you tube", 1.0), ("youth", 0.5), ("youtube", 9.0)].map(|(t, w)| (t.into(), w)).into(),
        };
        assert_eq!(words.correct("Rust programing langauge").unwrap(), "Rust programming language");
        assert_eq!(words.correct("rusk").unwrap(), "rust");
        assert_eq!(words.correct("rust language"), None);
        assert_eq!(words.correct("\"langauge\" site:langauge.org -langauge"), None);
        assert_eq!(words.correct("zebra"), None);
        assert_eq!(words.suggest("you", 2), ["youtube", "you tube"]);
        assert_eq!(words.suggest("lang", 2), ["language", "languages"]);
        assert_eq!(words.continuations("You ", 5), ["you tube"]);
    }

    #[test]
    fn history_save_replaces_existing_data_without_temp_files() {
        let dir = std::env::temp_dir().join(format!(
            "nexus-history-atomic-test-{}-{}",
            std::process::id(),
            HISTORY_SAVE_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let path = dir.join("history.nxh");
        let mut first = SearchHistory::default();
        first.record("first");
        first.save(&path).unwrap();

        let mut replacement = SearchHistory::default();
        replacement.record("rust search");
        replacement.record("rust search");
        replacement.save(&path).unwrap();

        let loaded = SearchHistory::load(&path).unwrap();
        assert_eq!(loaded.recent(5), vec!["rust search"]);
        assert_eq!(loaded.popular(5), vec!["rust search"]);
        let entries: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(entries, vec![std::ffi::OsString::from("history.nxh")]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn suggests_live_terms_by_prefix_most_common_first() {
        let mut index = Index::new();
        let add = |index: &mut Index, name: &str, content: &str| {
            index.index_document(crate::document::Document {
                metadata: crate::document::DocumentMetadata {
                    path: name.into(),
                    file_name: name.to_string(),
                    extension: "txt".to_string(),
                    size_bytes: 0,
                    modified_unix: 0,
                    token_count: 0,
                    acl: crate::entity::Acl::public(),
                },
                content: content.to_string(),
            })
        };
        add(&mut index, "a", "rust rusty java");
        add(&mut index, "b", "rusty rustacean");
        let removed = add(&mut index, "c", "rustic");
        index.remove_document(removed);

        let autocomplete = Autocomplete::build(&index);
        assert_eq!(autocomplete.suggest("RUS", 10), vec!["rusty", "rust", "rustacean"]);
        assert_eq!(autocomplete.suggest("rus", 1), vec!["rusty"]);
        assert!(autocomplete.suggest("rus", 0).is_empty());
        assert!(autocomplete.suggest("xyz", 10).is_empty());
    }
}
