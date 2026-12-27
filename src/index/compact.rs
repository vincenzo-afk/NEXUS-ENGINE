//! Building blocks for a small, fast-loading index file: raw byte blobs,
//! variable-length integers, sections that are only decoded when used, and a
//! cheap hash map keyed by document ID.

use serde::de::{self, DeserializeOwned, Visitor};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::collections::HashMap;
use std::hash::{BuildHasherDefault, Hasher};
use std::cell::RefCell;
use std::ops::{Deref, DerefMut, Range};
use std::sync::{Arc, OnceLock};

/// A hash map keyed by document ID. IDs are assigned sequentially by Nexus
/// itself, so they need mixing but not protection against crafted keys.
pub type DocMap<V> = HashMap<crate::document::DocId, V, BuildHasherDefault<IdHasher>>;

/// Multiplicative hasher for small integer keys.
#[derive(Debug, Default, Clone, Copy)]
pub struct IdHasher(u64);

impl Hasher for IdHasher {
    fn finish(&self) -> u64 {
        self.0
    }
    fn write(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            self.write_u64(self.0 ^ u64::from(byte));
        }
    }
    fn write_u32(&mut self, value: u32) {
        self.write_u64(u64::from(value));
    }
    fn write_u64(&mut self, value: u64) {
        self.0 = value.wrapping_mul(0x9E37_79B9_7F4A_7C15);
    }
}

/// Where the bytes of a [`Blob`] are kept.
enum Source {
    Memory(Vec<u8>),
    /// An index file the system reads from disk as needed, and may forget
    /// again when memory is short.
    #[cfg(not(target_arch = "wasm32"))]
    File(memmap2::Mmap),
}

impl Deref for Source {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        match self {
            Source::Memory(bytes) => bytes,
            #[cfg(not(target_arch = "wasm32"))]
            Source::File(map) => map,
        }
    }
}

/// Bytes serialized as one block rather than element by element. Copies and
/// parts share the same memory.
#[derive(Clone)]
pub struct Blob {
    source: Arc<Source>,
    range: Range<usize>,
}

impl Blob {
    pub fn new(bytes: Vec<u8>) -> Self {
        Blob { range: 0..bytes.len(), source: Arc::new(Source::Memory(bytes)) }
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn from_file(map: memmap2::Mmap) -> Self {
        Blob { range: 0..map.len(), source: Arc::new(Source::File(map)) }
    }

    /// The part at `range`; `None` if that is not inside.
    pub fn part(&self, range: Range<usize>) -> Option<Self> {
        self.get(range.clone())?;
        let start = self.range.start;
        Some(Blob { source: Arc::clone(&self.source), range: start + range.start..start + range.end })
    }

    /// Deserializes a value from these bytes. Blobs inside it share them
    /// instead of being copied.
    pub fn decode<T: DeserializeOwned>(&self) -> bincode::Result<T> {
        struct Restore(Option<Blob>);
        impl Drop for Restore {
            fn drop(&mut self) {
                DECODING.with(|decoding| *decoding.borrow_mut() = self.0.take());
            }
        }
        let _restore = Restore(DECODING.with(|decoding| decoding.borrow_mut().replace(self.clone())));
        bincode::deserialize(self)
    }
}

thread_local! {
    /// What [`Blob::decode`] is reading, as deserializers cannot pass it on.
    static DECODING: RefCell<Option<Blob>> = const { RefCell::new(None) };
}

impl Default for Blob {
    fn default() -> Self {
        Blob::new(Vec::new())
    }
}

impl std::fmt::Debug for Blob {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "Blob({} bytes)", self.len())
    }
}

impl Deref for Blob {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        &self.source[self.range.clone()]
    }
}

impl Serialize for Blob {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_bytes(self)
    }
}

impl<'de> Deserialize<'de> for Blob {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct BlobVisitor;
        impl<'de> Visitor<'de> for BlobVisitor {
            type Value = Blob;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("a byte buffer")
            }
            fn visit_bytes<E: de::Error>(self, bytes: &[u8]) -> Result<Blob, E> {
                let shared = DECODING.with(|decoding| {
                    let decoding = decoding.borrow();
                    let whole = decoding.as_ref()?;
                    let start = (bytes.as_ptr() as usize).checked_sub(whole.as_ptr() as usize)?;
                    whole.part(start..start.checked_add(bytes.len())?)
                });
                Ok(shared.unwrap_or_else(|| Blob::new(bytes.to_vec())))
            }
            fn visit_byte_buf<E: de::Error>(self, bytes: Vec<u8>) -> Result<Blob, E> {
                Ok(Blob::new(bytes))
            }
        }
        deserializer.deserialize_bytes(BlobVisitor)
    }
}

/// Appends `value` as a LEB128 variable-length integer.
pub fn put_varint(out: &mut Vec<u8>, mut value: u32) {
    while value >= 0x80 {
        out.push(value as u8 | 0x80);
        value >>= 7;
    }
    out.push(value as u8);
}

/// Reads a variable-length integer, advancing `bytes`. `None` if truncated
/// or too large for a `u32`.
pub fn take_varint(bytes: &mut &[u8]) -> Option<u32> {
    let mut value = 0u64;
    for shift in (0..35).step_by(7) {
        let (&byte, rest) = bytes.split_first()?;
        *bytes = rest;
        value |= u64::from(byte & 0x7F) << shift;
        if byte & 0x80 == 0 {
            return u32::try_from(value).ok();
        }
    }
    None
}

/// An index section that stays in serialized form until first used.
///
/// A search needs only some of the index: the entity graph, for instance, is
/// read only by `@person:` filters and the graph commands. Loading it lazily
/// keeps start-up fast, and saving an untouched section is a plain copy.
/// Use it like the value it wraps; `Deref`/`DerefMut` decode on demand.
#[derive(Debug, Default)]
pub struct Lazy<T> {
    raw: Option<Blob>,
    value: OnceLock<T>,
}

impl<T> Lazy<T> {
    /// Wraps an already-built value.
    pub fn new(value: T) -> Self {
        Lazy { raw: None, value: OnceLock::from(value) }
    }
}

impl<T: DeserializeOwned + Default> Deref for Lazy<T> {
    type Target = T;
    fn deref(&self) -> &T {
        self.value.get_or_init(|| match &self.raw {
            // The file checksum was verified before this section was handed
            // over, so a failure is a bug. Falling back to an empty section
            // would silently erase the user's data on the next save.
            Some(blob) => blob
                .decode()
                .expect("index section passed its checksum but could not be decoded"),
            None => T::default(),
        })
    }
}

impl<T: DeserializeOwned + Default> DerefMut for Lazy<T> {
    fn deref_mut(&mut self) -> &mut T {
        let _: &T = self;
        self.raw = None;
        self.value.get_mut().expect("initialized above")
    }
}

impl<T: Serialize + DeserializeOwned + Default> Serialize for Lazy<T> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if let Some(blob) = &self.raw {
            return blob.serialize(serializer);
        }
        let value: &T = self;
        Blob::new(bincode::serialize(value).map_err(serde::ser::Error::custom)?).serialize(serializer)
    }
}

impl<'de, T> Deserialize<'de> for Lazy<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Ok(Lazy { raw: Some(Blob::deserialize(deserializer)?), value: OnceLock::new() })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn varints_round_trip_and_reject_bad_input() {
        let values = [0, 1, 127, 128, 16_383, 16_384, u32::MAX];
        let mut bytes = Vec::new();
        for value in values {
            put_varint(&mut bytes, value);
        }
        let mut rest = bytes.as_slice();
        for value in values {
            assert_eq!(take_varint(&mut rest), Some(value));
        }
        assert_eq!(take_varint(&mut rest), None);
        assert_eq!(take_varint(&mut [0xFFu8; 8].as_slice()), None);
    }

    #[test]
    fn blobs_inside_a_decoded_value_share_its_bytes() {
        let file = Blob::new(bincode::serialize(&(7u32, Blob::new(b"postings".to_vec()))).unwrap());
        let (number, inside): (u32, Blob) = file.decode().unwrap();
        assert_eq!((number, &inside[..]), (7, &b"postings"[..]));
        assert!(Arc::ptr_eq(&file.source, &inside.source));
        assert_eq!(&inside.part(4..8).unwrap()[..], b"ings");
        assert!(inside.part(4..9).is_none());
        // Read any other way, they are copies.
        let (_, copied): (u32, Blob) = bincode::deserialize(&file).unwrap();
        assert_eq!(&copied[..], b"postings");
        assert!(!Arc::ptr_eq(&file.source, &copied.source));
    }

    #[test]
    fn lazy_sections_survive_save_without_being_decoded_and_after_edits() {
        let original = Lazy::new(vec![1u32, 2, 3]);
        let bytes = bincode::serialize(&original).unwrap();
        let untouched: Lazy<Vec<u32>> = bincode::deserialize(&bytes).unwrap();
        assert_eq!(bincode::serialize(&untouched).unwrap(), bytes);
        assert!(untouched.value.get().is_none(), "saving must not force a decode");

        let mut edited: Lazy<Vec<u32>> = bincode::deserialize(&bytes).unwrap();
        edited.push(4);
        let bytes = bincode::serialize(&edited).unwrap();
        let reloaded: Lazy<Vec<u32>> = bincode::deserialize(&bytes).unwrap();
        assert_eq!(*reloaded, vec![1, 2, 3, 4]);
    }
}
