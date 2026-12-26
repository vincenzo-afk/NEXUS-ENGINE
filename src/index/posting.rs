//! Postings: the per-term, per-document occurrence records that make up the
//! inverted index.
//!
//! In memory a list is three flat arrays, so scanning it touches contiguous
//! memory. On disk it is delta-encoded variable-length integers, and a list
//! loaded from disk stays encoded until a query asks for that term.

use crate::document::DocId;
use crate::index::compact::{put_varint, take_varint};
use std::ops::Range;
use std::sync::{Arc, OnceLock};

/// Decoded postings: document `i` owns `positions[ends[i - 1]..ends[i]]`.
#[derive(Debug, Default, Clone)]
struct Flat {
    doc_ids: Vec<DocId>,
    ends: Vec<u32>,
    positions: Vec<u32>,
}

/// The postings for a single term, sorted by ascending `doc_id` so boolean
/// queries can be evaluated by merging.
#[derive(Debug, Default, Clone)]
pub struct PostingList {
    /// This list's slice of the loaded index file. `None` once modified.
    packed: Option<(Arc<Vec<u8>>, Range<usize>)>,
    document_frequency: u32,
    flat: OnceLock<Box<Flat>>,
}

impl PostingList {
    /// Creates an empty posting list.
    pub fn new() -> Self {
        PostingList::default()
    }

    /// Wraps the encoded list at `range` of `file` without decoding it.
    /// `None` if the range or header is invalid.
    pub(crate) fn from_packed(file: &Arc<Vec<u8>>, range: Range<usize>) -> Option<Self> {
        let document_frequency = take_varint(&mut file.get(range.clone())?)?;
        Some(PostingList {
            packed: Some((Arc::clone(file), range)),
            document_frequency,
            flat: OnceLock::new(),
        })
    }

    /// Appends the encoded form of this list to `out`.
    pub(crate) fn pack_into(&self, out: &mut Vec<u8>) {
        if let Some((file, range)) = &self.packed {
            out.extend_from_slice(&file[range.clone()]);
            return;
        }
        let flat = self.flat();
        put_varint(out, flat.doc_ids.len() as u32);
        let mut previous = 0;
        for &doc_id in &flat.doc_ids {
            put_varint(out, doc_id - previous);
            previous = doc_id;
        }
        for i in 0..flat.doc_ids.len() {
            put_varint(out, self.term_frequency(i));
        }
        for i in 0..flat.doc_ids.len() {
            let mut previous = 0;
            for &position in self.positions(i) {
                put_varint(out, position - previous);
                previous = position;
            }
        }
    }

    fn flat(&self) -> &Flat {
        self.flat.get_or_init(|| {
            Box::new(match &self.packed {
                Some((file, range)) => unpack(&file[range.clone()])
                    .expect("index passed its checksum but a posting list could not be decoded"),
                None => Flat::default(),
            })
        })
    }

    fn flat_mut(&mut self) -> &mut Flat {
        self.flat();
        self.packed = None;
        self.flat.get_mut().expect("initialized above")
    }

    /// Records that the term occurs in `doc_id` at `positions` (ascending,
    /// non-empty), replacing any existing posting for that document. New
    /// documents get increasing IDs, so this is normally a plain append.
    pub fn insert(&mut self, doc_id: DocId, positions: &[u32]) {
        if self.flat().doc_ids.last().is_some_and(|&last| last >= doc_id) {
            self.remove_document(doc_id);
        }
        let flat = self.flat_mut();
        let at = flat.doc_ids.partition_point(|&id| id < doc_id);
        let start = if at == 0 { 0 } else { flat.ends[at - 1] };
        let added = positions.len() as u32;
        if at == flat.doc_ids.len() {
            flat.positions.extend_from_slice(positions);
        } else {
            let start = start as usize;
            flat.positions.splice(start..start, positions.iter().copied());
            flat.ends[at..].iter_mut().for_each(|end| *end += added);
        }
        flat.doc_ids.insert(at, doc_id);
        flat.ends.insert(at, start + added);
        self.document_frequency += 1;
    }

    /// Removes the posting belonging to `doc_id`, if there is one.
    pub fn remove_document(&mut self, doc_id: DocId) {
        let Some(at) = self.find(doc_id) else { return };
        let flat = self.flat_mut();
        let start = if at == 0 { 0 } else { flat.ends[at - 1] };
        let end = flat.ends[at];
        flat.positions.drain(start as usize..end as usize);
        flat.doc_ids.remove(at);
        flat.ends.remove(at);
        flat.ends[at..].iter_mut().for_each(|e| *e -= end - start);
        self.document_frequency -= 1;
    }

    /// IDs of every document containing the term, ascending. The index of an
    /// ID in this slice is what the per-document accessors below take.
    pub fn doc_ids(&self) -> &[DocId] {
        &self.flat().doc_ids
    }

    /// Index of `doc_id` within [`PostingList::doc_ids`].
    pub fn find(&self, doc_id: DocId) -> Option<usize> {
        self.flat().doc_ids.binary_search(&doc_id).ok()
    }

    /// Number of occurrences in the `i`-th document.
    pub fn term_frequency(&self, i: usize) -> u32 {
        let ends = &self.flat().ends;
        ends[i] - if i == 0 { 0 } else { ends[i - 1] }
    }

    /// Token positions in the `i`-th document, ascending.
    pub fn positions(&self, i: usize) -> &[u32] {
        let flat = self.flat();
        let start = if i == 0 { 0 } else { flat.ends[i - 1] };
        &flat.positions[start as usize..flat.ends[i] as usize]
    }

    /// Document frequency: number of distinct documents containing this term.
    pub fn document_frequency(&self) -> usize {
        self.document_frequency as usize
    }
}

fn unpack(mut bytes: &[u8]) -> Option<Flat> {
    let bytes = &mut bytes;
    let count = take_varint(bytes)? as usize;
    // Every document takes at least three bytes, so a larger count is
    // corrupt and must not drive the allocations below.
    if count > bytes.len() {
        return None;
    }
    let mut flat = Flat {
        doc_ids: Vec::with_capacity(count),
        ends: Vec::with_capacity(count),
        positions: Vec::new(),
    };
    let mut doc_id = 0u32;
    for _ in 0..count {
        doc_id = doc_id.checked_add(take_varint(bytes)?)?;
        flat.doc_ids.push(doc_id);
    }
    let mut end = 0u32;
    for _ in 0..count {
        end = end.checked_add(take_varint(bytes)?)?;
        flat.ends.push(end);
    }
    if end as usize > bytes.len() {
        return None;
    }
    flat.positions.reserve_exact(end as usize);
    let mut start = 0;
    for &end in &flat.ends {
        let mut position = 0u32;
        for _ in start..end {
            position = position.checked_add(take_varint(bytes)?)?;
            flat.positions.push(position);
        }
        start = end;
    }
    bytes.is_empty().then_some(flat)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn contents(list: &PostingList) -> Vec<(DocId, Vec<u32>)> {
        (0..list.doc_ids().len())
            .map(|i| (list.doc_ids()[i], list.positions(i).to_vec()))
            .collect()
    }

    #[test]
    fn inserts_replaces_and_removes_in_any_order() {
        let mut list = PostingList::new();
        list.insert(5, &[1, 9]);
        list.insert(9, &[4]);
        list.insert(2, &[0, 3, 7]);
        list.insert(5, &[8]);
        assert_eq!(contents(&list), vec![(2, vec![0, 3, 7]), (5, vec![8]), (9, vec![4])]);
        assert_eq!(list.document_frequency(), 3);
        list.remove_document(5);
        list.remove_document(1234);
        assert_eq!(contents(&list), vec![(2, vec![0, 3, 7]), (9, vec![4])]);
        assert_eq!(list.term_frequency(0), 3);
    }

    #[test]
    fn packed_lists_round_trip_and_stay_editable() {
        let mut list = PostingList::new();
        list.insert(0, &[0]);
        list.insert(300, &[5, 200, 70_000]);
        let mut bytes = Vec::new();
        list.pack_into(&mut bytes);
        let file = Arc::new(bytes);

        let mut loaded = PostingList::from_packed(&file, 0..file.len()).unwrap();
        assert_eq!(loaded.document_frequency(), 2);
        assert!(loaded.flat.get().is_none(), "reading the frequency must not decode");
        assert_eq!(contents(&loaded), contents(&list));
        loaded.insert(301, &[1]);
        let mut repacked = Vec::new();
        loaded.pack_into(&mut repacked);
        assert_eq!(contents(&loaded).len(), 3);
        assert_ne!(repacked, *file);
    }

    #[test]
    fn malformed_bytes_are_rejected() {
        assert!(unpack(&[0xFF, 0xFF, 0xFF, 0xFF, 0x0F]).is_none());
        assert!(unpack(&[1, 0, 200]).is_none());
        assert!(unpack(&[]).is_none());
    }
}
