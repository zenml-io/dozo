//! Intern identical row sets in the existing v3 table. Each term still resolves to
//! exactly one ordinary Roaring bitmap. Readers need no new decoder or extra requests.

use super::{DozoError, HashMap, Result, RoaringBitmap};
use std::hash::{DefaultHasher, Hash, Hasher};

#[derive(Default)]
pub(super) struct Postings {
    pub(super) offsets: Vec<(u32, u32)>,
    pub(super) blob: Vec<u8>,
    candidates: HashMap<u64, usize>,
}

impl Postings {
    pub(super) fn intern(&mut self, bm: &RoaringBitmap) -> Result<u64> {
        let start = self.blob.len();
        bm.serialize_into(&mut self.blob)
            .map_err(|e| DozoError::Internal(format!("roaring serialize: {e}")))?;
        // The serialized bytes already live in the blob. Keep only a candidate index
        // per hash, and require byte equality so collisions never change results.
        let mut hasher = DefaultHasher::new();
        self.blob[start..].hash(&mut hasher);
        let hash = hasher.finish();
        if let Some(&id) = self.candidates.get(&hash) {
            let (offset, len) = self.offsets[id];
            let from = offset as usize;
            if self.blob[from..from + len as usize] == self.blob[start..] {
                self.blob.truncate(start);
                return Ok(id as u64);
            }
        }
        let offset = u32::try_from(start)
            .map_err(|_| DozoError::Internal("fts postings blob exceeds u32".into()))?;
        let end = u32::try_from(self.blob.len())
            .map_err(|_| DozoError::Internal("fts postings blob exceeds u32".into()))?;
        let id = self.offsets.len();
        self.offsets.push((offset, end - offset));
        self.candidates.insert(hash, id);
        Ok(id as u64)
    }
}
