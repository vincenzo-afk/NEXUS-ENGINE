//! A personal knowledge graph across indexed sources: extracts entity
//! mentions (people, organizations, concepts) from documents, links
//! entities that co-occur in the same document, and answers "what did I
//! read about X" / "what's connected to X" style queries by walking that
//! graph rather than just doing a keyword search.
//!
//! **Read this before assuming "entity recognition" means a trained NER
//! model.** It doesn't, here. A real neural NER model (or even a
//! decent statistical CRF-based one) needs labeled training data and a
//! model file this repository doesn't have — see `crate::classify`'s
//! module doc comment for the same tradeoff made the same way. What's
//! implemented is a transparent, rule-based entity extractor
//! ([`extract_entities`]): capitalized multi-word sequences as candidate
//! Person/Organization mentions, a small closed set of pattern types
//! (email addresses, dates, code-identifier-shaped tokens as
//! `Concept::Code`), and frequency-based promotion of a candidate to a
//! "real" entity only once it's been seen more than once. This will
//! miss lowercase entity names, will occasionally promote a
//! capitalized-first-word-of-a-sentence false positive, and does not
//! disambiguate two different people who happen to share a name. It is
//! good enough to build a genuinely useful "what have I encountered
//! about X across my files" graph; it is not the same thing as
//! "understands language."
//!
//! ## Cross-source integration
//! This operates on `(source_id, text, timestamp)` triples, deliberately
//! not on any one source-specific type, so it can be fed from local
//! files, browser history titles ([`crate::extract::browser_history`]),
//! and email subjects/bodies ([`crate::extract::email`]) uniformly —
//! see [`GraphBuilder::ingest`].

use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};

/// A document can contain thousands of identifier-shaped tokens, but a
/// co-occurrence graph has one potential edge for every pair of entities.
/// Limiting the source set keeps a pathological/generated source from
/// turning the otherwise useful graph into a quadratic memory allocation.
const MAX_ENTITIES_PER_SOURCE: usize = 32;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum EntityKind {
    /// A capitalized multi-word or single-word proper-noun-shaped mention
    /// not otherwise classified — covers both people and organizations,
    /// since a rule-based extractor genuinely cannot reliably tell "Sarah
    /// Chen" (person) from "Acme Corp" (organization) apart without a
    /// real NER model; keeping them one kind is honest about that limit
    /// rather than guessing a split that would often be wrong.
    ProperNoun,
    EmailAddress,
    /// A lowercase, code-identifier-shaped token (`snake_case`,
    /// `camelCase`, or containing `::`/`.`) — a cheap proxy for "this
    /// document is talking about a specific function/module/API," useful
    /// for a "what did I read about `tokio::spawn`" query.
    CodeIdentifier,
}

/// One occurrence of an entity in one source.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Mention {
    source: u32,
    timestamp_unix: i64,
}

/// One node in the knowledge graph: a canonical entity name plus every
/// place it was mentioned.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Entity {
    pub name: String,
    pub kind: EntityKind,
    mentions: Vec<Mention>,
}

impl Entity {
    pub fn mention_count(&self) -> usize {
        self.mentions.len()
    }

    pub fn last_seen_unix(&self) -> i64 {
        self.mentions.iter().map(|m| m.timestamp_unix).max().unwrap_or(0)
    }
}

/// Extracts candidate entity mentions from raw text. Returns
/// `(canonical_name, kind)` pairs; a caller (typically
/// [`GraphBuilder::ingest`]) is responsible for deduplicating/counting
/// across the whole corpus, since a single document's extraction has no
/// visibility into the frequency threshold applied corpus-wide.
pub fn extract_entities(text: &str) -> Vec<(String, EntityKind)> {
    let mut found = Vec::new();

    // Email addresses: simple, well-understood shape, no need for a
    // full RFC 5322 grammar for entity-extraction purposes.
    for word in text.split_whitespace() {
        let trimmed = word.trim_matches(|c: char| !c.is_alphanumeric() && c != '@' && c != '.');
        if trimmed.contains('@') && trimmed.contains('.') && !trimmed.starts_with('@') {
            let at_count = trimmed.matches('@').count();
            if at_count == 1 {
                found.push((trimmed.to_lowercase(), EntityKind::EmailAddress));
            }
        }
    }

    // Capitalized multi-word runs: "Sarah Chen", "Acme Corporation".
    // A run must start mid-sentence-safely: require the run to be either
    // 2+ consecutive capitalized words, or a single capitalized word that
    // is *not* the first word of its sentence (crude sentence-start
    // tracking via previous-token-ends-with-period), to cut down on
    // "Every capitalized sentence start is a proper noun" false positives.
    let words: Vec<&str> = text.split_whitespace().collect();
    let mut i = 0;
    let mut sentence_start = true;
    while i < words.len() {
        let word = words[i].trim_matches(|c: char| !c.is_alphanumeric());
        let is_capitalized = word.chars().next().map(|c| c.is_uppercase()).unwrap_or(false)
            && word.chars().skip(1).any(|c| c.is_lowercase());
        if is_capitalized {
            let mut run = vec![word];
            let mut j = i + 1;
            while j < words.len() {
                let next = words[j].trim_matches(|c: char| !c.is_alphanumeric());
                let next_capitalized =
                    next.chars().next().map(|c| c.is_uppercase()).unwrap_or(false);
                if next_capitalized && !next.is_empty() {
                    run.push(next);
                    j += 1;
                } else {
                    break;
                }
            }
            if run.len() >= 2 || !sentence_start {
                let name = run.join(" ");
                if name.len() >= 3 {
                    found.push((name, EntityKind::ProperNoun));
                }
            }
            i = j.max(i + 1);
        } else {
            i += 1;
        }
        sentence_start = words
            .get(i.saturating_sub(1))
            .map(|w| w.ends_with('.') || w.ends_with('!') || w.ends_with('?'))
            .unwrap_or(true);
    }

    // Code-identifier-shaped tokens. '.' is kept by the general trim
    // (unlike other punctuation) because dotted-path identifiers like
    // `os.path.join` are exactly the kind of thing this is meant to
    // catch — but that means a trailing sentence-ending period (e.g.
    // "...handling shutdown_signal.") never gets stripped by the
    // general trim either, so it's stripped separately here. A genuine
    // identifier ending in a literal `.` isn't a realistic case to
    // preserve at the cost of every sentence-final one being wrong.
    for word in &words {
        let trimmed = word.trim_matches(|c: char| !c.is_alphanumeric() && c != '_' && c != ':' && c != '.');
        let trimmed = trimmed.trim_end_matches('.');
        let looks_like_code = trimmed.contains("::")
            || (trimmed.contains('_') && trimmed.chars().all(|c| c.is_alphanumeric() || c == '_'))
            || is_camel_case(trimmed);
        if looks_like_code && trimmed.len() >= 4 && trimmed.len() <= 60 {
            found.push((trimmed.to_string(), EntityKind::CodeIdentifier));
        }
    }

    found
}

fn is_camel_case(s: &str) -> bool {
    let has_lower = s.chars().any(|c| c.is_lowercase());
    let has_inner_upper = s.chars().skip(1).any(|c| c.is_uppercase());
    has_lower && has_inner_upper && s.chars().all(|c| c.is_alphanumeric())
}

/// Each entity named in `text` once, sorted by name. Sorting makes the
/// co-occurrence cap reproducible for the same source.
pub fn distinct_entities(text: &str) -> Vec<(String, EntityKind)> {
    let mut entities = extract_entities(text);
    entities.sort_unstable();
    entities.dedup_by(|a, b| a.0 == b.0);
    entities
}

/// A document (or email, history entry, ...) that was ingested.
#[derive(Debug, Default, Serialize, Deserialize)]
struct Source {
    id: String,
    /// Entities mentioned, as positions in `GraphBuilder::entities`. The
    /// first [`MAX_ENTITIES_PER_SOURCE`] of them count as co-occurring.
    entities: Vec<u32>,
}

/// Builds and queries the graph across an entire corpus.
///
/// Co-occurrence is not stored: it is counted when asked for, from the
/// entities each source mentions. That makes the graph's size linear in the
/// number of mentions rather than in the number of entity pairs.
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct GraphBuilder {
    /// Slots listed in `free_entities` are unused.
    entities: Vec<Entity>,
    free_entities: Vec<u32>,
    entity_ids: HashMap<String, u32>,
    /// Slots listed in `free_sources` are unused.
    sources: Vec<Source>,
    free_sources: Vec<u32>,
    source_ids: HashMap<String, u32>,
}

/// Only entities seen at least this many times across the corpus are
/// surfaced by [`GraphBuilder::top_entities`]: a single-mention capitalized
/// word is far more likely to be a false positive than a real recurring
/// entity of interest.
const MIN_MENTIONS_TO_SURFACE: usize = 2;

/// Puts `value` in a free slot, or a new one, and returns its position.
fn place<T>(items: &mut Vec<T>, free: &mut Vec<u32>, value: T) -> u32 {
    match free.pop() {
        Some(slot) => {
            items[slot as usize] = value;
            slot
        }
        None => {
            items.push(value);
            items.len() as u32 - 1
        }
    }
}

impl GraphBuilder {
    pub fn new() -> Self {
        GraphBuilder::default()
    }

    /// Extracts and records entities from one document/source's text.
    /// Safe to call more than once for the *same* `source_id` with
    /// different text (e.g. from `ingest` being called again after an
    /// edit) — but note it does not retract what an earlier call for
    /// that same `source_id` added; call [`GraphBuilder::remove_source`]
    /// first (or use [`GraphBuilder::reingest`]) if the source's
    /// previous mentions need to be replaced rather than added to.
    pub fn ingest(&mut self, source_id: &str, text: &str, timestamp_unix: i64) {
        self.ingest_entities(source_id, distinct_entities(text), timestamp_unix);
    }

    /// [`GraphBuilder::ingest`] for entities that were already extracted
    /// with [`distinct_entities`].
    pub fn ingest_entities(
        &mut self,
        source_id: &str,
        entities: Vec<(String, EntityKind)>,
        timestamp_unix: i64,
    ) {
        if entities.is_empty() {
            return;
        }
        let source = match self.source_ids.get(source_id) {
            Some(&source) => source,
            None => {
                let new = Source { id: source_id.to_string(), entities: Vec::new() };
                let source = place(&mut self.sources, &mut self.free_sources, new);
                self.source_ids.insert(source_id.to_string(), source);
                source
            }
        };
        for (name, kind) in entities {
            let entity = match self.entity_ids.get(&name) {
                Some(&entity) => entity,
                None => {
                    let new = Entity { name: name.clone(), kind, mentions: Vec::new() };
                    let entity = place(&mut self.entities, &mut self.free_entities, new);
                    self.entity_ids.insert(name, entity);
                    entity
                }
            };
            self.entities[entity as usize].mentions.push(Mention { source, timestamp_unix });
            self.sources[source as usize].entities.push(entity);
        }
    }

    /// Retracts everything [`GraphBuilder::ingest`] previously recorded for
    /// `source_id`. Entities left with no remaining mentions afterward are
    /// removed entirely rather than kept around as empty nodes.
    ///
    /// This is what makes re-indexing an edited document correct: call
    /// `remove_source(&old_id)` (or just use [`GraphBuilder::reingest`])
    /// before re-ingesting the new version, so entity mentions from the
    /// document's previous content don't linger forever. Safe to call
    /// for a `source_id` that was never ingested — it's just a no-op.
    pub fn remove_source(&mut self, source_id: &str) {
        let Some(source) = self.source_ids.remove(source_id) else { return };
        for entity in std::mem::take(&mut self.sources[source as usize]).entities {
            let node = &mut self.entities[entity as usize];
            let had_mentions = !node.mentions.is_empty();
            node.mentions.retain(|m| m.source != source);
            // A source ingested twice lists the entity twice; free it once.
            if had_mentions && node.mentions.is_empty() {
                self.entity_ids.remove(&std::mem::take(&mut node.name));
                self.free_entities.push(entity);
            }
        }
        self.free_sources.push(source);
    }

    /// Replaces `source_id`'s contribution to the graph with a fresh
    /// extraction from `text` — equivalent to `remove_source` followed
    /// by `ingest`, for the common "this document was edited, re-index
    /// it" case where stale mentions from the old content must not
    /// accumulate alongside the new ones.
    pub fn reingest(&mut self, source_id: &str, text: &str, timestamp_unix: i64) {
        self.remove_source(source_id);
        self.ingest(source_id, text, timestamp_unix);
    }

    /// IDs of the sources that mention `entity`.
    pub fn sources_of<'a>(&'a self, entity: &'a Entity) -> impl Iterator<Item = &'a str> {
        entity.mentions.iter().map(|m| self.sources[m.source as usize].id.as_str())
    }

    fn live_entities(&self) -> impl Iterator<Item = &Entity> {
        self.entities.iter().filter(|e| !e.mentions.is_empty())
    }

    pub fn entity(&self, name: &str) -> Option<&Entity> {
        self.entity_ids.get(name).map(|&id| &self.entities[id as usize])
    }

    /// Every entity whose name contains `needle` (case-insensitive
    /// substring match), for the `@person:`/`@org:` query operators —
    /// see `crate::query::ast::QueryNode::FilterEntity`'s doc comment
    /// for why both operators end up calling this same lookup rather
    /// than filtering by a person/org distinction the extractor doesn't
    /// actually have. An empty `needle` matches nothing rather than
    /// every entity, so `@person:` with no name attached is a no-op
    /// filter (matches nothing) instead of silently degrading into "all
    /// documents that mention any entity at all."
    pub fn entities_containing(&self, needle: &str) -> Vec<&Entity> {
        if needle.trim().is_empty() {
            return Vec::new();
        }
        let needle_lower = needle.to_lowercase();
        self.live_entities()
            .filter(|e| e.name.to_lowercase().contains(&needle_lower))
            .collect()
    }

    /// Entities most frequently co-mentioned alongside `name`, sorted by
    /// co-occurrence count descending, then by name — the graph-neighbor
    /// query.
    pub fn related_to(&self, name: &str, limit: usize) -> Vec<(String, u32)> {
        let Some(&id) = self.entity_ids.get(name) else {
            return Vec::new();
        };
        let mentioning: HashSet<u32> =
            self.entities[id as usize].mentions.iter().map(|m| m.source).collect();
        let mut counts: HashMap<u32, u32> = HashMap::new();
        for source in mentioning {
            let entities = &self.sources[source as usize].entities;
            let linked = &entities[..entities.len().min(MAX_ENTITIES_PER_SOURCE)];
            if linked.contains(&id) {
                for &other in linked.iter().filter(|&&other| other != id) {
                    *counts.entry(other).or_insert(0) += 1;
                }
            }
        }
        let mut related: Vec<(&str, u32)> = counts
            .into_iter()
            .map(|(id, count)| (self.entities[id as usize].name.as_str(), count))
            .collect();
        related.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));
        related.truncate(limit);
        related.into_iter().map(|(name, count)| (name.to_string(), count)).collect()
    }

    /// "What did I encounter about X in [time range]" — every source ID
    /// that mentions `name` within `[from_unix, to_unix]`, most recent
    /// first.
    pub fn sources_mentioning(&self, name: &str, from_unix: i64, to_unix: i64) -> Vec<String> {
        let Some(entity) = self.entity(name) else {
            return Vec::new();
        };
        let mut sources: Vec<(String, i64)> = entity
            .mentions
            .iter()
            .filter(|m| m.timestamp_unix >= from_unix && m.timestamp_unix <= to_unix)
            .map(|m| (self.sources[m.source as usize].id.clone(), m.timestamp_unix))
            .collect();
        sources.sort_by(|a, b| b.1.cmp(&a.1));
        sources.into_iter().map(|(id, _)| id).collect()
    }

    /// The most frequently mentioned entities corpus-wide, above
    /// `MIN_MENTIONS_TO_SURFACE` — useful as a "what/who comes up a lot
    /// across your files" overview.
    pub fn top_entities(&self, limit: usize) -> Vec<&Entity> {
        let mut entities: Vec<&Entity> = self
            .live_entities()
            .filter(|e| e.mention_count() >= MIN_MENTIONS_TO_SURFACE)
            .collect();
        entities.sort_by(|a, b| {
            b.mention_count().cmp(&a.mention_count()).then_with(|| a.name.cmp(&b.name))
        });
        entities.truncate(limit);
        entities
    }

    pub fn entity_count(&self) -> usize {
        self.entity_ids.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_multi_word_proper_nouns() {
        let entities = extract_entities("I had a meeting with Sarah Chen about the roadmap.");
        assert!(entities.iter().any(|(n, k)| n == "Sarah Chen" && *k == EntityKind::ProperNoun));
    }

    #[test]
    fn extracts_email_addresses() {
        let entities = extract_entities("Reach out to alice@example.com for details.");
        assert!(entities
            .iter()
            .any(|(n, k)| n == "alice@example.com" && *k == EntityKind::EmailAddress));
    }

    #[test]
    fn extracts_code_identifiers() {
        let entities = extract_entities("The bug was in tokio::spawn when handling shutdown_signal.");
        assert!(entities.iter().any(|(n, _)| n == "tokio::spawn"));
        assert!(entities.iter().any(|(n, _)| n == "shutdown_signal"));
    }

    #[test]
    fn sentence_start_alone_is_not_promoted_to_entity() {
        let entities = extract_entities("Rust is a systems programming language.");
        // "Rust" alone at a sentence start, single capitalized word,
        // should not be promoted (would be far too noisy) — only
        // multi-word runs or non-sentence-initial single words are.
        assert!(!entities.iter().any(|(n, _)| n == "Rust"));
    }

    #[test]
    fn graph_links_co_occurring_entities_and_answers_related_to() {
        let mut graph = GraphBuilder::new();
        graph.ingest("doc1", "Sarah Chen met with John Smith to discuss Acme Corporation.", 1000);
        graph.ingest("doc2", "Sarah Chen sent an update about Acme Corporation.", 2000);
        graph.ingest("doc3", "John Smith joined a call about Acme Corporation.", 3000);

        let related = graph.related_to("Acme Corporation", 5);
        let names: Vec<&str> = related.iter().map(|(n, _)| n.as_str()).collect();
        assert!(names.contains(&"Sarah Chen"));
        assert!(names.contains(&"John Smith"));
    }

    #[test]
    fn sources_mentioning_respects_time_range() {
        let mut graph = GraphBuilder::new();
        graph.ingest("old-doc", "Notes on Rust Async Runtime design.", 1_000_000);
        graph.ingest("old-doc-2", "More notes on Rust Async Runtime internals.", 1_000_500);
        graph.ingest("recent-doc", "Follow-up on Rust Async Runtime.", 5_000_000);

        let recent_only = graph.sources_mentioning("Rust Async Runtime", 4_000_000, 6_000_000);
        assert_eq!(recent_only, vec!["recent-doc".to_string()]);

        let all_time = graph.sources_mentioning("Rust Async Runtime", 0, 10_000_000);
        assert_eq!(all_time.len(), 3);
    }

    #[test]
    fn top_entities_filters_out_single_mentions() {
        let mut graph = GraphBuilder::new();
        graph.ingest("doc1", "Only Once Mentioned appears here.", 1);
        graph.ingest("doc2", "Frequent Flyer shows up.", 1);
        graph.ingest("doc3", "Frequent Flyer shows up again.", 2);

        let top = graph.top_entities(10);
        assert!(top.iter().any(|e| e.name == "Frequent Flyer"));
        assert!(!top.iter().any(|e| e.name == "Only Once Mentioned"));
    }

    #[test]
    fn indexing_a_document_populates_the_graph() {
        let mut index = crate::index::Index::new();
        let doc = crate::document::Document {
            metadata: crate::document::DocumentMetadata {
                path: std::path::PathBuf::from("/a.txt"),
                file_name: "a.txt".to_string(),
                extension: "txt".to_string(),
                size_bytes: 0,
                modified_unix: 1_700_000_000,
                token_count: 0,
                acl: crate::entity::Acl::public(),
            },
            content: "Linus Torvalds created Linux. Linus Torvalds also created Git.".to_string(),
        };
        index.index_document(doc);
        assert!(index.graph.entity("Linus Torvalds").is_some());
        assert_eq!(index.graph.entity("Linus Torvalds").unwrap().mention_count(), 1);
    }

    #[test]
    fn graph_survives_a_bincode_round_trip_alongside_the_index() {
        let mut index = crate::index::Index::new();
        let doc = crate::document::Document {
            metadata: crate::document::DocumentMetadata {
                path: std::path::PathBuf::from("/a.txt"),
                file_name: "a.txt".to_string(),
                extension: "txt".to_string(),
                size_bytes: 0,
                modified_unix: 1_700_000_000,
                token_count: 0,
                acl: crate::entity::Acl::public(),
            },
            content: "Linus Torvalds created Linux. Linus Torvalds also created Git.".to_string(),
        };
        index.index_document(doc);

        let bytes = bincode::serialize(&index).unwrap();
        let restored: crate::index::Index = bincode::deserialize(&bytes).unwrap();
        assert_eq!(restored.graph.entity_count(), index.graph.entity_count());
        assert!(restored.graph.entity("Linus Torvalds").is_some());
    }

    #[test]
    fn remove_source_retracts_its_mentions_and_co_occurrence() {
        let mut graph = GraphBuilder::new();
        graph.ingest("doc1", "Sarah Chen met with John Smith to discuss Acme Corporation.", 1000);
        graph.ingest("doc2", "Sarah Chen sent an update about Acme Corporation.", 2000);

        assert_eq!(graph.entity("Sarah Chen").unwrap().mention_count(), 2);
        let related_before = graph.related_to("Sarah Chen", 10);
        assert!(related_before.iter().any(|(name, _)| name == "John Smith"));

        graph.remove_source("doc1");

        // doc1's mention of Sarah Chen is gone, doc2's remains.
        assert_eq!(graph.entity("Sarah Chen").unwrap().mention_count(), 1);
        // John Smith only ever appeared in doc1, so it's gone entirely.
        assert!(graph.entity("John Smith").is_none());
        // The Sarah Chen <-> John Smith co-occurrence (only from doc1)
        // no longer shows up as a relation.
        let related_after = graph.related_to("Sarah Chen", 10);
        assert!(!related_after.iter().any(|(name, _)| name == "John Smith"));
    }

    #[test]
    fn remove_source_for_unknown_source_is_a_harmless_no_op() {
        let mut graph = GraphBuilder::new();
        graph.ingest("doc1", "Sarah Chen met with John Smith.", 1000);
        let before = graph.entity_count();
        graph.remove_source("never-ingested");
        assert_eq!(graph.entity_count(), before);
    }

    #[test]
    fn reingest_replaces_rather_than_accumulates() {
        let mut graph = GraphBuilder::new();
        graph.ingest("doc1", "Sarah Chen met with John Smith about Acme Corporation.", 1000);
        graph.ingest("doc1", "Sarah Chen met with John Smith about Acme Corporation.", 1000);
        // A naive `ingest`-only re-index (the old behavior) would leave
        // stale mentions from the previous version around.
        assert_eq!(graph.entity("Sarah Chen").unwrap().mention_count(), 2);

        // An edited version of the same document that no longer mentions
        // John Smith or Acme Corporation at all.
        graph.reingest("doc1", "Sarah Chen wrote some completely different notes.", 3000);

        assert_eq!(graph.entity("Sarah Chen").unwrap().mention_count(), 1);
        assert!(graph.entity("John Smith").is_none());
        assert!(graph.entity("Acme Corporation").is_none());
    }

    #[test]
    fn re_indexing_an_edited_document_does_not_accumulate_stale_entities() {
        // End-to-end regression test for the "re-indexing an edited
        // document adds new entity mentions without retracting old
        // ones" bug: index the same path twice with different content
        // and make sure only the latest content's entities remain.
        let mut index = crate::index::Index::new();
        let meta = |modified_unix: i64| crate::document::DocumentMetadata {
            path: std::path::PathBuf::from("/notes.txt"),
            file_name: "notes.txt".to_string(),
            extension: "txt".to_string(),
            size_bytes: 0,
            modified_unix,
            token_count: 0,
            acl: crate::entity::Acl::public(),
        };

        index.index_document(crate::document::Document {
            metadata: meta(1000),
            content: "Sarah Chen met with John Smith about Acme Corporation.".to_string(),
        });
        // Same path, edited content, re-indexed — this is what a file
        // watcher / re-crawl does for a changed file.
        index.index_document(crate::document::Document {
            metadata: meta(2000),
            content: "Sarah Chen wrote some completely different notes.".to_string(),
        });

        assert!(index.graph.entity("John Smith").is_none());
        assert!(index.graph.entity("Acme Corporation").is_none());
        assert_eq!(index.graph.entity("Sarah Chen").unwrap().mention_count(), 1);
    }

    #[test]
    fn caps_entities_per_source_before_building_quadratic_co_occurrences() {
        let mut graph = GraphBuilder::new();
        let text = (0..(MAX_ENTITIES_PER_SOURCE * 4))
            .map(|i| format!("identifier_{i}"))
            .collect::<Vec<_>>()
            .join(" ");

        graph.ingest("generated-source", &text, 1);

        assert_eq!(graph.entity_count(), MAX_ENTITIES_PER_SOURCE * 4);
        // `identifier_0` sorts first, so it is linked to the rest of the cap.
        let related = graph.related_to("identifier_0", usize::MAX);
        assert_eq!(related.len(), MAX_ENTITIES_PER_SOURCE - 1);
        assert!(graph.entity("identifier_0").is_some());
        assert!(graph.entity(&format!("identifier_{}", MAX_ENTITIES_PER_SOURCE * 4 - 1)).is_some());
    }

    #[test]
    fn slots_freed_by_removed_sources_are_reused_safely() {
        let mut graph = GraphBuilder::new();
        graph.ingest("a", "We met Sarah Chen and John Smith today.", 1);
        graph.ingest("a", "We met Sarah Chen and John Smith today.", 1);
        graph.ingest("b", "We met Sarah Chen once more.", 2);
        graph.remove_source("a");
        graph.ingest("c", "We met Grace Hopper and Alan Turing today.", 3);

        assert_eq!(graph.entity_count(), 3);
        assert!(graph.entity("John Smith").is_none());
        let sarah = graph.entity("Sarah Chen").unwrap();
        assert_eq!(graph.sources_of(sarah).collect::<Vec<_>>(), vec!["b"]);
        assert_eq!(graph.related_to("Alan Turing", 5), vec![("Grace Hopper".to_string(), 1)]);
    }
}
