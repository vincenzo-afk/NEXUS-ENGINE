//! Boolean query evaluation.
//!
//! Turns a [`QueryNode`] tree into the matching documents, sorted by ID, each
//! with the terms that matched and how often. Posting lists are already sorted
//! by document, so AND/OR/NOT are merges over sorted arrays; nothing is hashed
//! or allocated per document.

use crate::document::DocId;
use crate::index::posting::PostingList;
use crate::index::vocabulary::TermId;
use crate::index::Index;
use crate::query::{CompareOp, QueryNode};
use crate::spellcheck::BoundedLevenshtein;
use crate::text::{is_question_word, is_unindexable};
use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};

/// One query term's occurrences in one document.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct Hit {
    /// Index into [`Evaluator::terms`].
    pub term: u32,
    pub frequency: u32,
}

/// A matching document. Its hits are `MatchSet::hits[first..first + count]`.
#[derive(Debug, Clone, Copy)]
pub(super) struct Match {
    pub doc_id: DocId,
    first: u32,
    count: u32,
    pub exact_phrase: bool,
}

/// Matching documents in ascending ID order.
#[derive(Debug, Default)]
pub(super) struct MatchSet {
    pub docs: Vec<Match>,
    hits: Vec<Hit>,
}

impl MatchSet {
    pub fn hits(&self, m: &Match) -> &[Hit] {
        &self.hits[m.first as usize..(m.first + m.count) as usize]
    }

    /// Appends a document; IDs must be pushed in ascending order.
    fn push(&mut self, doc_id: DocId, exact_phrase: bool, hits: &[Hit]) {
        let first = self.hits.len() as u32;
        self.hits.extend_from_slice(hits);
        self.docs.push(Match { doc_id, first, count: hits.len() as u32, exact_phrase });
    }

    /// Adds hits to the last document, summing frequencies of repeated terms.
    fn merge_into_last(&mut self, exact_phrase: bool, hits: &[Hit]) {
        let last = self.docs.last_mut().expect("a document was pushed");
        last.exact_phrase |= exact_phrase;
        for hit in hits {
            let existing = &mut self.hits[last.first as usize..];
            match existing.iter_mut().find(|h| h.term == hit.term) {
                Some(h) => h.frequency += hit.frequency,
                None => {
                    self.hits.push(*hit);
                    last.count += 1;
                }
            }
        }
    }

    fn from_docs(doc_ids: impl Iterator<Item = DocId>) -> Self {
        let docs = doc_ids
            .map(|doc_id| Match { doc_id, first: 0, count: 0, exact_phrase: false })
            .collect();
        MatchSet { docs, hits: Vec::new() }
    }
}

/// A distinct word that took part in the query.
pub(super) struct QueryTerm<'a> {
    /// The word as indexed, along with its other forms if they counted as
    /// the same word ("vaccines", "vaccine").
    pub forms: Vec<&'a str>,
    pub document_frequency: usize,
}

/// "tcp vs udp".
pub(super) fn is_comparison(word: &str) -> bool {
    matches!(word, "vs" | "versus")
}

const ORDINALS: &[&str] = &["second", "third", "fourth", "fifth", "sixth", "seventh", "2nd", "3rd"];

/// The words of a query in the order they were typed, for finding pages
/// that have them side by side.
pub(super) struct WordOrder<'a> {
    /// Each indexed word's place in the query and the postings of its forms.
    words: Vec<(u32, Vec<&'a PostingList>)>,
    /// Where "born" occurs, if the query asks who somebody is.
    born: Option<&'a PostingList>,
    /// The words that say "most", if any, and where "second" and the like are.
    superlatives: Vec<&'a PostingList>,
    ordinals: Vec<&'a PostingList>,
    /// Where "because" and the like are, if the query asks why.
    reasons: Vec<&'a PostingList>,
    /// The place of the "of" in "capital of japan".
    of: Option<u32>,
    /// Where "born" occurs, for telling biographies apart if there is an "of".
    births: Option<&'a PostingList>,
}

/// Words that introduce a reason.
const REASONS: &[&str] =
    &["because", "due", "cause", "causes", "caused", "causing", "reason", "reasons", "result", "results", "explains", "explanation"];

fn positions_in<'a>(lists: &[&'a PostingList], doc_id: DocId) -> Vec<u32> {
    let found = lists.iter().filter_map(|list| Some(list.positions(list.doc_ids().binary_search(&doc_id).ok()?)));
    let mut positions: Vec<u32> = found.flatten().copied().collect();
    positions.sort_unstable();
    positions
}

/// Biographies say early on when somebody was born.
fn is_biography(born: Option<&PostingList>, doc_id: DocId) -> bool {
    const EARLY: u32 = 200;
    let first = |list: &PostingList| list.positions(list.doc_ids().binary_search(&doc_id).ok()?).first().copied();
    born.and_then(first).is_some_and(|position| position < EARLY)
}

fn distance_to(positions: &[u32], from: u32) -> u32 {
    let after = positions.partition_point(|position| *position < from);
    let near = positions[after.saturating_sub(1)..].iter().take(2);
    near.map(|position| position.abs_diff(from)).min().unwrap_or(u32::MAX)
}

impl WordOrder<'_> {
    /// Whether the query asks why, and the document gives a reason in the
    /// same breath as most of the query's words.
    pub fn is_explained(&self, doc_id: DocId) -> bool {
        const NEAR: u32 = 15;
        let reasons = positions_in(&self.reasons, doc_id);
        let words: Vec<Vec<u32>> = self.words.iter().map(|(_, lists)| positions_in(lists, doc_id)).collect();
        reasons.iter().any(|reason| {
            let near = words.iter().filter(|positions| distance_to(positions, *reason) <= NEAR).count();
            near * 3 >= words.len() * 2
        })
    }

    pub fn asks_why(&self) -> bool {
        !self.reasons.is_empty()
    }

    /// Whether the document opens by saying that something is what the query
    /// asks for: "Tokyo is the capital and most populous city of Japan" for
    /// "capital of japan". The first `skipped` words are its title. If that has
    /// words of the query, the page is about capitals or Japan, not the answer.
    /// Biographies do not count: many people were king of England.
    /// `is_called_so` is whether the query is the title or another name of it.
    pub fn is_answer(&self, doc_id: DocId, skipped: u32, is_called_so: bool) -> bool {
        // Further on, airports say which capital they are near.
        const EARLY: u32 = 14;
        const NEAR: u32 = 6;
        let Some(of) = self.of else { return false };
        let Some((_, what)) = self.words.iter().find(|(place, _)| place + 1 == of) else { return false };
        let whose: Vec<Vec<u32>> =
            self.words.iter().filter(|(place, _)| *place > of).map(|(_, lists)| positions_in(lists, doc_id)).collect();
        let what = positions_in(what, doc_id);
        let is_named = |positions: &Vec<u32>| positions.first().is_some_and(|at| *at < skipped);
        if whose.is_empty() || is_named(&what) || whose.iter().any(is_named) || is_biography(self.births, doc_id) {
            return false;
        }
        is_called_so || what.iter().take_while(|at| **at < skipped + EARLY).any(|at| {
            whose.iter().all(|positions| positions.iter().any(|after| after > at && after - at <= NEAR))
        })
    }

    /// How many neighbouring words of the query are neighbours in the
    /// document too, from `0.0` to `1.0`. Words that are not indexed still
    /// take up a place: "capital of india" is `capital`, anything, `india`.
    pub fn kept_by(&self, doc_id: DocId) -> f32 {
        let positions: Vec<Vec<&[u32]>> = self
            .words
            .iter()
            .map(|(_, lists)| {
                let found = lists.iter().filter_map(|list| {
                    Some(list.positions(list.doc_ids().binary_search(&doc_id).ok()?))
                });
                found.collect()
            })
            .collect();
        let kept = (1..self.words.len()).filter(|&i| {
            let distance = self.words[i].0 - self.words[i - 1].0;
            positions[i - 1].iter().any(|before| {
                before.iter().any(|position| {
                    positions[i].iter().any(|after| after.binary_search(&(position + distance)).is_ok())
                })
            })
        });
        kept.count() as f32 / (self.words.len() - 1).max(1) as f32
    }

    /// Whether the query asks for a person and the document is about one:
    /// biographies say early on when somebody was born.
    pub fn is_person_asked_for(&self, doc_id: DocId) -> bool {
        is_biography(self.born, doc_id)
    }

    /// Whether the document first says that something is the second or third
    /// largest when the query asks for the largest.
    pub fn is_runner_up(&self, doc_id: DocId, skipped: u32) -> bool {
        let positions = |list: &&'_ PostingList| Some(list.positions(list.doc_ids().binary_search(&doc_id).ok()?).to_vec());
        let first = self.superlatives.iter().filter_map(positions).flatten().filter(|at| *at >= skipped).min();
        first.is_some_and(|at| self.ordinals.iter().filter_map(positions).any(|found| found.binary_search(&(at.wrapping_sub(1))).is_ok()))
    }

    /// How many words after the first `skipped` one has to read until every
    /// word of the query has been mentioned. `None` if one never is.
    pub fn all_said_within(&self, doc_id: DocId, skipped: u32) -> Option<u32> {
        let first = |lists: &Vec<&PostingList>| {
            let positions = lists.iter().filter_map(|list| {
                let positions = list.positions(list.doc_ids().binary_search(&doc_id).ok()?);
                positions.get(positions.partition_point(|position| *position < skipped)).copied()
            });
            positions.min()
        };
        let mut last = 0;
        for (_, lists) in &self.words {
            last = last.max(first(lists)? - skipped);
        }
        Some(last)
    }
}

/// A word of a query that [`Evaluator::evaluate_loosely`] did not insist on.
pub(super) struct OptionalWord<'a> {
    pub text: &'a str,
    /// Its place in [`Evaluator::terms`]; `None` if no document has it.
    pub slot: Option<u32>,
}

type Filter<'a> = Box<dyn Fn(DocId) -> bool + 'a>;

pub(super) struct Evaluator<'a> {
    index: &'a Index,
    now_unix: i64,
    /// Every term seen so far; [`Hit::term`] points in here.
    pub terms: Vec<QueryTerm<'a>>,
    slots: HashMap<TermId, u32>,
    /// Slots of words that matched in several forms, by the sorted IDs.
    group_slots: HashMap<Vec<TermId>, u32>,
    /// Whether words match only as typed; see [`QueryNode::Not`].
    exact: bool,
    /// The words that documents may lack, if that was allowed.
    pub optional: Vec<OptionalWord<'a>>,
}

impl<'a> Evaluator<'a> {
    pub fn new(index: &'a Index, now_unix: i64) -> Self {
        Evaluator {
            index,
            now_unix,
            terms: Vec::new(),
            slots: HashMap::new(),
            group_slots: HashMap::new(),
            exact: false,
            optional: Vec::new(),
        }
    }

    /// Like [`Self::evaluate`], but if few documents contain every word of
    /// the query, returns those with any of them. Phrases, filters and
    /// exclusions always hold. Fills in [`Self::optional`] so that the caller
    /// can rank incomplete matches by what they lack.
    pub fn evaluate_loosely(&mut self, node: &'a QueryNode) -> MatchSet {
        const ENOUGH: usize = 10;
        let strict = self.evaluate(node);
        let mut clauses = Vec::new();
        flatten(node, &mut clauses);
        let (mut words, required): (Vec<_>, Vec<_>) =
            clauses.into_iter().partition(|clause| matches!(clause, QueryNode::Term(_)));
        // Pages about one side of a comparison need not mention the other.
        let compares = words.iter().any(|word| matches!(word, QueryNode::Term(w) if is_comparison(w)));
        words.retain(|word| !matches!(word, QueryNode::Term(w) if is_unindexable(w) || is_question_word(w)));
        if (strict.docs.len() >= ENOUGH && !compares) || words.len() < 2 {
            return strict;
        }
        let mut found = MatchSet::default();
        for word in words {
            let QueryNode::Term(text) = word else { continue };
            let (slot, documents) = match self.word(text) {
                Some((slot, lists)) => (Some(slot), any_form(slot, &lists)),
                None => (None, MatchSet::default()),
            };
            self.optional.push(OptionalWord { text, slot });
            found = union(found, documents);
        }
        for clause in required {
            found = if let Some(filter) = self.filter(clause) {
                found.docs.retain(|m| filter(m.doc_id));
                found
            } else if let QueryNode::Not(inner) = clause {
                let excluded = self.excluded(inner);
                subtract(found, &excluded)
            } else {
                intersect(&found, &self.evaluate(clause))
            };
        }
        found
    }

    /// `None` if the query has no plain words.
    pub fn word_order(&mut self, node: &'a QueryNode) -> Option<WordOrder<'a>> {
        let mut clauses = Vec::new();
        flatten(node, &mut clauses);
        let mut words = Vec::new();
        let typed = clauses.iter().filter_map(|clause| match clause {
            QueryNode::Term(word) => Some(word),
            _ => None,
        });
        let mut asks_who = false;
        let mut asks_why = false;
        let mut of = None;
        let mut superlatives = Vec::new();
        let mut has_ordinal = false;
        for (place, word) in typed.enumerate() {
            asks_who |= place == 0 && word == "who";
            asks_why |= place == 0 && word == "why";
            if word == "of" {
                of = of.or(Some(place as u32));
            }
            if is_unindexable(word) || is_question_word(word) {
                continue;
            }
            has_ordinal |= ORDINALS.contains(&word.as_str());
            if let Some((_, lists)) = self.word(word) {
                if word.len() > 5 && word.ends_with("est") {
                    superlatives.extend(lists.iter().copied());
                }
                words.push((place as u32, lists));
            }
        }
        let ordinals = if superlatives.is_empty() || has_ordinal {
            Vec::new()
        } else {
            ORDINALS.iter().filter_map(|word| self.postings(word).map(|(_, list)| list)).collect()
        };
        // "the who" and "who concert" are about a band.
        let born = if asks_who && words.len() > 1 { self.postings("born").map(|(_, list)| list) } else { None };
        let births = if of.is_some() { self.postings("born").map(|(_, list)| list) } else { None };
        let reasons = if asks_why { REASONS } else { &[] };
        let reasons = reasons.iter().filter_map(|word| self.postings(word).map(|(_, list)| list)).collect();
        (!words.is_empty()).then_some(WordOrder { words, born, superlatives, ordinals, reasons, of, births })
    }

    fn excluded(&mut self, node: &'a QueryNode) -> MatchSet {
        let outer = std::mem::replace(&mut self.exact, true);
        let found = self.evaluate(node);
        self.exact = outer;
        found
    }

    pub fn evaluate(&mut self, node: &'a QueryNode) -> MatchSet {
        if let Some(filter) = self.filter(node) {
            let mut all = self.all_documents();
            all.docs.retain(|m| filter(m.doc_id));
            return all;
        }
        match node {
            QueryNode::Term(term) => match self.word(term) {
                Some((slot, lists)) => any_form(slot, &lists),
                None if is_unindexable(term) => self.called(&[term.as_str()]),
                None => MatchSet::default(),
            },
            QueryNode::Phrase(words) => self.phrase(words),
            QueryNode::Prefix(prefix) => {
                let ids = self.index.vocabulary.with_prefix(prefix);
                self.any_of(ids.iter().copied())
            }
            QueryNode::Wildcard(pattern) => self.wildcard(pattern),
            QueryNode::Fuzzy { term, max_distance } => {
                let mut matcher = BoundedLevenshtein::new(term, *max_distance);
                let ids: Vec<TermId> = self
                    .index
                    .vocabulary
                    .iter()
                    .filter(|(candidate, _)| matcher.distance(candidate).is_some())
                    .map(|(_, id)| id)
                    .collect();
                self.any_of(ids.into_iter())
            }
            QueryNode::And(children) => self.all_of(children),
            QueryNode::Or(children) => children
                .iter()
                .map(|child| self.evaluate(child))
                .reduce(union)
                .unwrap_or_default(),
            QueryNode::Not(inner) => {
                // Leaving out "windows" must not leave out "window".
                let excluded = self.excluded(inner);
                subtract(self.all_documents(), &excluded)
            }
            _ => unreachable!("every remaining node type is a filter"),
        }
    }

    /// Web pages called exactly `words`, or with all of them in a row in their
    /// title if they are many. For names made of words that are not indexed:
    /// "to be or not to be".
    fn called(&self, words: &[&str]) -> MatchSet {
        const MANY: usize = 4;
        let wanted = words.iter().copied().filter(|word| word.chars().any(char::is_alphanumeric)).collect::<Vec<_>>();
        let Some(first) = wanted.first() else { return MatchSet::default() };
        let name = wanted.join(" ");
        let within = format!(" {name} ");
        let plain = |text: &str| crate::text::words(text).map(|(_, word)| word).collect::<Vec<_>>().join(" ");
        let mut found = self.all_documents();
        found.docs.retain(|m| {
            let Some(web) = self.index.web.get(m.doc_id) else { return false };
            let (title, _) = self.index.store.lowercase_names(m.doc_id).unwrap_or_default();
            if title.contains(first) {
                let end = [" - ", " | ", " ("].iter().filter_map(|mark| title.find(mark)).min();
                if plain(&title[..end.unwrap_or(title.len())]) == name
                    || wanted.len() >= MANY && format!(" {} ", plain(title)).contains(&within)
                {
                    return true;
                }
            }
            web.meta_description.lines().any(|other| {
                // Lengths differ only by punctuation; most names fail here.
                other.len() >= name.len() && other.len() < name.len() + 6 && plain(&other.to_lowercase()) == name
            })
        });
        found
    }

    fn all_documents(&self) -> MatchSet {
        let mut ids: Vec<DocId> = self.index.store.iter().map(|(id, _)| id).collect();
        ids.sort_unstable();
        MatchSet::from_docs(ids.into_iter())
    }

    fn slot(&mut self, id: TermId, list: &PostingList) -> u32 {
        let index = self.index;
        let terms = &mut self.terms;
        *self.slots.entry(id).or_insert_with(|| {
            terms.push(QueryTerm {
                forms: vec![index.vocabulary.term_for_id(id).unwrap_or_default()],
                document_frequency: list.document_frequency(),
            });
            terms.len() as u32 - 1
        })
    }

    fn postings(&mut self, term: &str) -> Option<(u32, &'a PostingList)> {
        let index = self.index;
        let id = index.vocabulary.get(term)?;
        let list = index.inverted.postings_for(id)?;
        Some((self.slot(id, list), list))
    }

    /// The posting lists of a word and of its other forms, which count as
    /// one term. `None` if no document has any of them.
    fn word(&mut self, word: &str) -> Option<(u32, Vec<&'a PostingList>)> {
        let index = self.index;
        let other_forms = if self.exact { Vec::new() } else { crate::text::other_forms(word) };
        let mut found: Vec<(TermId, &PostingList)> = std::iter::once(word)
            .chain(other_forms.iter().map(String::as_str))
            .filter_map(|form| {
                let id = index.vocabulary.get(form)?;
                Some((id, index.inverted.postings_for(id)?))
            })
            .filter(|(_, list)| list.document_frequency() > 0)
            .collect();
        found.sort_unstable_by_key(|(id, _)| *id);
        let slot = match found.as_slice() {
            // An index from before "c++" was a word of its own has it as "c".
            [] => {
                let letter = word.trim_end_matches(['+', '#']);
                return if letter == word { None } else { self.word(letter) };
            }
            [(id, list)] => self.slot(*id, list),
            _ => {
                let terms = &mut self.terms;
                *self.group_slots.entry(found.iter().map(|(id, _)| *id).collect()).or_insert_with(|| {
                    terms.push(QueryTerm {
                        forms: found
                            .iter()
                            .map(|(id, _)| index.vocabulary.term_for_id(*id).unwrap_or_default())
                            .collect(),
                        // Close enough: most documents with the rarer form
                        // also have the more common one.
                        document_frequency: found
                            .iter()
                            .map(|(_, list)| list.document_frequency())
                            .max()
                            .unwrap_or(0),
                    });
                    terms.len() as u32 - 1
                })
            }
        };
        Some((slot, found.into_iter().map(|(_, list)| list).collect()))
    }

    /// Conjunction. Terms run rarest first, so each step only has to look up
    /// the few documents still in play; filters and exclusions run last, on
    /// what is left.
    fn all_of(&mut self, children: &'a [QueryNode]) -> MatchSet {
        let mut positive = Vec::new();
        let mut excluded = Vec::new();
        let mut filters: Vec<Filter<'a>> = Vec::new();
        let mut skipped = Vec::new();
        // "how do vaccines work": the answer need not say "how". A search
        // made of nothing but such words does mean them.
        let has_subject = children.iter().any(|child| match child {
            QueryNode::Term(term) => !is_unindexable(term) && !is_question_word(term),
            QueryNode::Not(_) => false,
            _ => self.filter(child).is_none(),
        });
        for child in children {
            if let Some(filter) = self.filter(child) {
                filters.push(filter);
            } else if let QueryNode::Not(inner) = child {
                excluded.push(&**inner);
            } else if matches!(child, QueryNode::Term(term) if is_unindexable(term)) {
                // "how to boil an egg": `to` and `an` are never indexed, so
                // requiring them would rule out every document.
                if let QueryNode::Term(term) = child {
                    skipped.push(term.as_str());
                }
            } else if has_subject && matches!(child, QueryNode::Term(term) if is_question_word(term)) {
                continue;
            } else {
                positive.push(child);
            }
        }
        positive.sort_by_key(|child| self.estimate(child));
        let mut result: Option<MatchSet> = None;
        for child in positive {
            result = Some(match (result, child) {
                (None, child) => self.evaluate(child),
                (Some(found), _) if found.docs.is_empty() => return found,
                (Some(found), QueryNode::Term(term)) => match self.word(term) {
                    Some((slot, lists)) => intersect_term(&found, slot, &lists),
                    None => return MatchSet::default(),
                },
                (Some(found), child) => intersect(&found, &self.evaluate(child)),
            });
        }
        let mut result = match result {
            Some(result) => result,
            None if skipped.is_empty() => self.all_documents(),
            None => self.called(&skipped),
        };
        result.docs.retain(|m| filters.iter().all(|filter| filter(m.doc_id)));
        for inner in excluded {
            if result.docs.is_empty() {
                break;
            }
            let excluded = self.excluded(inner);
            result = subtract(result, &excluded);
        }
        result
    }

    /// Upper bound on how many documents `node` matches.
    fn estimate(&self, node: &QueryNode) -> usize {
        let frequency = |term: &str| {
            let id = self.index.vocabulary.get(term)?;
            Some(self.index.inverted.postings_for(id)?.document_frequency())
        };
        match node {
            QueryNode::Term(term) => frequency(term).unwrap_or(0),
            QueryNode::Phrase(words) => words
                .iter()
                .filter(|word| !is_unindexable(word))
                .map(|word| frequency(word).unwrap_or(0))
                .min()
                .unwrap_or(0),
            QueryNode::And(children) => {
                children.iter().map(|c| self.estimate(c)).min().unwrap_or(usize::MAX)
            }
            _ => usize::MAX,
        }
    }

    /// Documents containing at least one of `ids`, for queries that expand to
    /// many concrete terms (prefix, wildcard, fuzzy).
    fn any_of(&mut self, ids: impl Iterator<Item = TermId>) -> MatchSet {
        let index = self.index;
        let mut lists: Vec<(u32, &PostingList)> = Vec::new();
        for id in ids {
            if let Some(list) = index.inverted.postings_for(id) {
                if list.document_frequency() > 0 {
                    lists.push((self.slot(id, list), list));
                }
            }
        }
        match lists.as_slice() {
            [] => return MatchSet::default(),
            [(slot, list)] => return single_term(*slot, list),
            _ => {}
        }

        // Counting sort of all (document, hit) pairs by document.
        let mut next = vec![0u32; index.store.id_bound() as usize + 1];
        for (_, list) in &lists {
            for &doc_id in list.doc_ids() {
                next[doc_id as usize + 1] += 1;
            }
        }
        for i in 1..next.len() {
            next[i] += next[i - 1];
        }
        let total = next[next.len() - 1] as usize;
        let mut docs = Vec::new();
        for doc_id in 0..next.len() - 1 {
            let (first, end) = (next[doc_id], next[doc_id + 1]);
            if end > first {
                docs.push(Match {
                    doc_id: doc_id as DocId,
                    first,
                    count: end - first,
                    exact_phrase: false,
                });
            }
        }
        let mut hits = vec![Hit { term: 0, frequency: 0 }; total];
        for (term, list) in lists {
            for (i, &doc_id) in list.doc_ids().iter().enumerate() {
                let slot = &mut next[doc_id as usize];
                hits[*slot as usize] = Hit { term, frequency: list.term_frequency(i) };
                *slot += 1;
            }
        }
        MatchSet { docs, hits }
    }

    fn wildcard(&mut self, pattern: &str) -> MatchSet {
        // Only terms sharing the literal start of the pattern can match.
        let literal = &pattern[..pattern.find(['*', '?']).unwrap_or(pattern.len())];
        let vocabulary = &self.index.vocabulary;
        let pattern: Vec<char> = pattern.chars().collect();
        let mut text = Vec::new();
        let ids: Vec<TermId> = vocabulary
            .with_prefix(literal)
            .iter()
            .copied()
            .filter(|&id| {
                text.clear();
                text.extend(vocabulary.term_for_id(id).unwrap_or_default().chars());
                wildcard_matches(&pattern, &text)
            })
            .collect();
        self.any_of(ids.into_iter())
    }

    /// Exact contiguous phrase. Stop words are not indexed but do take up a
    /// position, so `"state of the art"` is checked as `state` followed three
    /// positions later by `art`.
    fn phrase(&mut self, words: &[String]) -> MatchSet {
        let mut parts: Vec<(u32, u32, &PostingList)> = Vec::new();
        for (offset, word) in words.iter().enumerate() {
            if is_unindexable(word) {
                continue;
            }
            match self.postings(word) {
                Some((slot, list)) => parts.push((offset as u32, slot, list)),
                None => return MatchSet::default(),
            }
        }
        match parts.as_slice() {
            [] => return self.called(&words.iter().map(String::as_str).collect::<Vec<_>>()),
            [(_, slot, list)] => return single_term(*slot, list),
            _ => {}
        }
        // A leading stop word needs no room before the first indexed one.
        let first_offset = parts[0].0;
        parts.iter_mut().for_each(|(offset, _, _)| *offset -= first_offset);
        // The rarest word decides which documents and positions to try.
        parts.sort_by_key(|(_, _, list)| list.document_frequency());
        let (anchor_offset, _, anchor) = parts[0];

        let mut result = MatchSet::default();
        let mut cursors = vec![0usize; parts.len()];
        let mut hits = Vec::with_capacity(parts.len());
        'documents: for (i, &doc_id) in anchor.doc_ids().iter().enumerate() {
            cursors[0] = i;
            for (cursor, (_, _, list)) in cursors.iter_mut().zip(&parts).skip(1) {
                *cursor = seek(list.doc_ids(), *cursor, doc_id);
                match list.doc_ids().get(*cursor) {
                    None => break 'documents,
                    Some(&found) if found != doc_id => continue 'documents,
                    Some(_) => {}
                }
            }
            let is_phrase = anchor.positions(i).iter().any(|&position| {
                position >= anchor_offset
                    && parts.iter().zip(&cursors).skip(1).all(|((offset, _, list), &cursor)| {
                        let wanted = position - anchor_offset + offset;
                        list.positions(cursor).binary_search(&wanted).is_ok()
                    })
            });
            if is_phrase {
                hits.clear();
                for ((_, term, list), &cursor) in parts.iter().zip(&cursors) {
                    if !hits.iter().any(|h: &Hit| h.term == *term) {
                        hits.push(Hit { term: *term, frequency: list.term_frequency(cursor) });
                    }
                }
                result.push(doc_id, true, &hits);
            }
        }
        result
    }

    /// The per-document test for a metadata filter (or a negated one).
    /// `None` if `node` needs the inverted index.
    fn filter(&self, node: &'a QueryNode) -> Option<Filter<'a>> {
        use QueryNode::*;
        let index = self.index;
        let now = self.now_unix;
        let store = &index.store;
        let web = &index.web;
        Some(match node {
            Not(inner) => {
                let inner = self.filter(inner)?;
                Box::new(move |id| !inner(id))
            }
            // Such as a group of sites.
            Or(children) => {
                let children = children.iter().map(|child| self.filter(child)).collect::<Option<Vec<_>>>()?;
                Box::new(move |id| children.iter().any(|child| child(id)))
            }
            FilterExt(ext) => Box::new(move |id| store.get(id).is_some_and(|m| m.extension == *ext)),
            FilterPath(part) => Box::new(move |id| {
                store.lowercase_names(id).is_some_and(|(_, path)| path.contains(part.as_str()))
            }),
            FilterName(part) => Box::new(move |id| {
                store.lowercase_names(id).is_some_and(|(name, _)| name.contains(part.as_str()))
            }),
            FilterSize(op, size) => {
                Box::new(move |id| store.get(id).is_some_and(|m| compare(m.size_bytes, *op, *size)))
            }
            // The operators read naturally as ages: `modified<7d` means less
            // than seven days old.
            FilterModified(op, age) => Box::new(move |id| {
                store.get(id).is_some_and(|m| compare(now - m.modified_unix, *op, *age))
            }),
            FilterDate(op, date) => Box::new(move |id| {
                store.get(id).is_some_and(|m| compare(m.modified_unix, *op, *date))
            }),
            FilterSite(domain) => Box::new(move |id| {
                web.get(id)
                    .is_some_and(|m| crate::webdoc::is_domain_or_subdomain(&m.domain, domain))
            }),
            FilterLang(lang) => Box::new(move |id| {
                web.get(id).is_some_and(|m| m.lang.as_deref() == Some(lang.as_str()))
            }),
            FilterAuthor(author) => Box::new(move |id| {
                web.get(id).is_some_and(|m| {
                    m.author
                        .as_deref()
                        .is_some_and(|name| name.to_lowercase().contains(author.as_str()))
                })
            }),
            FilterEntity(name) => {
                // Graph sources are document IDs in text form; see
                // `Index::commit`.
                let graph = &index.graph;
                let documents: HashSet<DocId> = graph
                    .entities_containing(name)
                    .into_iter()
                    .flat_map(|entity| graph.sources_of(entity))
                    .filter_map(|source| source.parse().ok())
                    .collect();
                Box::new(move |id| documents.contains(&id) && store.get(id).is_some())
            }
            Term(_) | Phrase(_) | Prefix(_) | Wildcard(_) | Fuzzy { .. } | And(_) => {
                return None
            }
        })
    }
}

fn compare<T: PartialOrd>(value: T, op: CompareOp, threshold: T) -> bool {
    match op {
        CompareOp::GreaterThan => value > threshold,
        CompareOp::LessThan => value < threshold,
        CompareOp::Equal => value == threshold,
    }
}

/// The clauses of a conjunction, including nested ones.
fn flatten<'a>(node: &'a QueryNode, clauses: &mut Vec<&'a QueryNode>) {
    match node {
        QueryNode::And(children) => children.iter().for_each(|child| flatten(child, clauses)),
        _ => clauses.push(node),
    }
}

/// Documents with at least one form of a word, counted as one term.
fn any_form(term: u32, lists: &[&PostingList]) -> MatchSet {
    lists.iter().map(|list| single_term(term, list)).reduce(union).unwrap_or_default()
}

fn single_term(term: u32, list: &PostingList) -> MatchSet {
    let ids = list.doc_ids();
    MatchSet {
        docs: ids
            .iter()
            .enumerate()
            .map(|(i, &doc_id)| Match { doc_id, first: i as u32, count: 1, exact_phrase: false })
            .collect(),
        hits: (0..ids.len())
            .map(|i| Hit { term, frequency: list.term_frequency(i) })
            .collect(),
    }
}

/// First index at or after `from` whose ID is at least `target`. Doubling
/// steps make this cheap both for near neighbours and for long skips.
fn seek(ids: &[DocId], from: usize, target: DocId) -> usize {
    let mut step = 1;
    let mut low = from;
    while low + step <= ids.len() && ids[low + step - 1] < target {
        low += step;
        step *= 2;
    }
    let high = (low + step).min(ids.len());
    low + ids[low..high].partition_point(|&id| id < target)
}

/// The documents of `found` that have the word whose forms are in `lists`.
fn intersect_term(found: &MatchSet, term: u32, lists: &[&PostingList]) -> MatchSet {
    let mut result = MatchSet::default();
    let mut cursors = vec![0; lists.len()];
    for m in &found.docs {
        let mut frequency = 0;
        for (list, at) in lists.iter().zip(&mut cursors) {
            *at = seek(list.doc_ids(), *at, m.doc_id);
            if list.doc_ids().get(*at) == Some(&m.doc_id) {
                frequency += list.term_frequency(*at);
            }
        }
        if frequency > 0 {
            result.push(m.doc_id, m.exact_phrase, found.hits(m));
            result.merge_into_last(false, &[Hit { term, frequency }]);
        }
    }
    result
}

fn intersect(a: &MatchSet, b: &MatchSet) -> MatchSet {
    let mut result = MatchSet::default();
    let (mut i, mut j) = (0, 0);
    while let (Some(x), Some(y)) = (a.docs.get(i), b.docs.get(j)) {
        match x.doc_id.cmp(&y.doc_id) {
            Ordering::Less => i += 1,
            Ordering::Greater => j += 1,
            Ordering::Equal => {
                result.push(x.doc_id, x.exact_phrase, a.hits(x));
                result.merge_into_last(y.exact_phrase, b.hits(y));
                i += 1;
                j += 1;
            }
        }
    }
    result
}

fn union(a: MatchSet, b: MatchSet) -> MatchSet {
    if a.docs.is_empty() {
        return b;
    }
    let mut result = MatchSet::default();
    result.docs.reserve(a.docs.len().max(b.docs.len()));
    result.hits.reserve(a.hits.len() + b.hits.len());
    let (mut i, mut j) = (0, 0);
    loop {
        let order = match (a.docs.get(i), b.docs.get(j)) {
            (Some(x), Some(y)) => x.doc_id.cmp(&y.doc_id),
            (Some(_), None) => Ordering::Less,
            (None, Some(_)) => Ordering::Greater,
            (None, None) => return result,
        };
        if order != Ordering::Greater {
            let x = &a.docs[i];
            result.push(x.doc_id, x.exact_phrase, a.hits(x));
            i += 1;
        }
        if order != Ordering::Less {
            let y = &b.docs[j];
            if order == Ordering::Equal {
                result.merge_into_last(y.exact_phrase, b.hits(y));
            } else {
                result.push(y.doc_id, y.exact_phrase, b.hits(y));
            }
            j += 1;
        }
    }
}

fn subtract(mut from: MatchSet, excluded: &MatchSet) -> MatchSet {
    let mut j = 0;
    from.docs.retain(|m| {
        while excluded.docs.get(j).is_some_and(|e| e.doc_id < m.doc_id) {
            j += 1;
        }
        excluded.docs.get(j).map_or(true, |e| e.doc_id != m.doc_id)
    });
    from
}

/// Matches a glob pattern (`*` = any run of characters, `?` = any single
/// character) against a whole term. On a mismatch only the most recent `*`
/// can usefully absorb more text, so patterns with many stars stay fast.
fn wildcard_matches(pattern: &[char], text: &[char]) -> bool {
    let (mut p, mut t) = (0, 0);
    let mut retry: Option<(usize, usize)> = None;
    while t < text.len() {
        match pattern.get(p) {
            Some('*') => {
                retry = Some((p + 1, t));
                p += 1;
            }
            Some(&c) if c == '?' || c == text[t] => {
                p += 1;
                t += 1;
            }
            _ => match retry {
                Some((after_star, consumed)) => {
                    retry = Some((after_star, consumed + 1));
                    p = after_star;
                    t = consumed + 1;
                }
                None => return false,
            },
        }
    }
    pattern[p..].iter().all(|&c| c == '*')
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::document::{Document, DocumentMetadata};
    use rand::{Rng, SeedableRng};
    use std::collections::BTreeSet;
    use std::path::PathBuf;

    fn glob(pattern: &str, text: &str) -> bool {
        let chars = |s: &str| s.chars().collect::<Vec<_>>();
        wildcard_matches(&chars(pattern), &chars(text))
    }

    #[test]
    fn glob_matching_basics() {
        assert!(glob("wor?d", "world"));
        assert!(glob("pars*", "parser"));
        assert!(glob("*ing", "parsing"));
        assert!(glob("*a*b", "xxaxxbxab"));
        assert!(glob("**", ""));
        assert!(!glob("wor?d", "words"));
        assert!(!glob("a?", "a"));
    }

    #[test]
    fn many_stars_do_not_backtrack_exponentially() {
        let pattern = "*a".repeat(30) + "*b";
        assert!(!glob(&pattern, &"a".repeat(200)));
    }

    #[test]
    fn seek_finds_the_first_id_not_below_the_target() {
        let ids: Vec<DocId> = (0..100).map(|i| i * 3).collect();
        for from in [0, 1, 50, 99, 100] {
            for target in 0..310 {
                let expected = from + ids[from..].partition_point(|&id| id < target);
                assert_eq!(seek(&ids, from, target), expected);
            }
        }
    }

    /// Checks the evaluator against a direct, obviously-correct definition of
    /// each operator on random documents and random query trees.
    #[test]
    fn agrees_with_a_naive_evaluator_on_random_queries() {
        const WORDS: &[&str] = &["alpha", "alps", "beta", "bet", "gamma", "delta", "deltas", "the", "of"];
        let mut rng = rand::rngs::StdRng::seed_from_u64(11);
        let mut index = Index::new();
        let mut documents: Vec<(DocId, Vec<&str>)> = Vec::new();
        for i in 0..60 {
            let words: Vec<&str> =
                (0..rng.gen_range(1..9)).map(|_| WORDS[rng.gen_range(0..WORDS.len())]).collect();
            let metadata = DocumentMetadata {
                path: PathBuf::from(format!("/{i}.txt")),
                file_name: format!("{i}.txt"),
                extension: if i % 3 == 0 { "md" } else { "txt" }.to_string(),
                size_bytes: 0,
                modified_unix: 0,
                token_count: 0,
                acl: crate::entity::Acl::public(),
            };
            let id = index.index_document(Document { metadata, content: words.join(" ") });
            documents.push((id, words));
        }
        for victim in [3, 17, 40] {
            index.remove_document(victim);
            documents.retain(|(id, _)| *id != victim);
        }

        fn random_query(rng: &mut impl Rng, depth: u32) -> QueryNode {
            let word = |rng: &mut dyn rand::RngCore| WORDS[rng.gen_range(0..WORDS.len())].to_string();
            match rng.gen_range(0..if depth == 0 { 6 } else { 9 }) {
                0 | 1 => QueryNode::Term(word(rng)),
                2 => QueryNode::Phrase((0..rng.gen_range(1..4)).map(|_| word(rng)).collect()),
                3 => QueryNode::Prefix(word(rng)[..2].to_string()),
                4 => QueryNode::Fuzzy { term: word(rng), max_distance: 1 },
                5 => QueryNode::FilterExt("md".to_string()),
                6 => QueryNode::And((0..3).map(|_| random_query(rng, depth - 1)).collect()),
                7 => QueryNode::Or((0..3).map(|_| random_query(rng, depth - 1)).collect()),
                _ => QueryNode::Not(Box::new(random_query(rng, depth - 1))),
            }
        }

        fn naive(node: &QueryNode, id: DocId, words: &[&str]) -> bool {
            check(node, id, words, false)
        }

        fn check(node: &QueryNode, id: DocId, words: &[&str], exact: bool) -> bool {
            let indexed = |word: &&str| !is_unindexable(word);
            let distance = crate::spellcheck::levenshtein_distance;
            match node {
                QueryNode::Term(t) => words.iter().filter(|w| indexed(w)).any(|w| {
                    w == t || !exact && w.trim_end_matches('s') == t.trim_end_matches('s') && w.starts_with("delta")
                }),
                QueryNode::Prefix(p) => words.iter().filter(|w| indexed(w)).any(|w| w.starts_with(p)),
                QueryNode::Fuzzy { term, max_distance } => {
                    words.iter().filter(|w| indexed(w)).any(|w| distance(term, w) <= *max_distance)
                }
                QueryNode::Phrase(phrase) => {
                    // Stop words match any single position; ones at either
                    // end add nothing to check.
                    let kept: Vec<(usize, &String)> =
                        phrase.iter().enumerate().filter(|(_, w)| !is_unindexable(w)).collect();
                    let Some(&(first, _)) = kept.first() else { return false };
                    (0..words.len()).any(|at| {
                        kept.iter().all(|(o, w)| words.get(at + o - first) == Some(&w.as_str()))
                    })
                }
                QueryNode::FilterExt(_) => id % 3 == 0,
                QueryNode::And(children) => {
                    let skip = |c: &&QueryNode| !matches!(c, QueryNode::Term(t) if is_unindexable(t));
                    let kept: Vec<_> = children.iter().filter(skip).collect();
                    let only_negative = kept.iter().all(|c| {
                        matches!(c, QueryNode::Not(_) | QueryNode::FilterExt(_))
                    });
                    if only_negative && kept.len() < children.len() {
                        return false;
                    }
                    kept.iter().all(|c| check(c, id, words, exact))
                }
                QueryNode::Or(children) => children.iter().any(|c| check(c, id, words, exact)),
                QueryNode::Not(inner) => !check(inner, id, words, true),
                _ => unreachable!(),
            }
        }

        for _ in 0..3000 {
            let query = random_query(&mut rng, 2);
            let mut evaluator = Evaluator::new(&index, 0);
            let found = evaluator.evaluate(&query);
            let ids: Vec<DocId> = found.docs.iter().map(|m| m.doc_id).collect();
            assert!(ids.windows(2).all(|pair| pair[0] < pair[1]), "unsorted: {query:?}");
            let expected: BTreeSet<DocId> = documents
                .iter()
                .filter(|(id, words)| naive(&query, *id, words))
                .map(|(id, _)| *id)
                .collect();
            assert_eq!(ids, expected.into_iter().collect::<Vec<_>>(), "query: {query:?}");
            for m in &found.docs {
                let mut terms: Vec<u32> = found.hits(m).iter().map(|h| h.term).collect();
                terms.sort_unstable();
                terms.dedup();
                assert_eq!(terms.len(), found.hits(m).len(), "duplicate hit: {query:?}");
            }
        }
    }
}
