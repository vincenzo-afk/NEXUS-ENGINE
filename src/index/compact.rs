//! Building blocks for a small, fast-loading index file: raw byte blobs,
//! variable-length integers, sections that are only decoded when used, and a
//! cheap hash map keyed by document ID.

use serde::de::{self, DeserializeOwned, Visitor};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::collections::HashMap;
use std::hash::{BuildHasherDefault, Hasher};
use std::ops::{Deref, DerefMut};
use std::sync::OnceLock;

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

/// Bytes serialized as one block rather than element by element.
#[derive(Debug, Default, Clone)]
pub struct Blob(pub Vec<u8>);

impl Serialize for Blob {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_bytes(&self.0)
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
                Ok(Blob(bytes.to_vec()))
            }
            fn visit_byte_buf<E: de::Error>(self, bytes: Vec<u8>) -> Result<Blob, E> {
                Ok(Blob(bytes))
            }
        }
        deserializer.deserialize_byte_buf(BlobVisitor)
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
            Some(blob) => bincode::deserialize(&blob.0)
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
        Blob(bincode::serialize(value).map_err(serde::ser::Error::custom)?).serialize(serializer)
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
