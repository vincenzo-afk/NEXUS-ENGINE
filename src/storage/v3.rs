//! Reads index format v3, so upgrading Nexus does not cost anyone their
//! crawled pages (which, unlike local files, `nexus rebuild` cannot restore).
//!
//! The structs mirror the v3 layout field by field; bincode has no field
//! names, so their order matters.

use crate::dedup::SimHash;
use crate::document::{DocId, DocumentMetadata};
use crate::graph::EntityKind;
use crate::index::compact::Lazy;
use crate::index::Index;
use crate::vector::{ChunkVector, LexicalVector};
use crate::webdoc::WebMetaStore;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

#[derive(Serialize, Deserialize)]
struct IndexV3 {
    vocabulary: VocabularyV3,
    inverted: InvertedV3,
    store: StoreV3,
    web: WebMetaStore,
    duplicates: DuplicatesV3,
    vectors: HashMap<DocId, Vec<f32>>,
    chunk_vectors: HashMap<DocId, Vec<ChunkV3>>,
    graph: GraphV3,
}

#[derive(Serialize, Deserialize)]
struct VocabularyV3 {
    term_to_id: HashMap<String, u32>,
    id_to_term: Vec<String>,
}

#[derive(Serialize, Deserialize)]
struct InvertedV3 {
    postings: HashMap<u32, Vec<PostingV3>>,
    total_token_count: u64,
    document_count: u32,
}

#[derive(Serialize, Deserialize)]
struct PostingV3 {
    doc_id: DocId,
    term_frequency: u32,
    positions: Vec<u32>,
}

#[derive(Serialize, Deserialize)]
struct StoreV3 {
    documents: HashMap<DocId, DocumentMetadata>,
    path_to_id: HashMap<PathBuf, DocId>,
    next_id: DocId,
}

#[derive(Serialize, Deserialize)]
struct DuplicatesV3 {
    exact: HashMap<u64, DocId>,
    fuzzy: Vec<(DocId, SimHash)>,
}

#[derive(Serialize, Deserialize)]
struct ChunkV3 {
    chunk_index: u32,
    start_offset: u32,
    end_offset: u32,
    vector: Vec<f32>,
}

#[derive(Serialize, Deserialize)]
struct GraphV3 {
    entities: HashMap<String, EntityV3>,
    co_occurrence: HashMap<(String, String), u32>,
    min_mentions_to_surface: usize,
    source_pairs: HashMap<String, HashSet<(String, String)>>,
}

#[derive(Serialize, Deserialize)]
struct EntityV3 {
    name: String,
    kind: EntityKind,
    mentions: Vec<(String, i64)>,
}

/// Decodes a v3 payload and converts it to the current representation.
pub fn decode(payload: &[u8]) -> bincode::Result<Index> {
    let old: IndexV3 = bincode::deserialize(payload)?;
    let mut index = Index::new();

    // Inserting in ID order hands out the same IDs again.
    for term in &old.vocabulary.id_to_term {
        index.vocabulary.get_or_insert(term);
    }
    for (term_id, postings) in old.inverted.postings {
        for posting in postings {
            index.inverted.add_postings(term_id, posting.doc_id, &posting.positions);
        }
    }
    index.inverted.total_token_count = old.inverted.total_token_count;
    index.inverted.document_count = old.inverted.document_count;

    for (doc_id, metadata) in old.store.documents {
        index.store.insert(doc_id, metadata);
    }
    index.store.reserve_ids(old.store.next_id);
    index.web = old.web;

    // v3 kept only the newest document per content hash. The others are still
    // recognized by fingerprint, so a placeholder hash loses nothing.
    let hashes: HashMap<DocId, u64> =
        old.duplicates.exact.into_iter().map(|(hash, id)| (id, hash)).collect();
    for (doc_id, fingerprint) in old.duplicates.fuzzy {
        let hash = hashes.get(&doc_id).copied().unwrap_or(0);
        index.duplicates.insert(doc_id, hash, fingerprint);
    }

    for (doc_id, vector) in old.vectors {
        index.vectors.set(doc_id, LexicalVector(vector));
    }
    let mut chunk_vectors = crate::vector::ChunkVectorIndex::new();
    for (doc_id, chunks) in old.chunk_vectors {
        let chunks = chunks
            .into_iter()
            .map(|chunk| ChunkVector {
                chunk_index: chunk.chunk_index,
                start_offset: chunk.start_offset,
                end_offset: chunk.end_offset,
                vector: LexicalVector(chunk.vector),
            })
            .collect();
        chunk_vectors.set(doc_id, chunks);
    }
    index.chunk_vectors = Lazy::new(chunk_vectors);

    // v4 records entities per source and derives co-occurrence from that.
    let mut sources: HashMap<String, (i64, Vec<(String, EntityKind)>)> = HashMap::new();
    for entity in old.graph.entities.into_values() {
        for (source, timestamp) in entity.mentions {
            sources
                .entry(source)
                .or_insert_with(|| (timestamp, Vec::new()))
                .1
                .push((entity.name.clone(), entity.kind));
        }
    }
    for (source, (timestamp, mut entities)) in sources {
        entities.sort_unstable();
        entities.dedup_by(|a, b| a.0 == b.0);
        index.graph.ingest_entities(&source, entities, timestamp);
    }
    Ok(index)
}

#[cfg(test)]
pub(super) fn sample_payload() -> Vec<u8> {
    let metadata = |path: &str| DocumentMetadata {
        path: PathBuf::from(path),
        file_name: path.trim_start_matches('/').to_string(),
        extension: "txt".to_string(),
        size_bytes: 11,
        modified_unix: 100,
        token_count: 2,
        acl: crate::entity::Acl::public(),
    };
    let posting = |doc_id, position| PostingV3 { doc_id, term_frequency: 1, positions: vec![position] };
    let mention = vec![("0".to_string(), 100), ("4".to_string(), 100)];
    let entity = |name: &str| {
        let kind = EntityKind::ProperNoun;
        (name.to_string(), EntityV3 { name: name.to_string(), kind, mentions: mention.clone() })
    };
    let vector = |text| crate::vector::embed_tf(text).0;
    bincode::serialize(&IndexV3 {
        vocabulary: VocabularyV3 {
            term_to_id: HashMap::from([("rust".into(), 0), ("parser".into(), 1), ("engine".into(), 2)]),
            id_to_term: vec!["rust".into(), "parser".into(), "engine".into()],
        },
        inverted: InvertedV3 {
            postings: HashMap::from([
                (0, vec![posting(0, 0), posting(4, 0)]),
                (1, vec![posting(0, 1)]),
                (2, vec![posting(4, 1)]),
            ]),
            total_token_count: 4,
            document_count: 2,
        },
        store: StoreV3 {
            documents: HashMap::from([(0, metadata("/a.txt")), (4, metadata("/b.txt"))]),
            path_to_id: HashMap::from([("/a.txt".into(), 0), ("/b.txt".into(), 4)]),
            next_id: 9,
        },
        web: WebMetaStore::new(),
        duplicates: DuplicatesV3 {
            exact: HashMap::from([(crate::dedup::exact_content_hash("rust parser"), 0)]),
            fuzzy: vec![(0, SimHash::compute("rust parser")), (4, SimHash::compute("rust engine"))],
        },
        vectors: HashMap::from([(0, vector("rust parser")), (4, vector("rust engine"))]),
        chunk_vectors: HashMap::new(),
        graph: GraphV3 {
            entities: HashMap::from([entity("Sarah Chen"), entity("John Smith")]),
            co_occurrence: HashMap::new(),
            min_mentions_to_surface: 2,
            source_pairs: HashMap::new(),
        },
    })
    .unwrap()
}
