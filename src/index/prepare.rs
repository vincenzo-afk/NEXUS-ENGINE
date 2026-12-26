//! Document analysis: everything about a document that can be worked out
//! without looking at the index.
//!
//! This is where nearly all indexing time goes, and it needs no shared state,
//! so callers can prepare many documents in parallel and then hand them to
//! [`crate::index::Index::commit`] one at a time. The text is normalized and
//! tokenized once, and every signal is derived from that single pass.

use crate::dedup::{hash_normalized, SimHash};
use crate::document::chunking::{chunk_spans, ChunkConfig};
use crate::document::{Document, DocumentMetadata};
use crate::graph::{distinct_entities, EntityKind};
use crate::vector::{ChunkVector, LexicalVector, VectorBuilder};
use std::collections::HashMap;

/// A fully analyzed document, ready to be added to an index.
#[derive(Debug)]
pub struct PreparedDocument {
    pub(crate) metadata: DocumentMetadata,
    /// Each distinct indexed term, with the end of its run in `positions`.
    pub(crate) terms: Vec<(Box<str>, u32)>,
    pub(crate) positions: Vec<u32>,
    pub(crate) content_hash: u64,
    pub(crate) simhash: SimHash,
    pub(crate) vector: LexicalVector,
    /// Empty for documents short enough that one vector describes them well.
    pub(crate) chunks: Vec<ChunkVector>,
    pub(crate) entities: Vec<(String, EntityKind)>,
}

impl PreparedDocument {
    /// Drops everything but the words, for large imports: similarity vectors
    /// and named entities would take more room than the text itself.
    pub fn keep_only_text(&mut self) {
        self.vector = LexicalVector(Vec::new());
        self.chunks = Vec::new();
        self.entities = Vec::new();
    }

    /// Analyzes `document`.
    pub fn new(document: Document) -> Self {
        let Document { mut metadata, content } = document;
        let normalized = crate::text::normalize(&content);

        // Tokens as (byte offset, index into `distinct`).
        let mut distinct: Vec<&str> = Vec::new();
        let mut counts: Vec<u32> = Vec::new();
        let mut seen: HashMap<&str, u32> = HashMap::new();
        let tokens: Vec<(u32, u32)> = crate::text::words(&normalized)
            .map(|(start, word)| {
                let id = *seen.entry(word).or_insert_with(|| {
                    distinct.push(word);
                    counts.push(0);
                    distinct.len() as u32 - 1
                });
                counts[id as usize] += 1;
                (start as u32, id)
            })
            .collect();

        // Group positions by term with a counting sort. Stop words are not
        // indexed, but they do keep their position numbers.
        let mut terms = Vec::new();
        let mut next_slot = vec![u32::MAX; distinct.len()];
        let mut indexed_tokens = 0u32;
        for (id, word) in distinct.iter().enumerate() {
            if !crate::text::is_stopword(word) {
                next_slot[id] = indexed_tokens;
                indexed_tokens += counts[id];
                terms.push((Box::from(*word), indexed_tokens));
            }
        }
        let mut positions = vec![0u32; indexed_tokens as usize];
        for (position, &(_, id)) in tokens.iter().enumerate() {
            let slot = &mut next_slot[id as usize];
            if *slot != u32::MAX {
                positions[*slot as usize] = position as u32;
                *slot += 1;
            }
        }
        metadata.token_count = indexed_tokens;

        let words: Vec<&str> = tokens.iter().map(|&(_, id)| distinct[id as usize]).collect();
        let buckets: Vec<_> = distinct.iter().map(|word| VectorBuilder::bucket(word)).collect();
        let mut whole = VectorBuilder::default();
        for (bucket, &count) in buckets.iter().zip(&counts) {
            whole.add(*bucket, count as f32);
        }

        let config = ChunkConfig::default();
        let chunks = if indexed_tokens as usize > config.max_words {
            chunk_spans(&content, config)
                .into_iter()
                .enumerate()
                .map(|(i, (start, end))| ChunkVector {
                    chunk_index: i as u32,
                    start_offset: start as u32,
                    end_offset: end as u32,
                    vector: if content.is_ascii() {
                        // Normalizing ASCII moves nothing, so the tokens
                        // found above can be reused by offset.
                        let from = tokens.partition_point(|t| (t.0 as usize) < start);
                        let to = tokens.partition_point(|t| (t.0 as usize) < end);
                        let mut chunk = VectorBuilder::default();
                        for &(_, id) in &tokens[from..to] {
                            chunk.add(buckets[id as usize], 1.0);
                        }
                        chunk.finish()
                    } else {
                        crate::vector::embed_tf(&content[start..end])
                    },
                })
                .collect()
        } else {
            Vec::new()
        };

        PreparedDocument {
            terms,
            positions,
            content_hash: hash_normalized(&normalized),
            simhash: SimHash::from_words(&words),
            vector: whole.finish(),
            chunks,
            entities: distinct_entities(&content),
            metadata,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn prepare(content: &str) -> PreparedDocument {
        PreparedDocument::new(Document {
            metadata: DocumentMetadata {
                path: PathBuf::from("/doc.txt"),
                file_name: "doc.txt".to_string(),
                extension: "txt".to_string(),
                size_bytes: 0,
                modified_unix: 0,
                token_count: 0,
                acl: crate::entity::Acl::public(),
            },
            content: content.to_string(),
        })
    }

    #[test]
    fn groups_positions_by_term_and_numbers_them_before_stopword_removal() {
        let doc = prepare("Rust and the rust parser");
        let terms: Vec<(&str, u32)> = doc.terms.iter().map(|(t, end)| (&**t, *end)).collect();
        assert_eq!(terms, vec![("rust", 2), ("parser", 3)]);
        assert_eq!(doc.positions, vec![0, 3, 4]);
        assert_eq!(doc.metadata.token_count, 3);
    }

    #[test]
    fn single_pass_signals_match_their_standalone_versions() {
        let ascii: String = (0..900).map(|i| format!("Word{} foo.bar_{} ", i % 97, i % 13)).collect();
        let unicode = format!("{ascii} naïve ﬁle ＡＢＣ {ascii}");
        for content in [ascii.as_str(), unicode.as_str(), "", "short text"] {
            let doc = prepare(content);
            assert_eq!(doc.simhash, SimHash::compute(content));
            assert_eq!(doc.content_hash, crate::dedup::exact_content_hash(content));
            assert_eq!(doc.vector, crate::vector::embed_tf(content));
            for chunk in &doc.chunks {
                let span = &content[chunk.start_offset as usize..chunk.end_offset as usize];
                assert_eq!(chunk.vector, crate::vector::embed_tf(span));
            }
        }
        assert!(prepare(&ascii).chunks.len() > 1);
        assert!(prepare("short text").chunks.is_empty());
    }
}
