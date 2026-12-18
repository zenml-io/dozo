//! Kura's Bloom codec (kura-engine/src/bloom.rs), lifted out to try in Rattle's Rust dialect.
//! Changes from Kura's text: serde glue removed, `blake3` replaced by `standin_digest` (FNV-1a,
//! NOT Kura's hash), `KuraError` replaced by a local enum. `main` is a self-check.

#[derive(Debug)]
pub enum KuraError { CorruptData(String) }
type Result<T> = std::result::Result<T, KuraError>;

/// Stand-in for blake3: 16 bytes from two FNV-1a passes with different offsets.
fn standin_digest(parts: &[&[u8]]) -> [u8; 16] {
    let mut out = [0u8; 16];
    for (half, seed) in [0xcbf2_9ce4_8422_2325u64, 0x8422_2325_cbf2_9ce4u64].into_iter().enumerate() {
        let mut h = seed;
        for part in parts {
            for &b in part.iter() {
                h = (h ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3);
            }
        }
        out[half * 8..half * 8 + 8].copy_from_slice(&h.to_le_bytes());
    }
    out
}

#[derive(Clone, Debug)]
pub struct CompactBloom {
    pub num_hashes: u8,
    pub bits: Vec<u8>,
}

const B64_ALPHABET: &[u8; 64] =
    b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

fn encode_base64(input: &[u8]) -> String {
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(B64_ALPHABET[((n >> 18) & 63) as usize] as char);
        out.push(B64_ALPHABET[((n >> 12) & 63) as usize] as char);
        if chunk.len() > 1 {
            out.push(B64_ALPHABET[((n >> 6) & 63) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(B64_ALPHABET[(n & 63) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

fn decode_base64(input: &str) -> std::result::Result<Vec<u8>, &'static str> {
    let bytes = input.as_bytes();
    if !bytes.len().is_multiple_of(4) {
        return Err("invalid base64 length");
    }
    let val = |c: u8| -> std::result::Result<u32, &'static str> {
        match c {
            b'A'..=b'Z' => Ok((c - b'A') as u32),
            b'a'..=b'z' => Ok((c - b'a' + 26) as u32),
            b'0'..=b'9' => Ok((c - b'0' + 52) as u32),
            b'+' => Ok(62),
            b'/' => Ok(63),
            _ => Err("invalid base64 character"),
        }
    };
    let mut out = Vec::with_capacity((bytes.len() / 4) * 3);
    let last = bytes.len() / 4;
    for (i, chunk) in bytes.chunks_exact(4).enumerate() {
        let a = val(chunk[0])?;
        let b = val(chunk[1])?;
        let pad2 = chunk[2] == b'=';
        let pad3 = chunk[3] == b'=';
        // Padding only ends the final quad, and `x=y` is not padding: reject non-canonical input
        // so a stored filter decodes to exactly the bits that were written.
        if (pad3 || pad2) && i + 1 != last || pad2 && !pad3 {
            return Err("misplaced base64 padding");
        }
        let c = if pad2 { 0 } else { val(chunk[2])? };
        let d = if pad3 { 0 } else { val(chunk[3])? };
        // The bits a padded quad drops must be zero, or two strings decode to the same filter.
        if (pad2 && (b & 0x0f) != 0) || (pad3 && (c & 0x03) != 0) {
            return Err("non-zero base64 padding bits");
        }
        let n = (a << 18) | (b << 12) | (c << 6) | d;
        out.push(((n >> 16) & 0xff) as u8);
        if !pad2 {
            out.push(((n >> 8) & 0xff) as u8);
        }
        if !pad3 {
            out.push((n & 0xff) as u8);
        }
    }
    Ok(out)
}

impl CompactBloom {
    pub fn with_capacity(expected_items: usize, bits_per_item: usize, max_bytes: usize) -> Self {
        let items = expected_items.max(1);
        let raw_bits = items.saturating_mul(bits_per_item.max(8));
        let byte_len = raw_bits.div_ceil(8).clamp(16, max_bytes.max(16));
        // Optimal k ~= (m/n) * ln(2), clamped to [3, 10]
        let total_bits = byte_len * 8;
        let k = (((total_bits as f64) / (items as f64)) * std::f64::consts::LN_2)
            .round()
            .clamp(3.0, 10.0) as u8;
        Self {
            num_hashes: k,
            bits: vec![0u8; byte_len],
        }
    }

    fn hash_pair(item: &[u8]) -> (u64, u64) {
        let bytes = standin_digest(&[item]);
        let h1 = u64::from_le_bytes(bytes[0..8].try_into().unwrap());
        let h2 = u64::from_le_bytes(bytes[8..16].try_into().unwrap()) | 1;
        (h1, h2)
    }

    pub fn insert_bytes(&mut self, item: &[u8]) {
        if self.bits.is_empty() {
            return;
        }
        let bit_len = (self.bits.len() as u64) * 8;
        let (h1, h2) = Self::hash_pair(item);
        for i in 0..u64::from(self.num_hashes) {
            let idx = (h1.wrapping_add(i.wrapping_mul(h2)) % bit_len) as usize;
            self.bits[idx / 8] |= 1u8 << (idx % 8);
        }
    }

    pub fn might_contain_bytes(&self, item: &[u8]) -> bool {
        if self.bits.is_empty() {
            return true;
        }
        let bit_len = (self.bits.len() as u64) * 8;
        let (h1, h2) = Self::hash_pair(item);
        for i in 0..u64::from(self.num_hashes) {
            let idx = (h1.wrapping_add(i.wrapping_mul(h2)) % bit_len) as usize;
            if (self.bits[idx / 8] & (1u8 << (idx % 8))) == 0 {
                return false;
            }
        }
        true
    }
}

/// Both filters of one run, as stored in its Bloom frame.
#[derive(Clone, Debug)]
pub struct RunBlooms {
    pub trace: CompactBloom,
    pub thread: CompactBloom,
}

impl RunBlooms {
    /// Filters that match everything (empty bitsets): what a run whose frame failed to decode
    /// gets, so it is never pruned and its frame is not re-fetched by every query.
    pub fn match_all() -> Self {
        let none = || CompactBloom { num_hashes: 0, bits: Vec::new() };
        Self { trace: none(), thread: none() }
    }
}

/// zstd skippable-frame magic (any of `0x184D2A50..=0x184D2A5F`): zstd decoders skip the frame.
const SKIPPABLE_MAGIC: u32 = 0x184D_2A5B;
/// Payload magic + format version inside the skippable frame.
const BLOOM_FRAME_MAGIC: &[u8; 5] = b"KRBL\x01";
const FRAME_HEADER_LEN: usize = 8;
const CHECKSUM_LEN: usize = 8;
/// The largest frame Kura writes is ~48 KiB (32 KiB trace + 16 KiB thread filters); anything far
/// bigger is corruption, refused before it is fetched or decoded.
pub const MAX_BLOOM_FRAME_BYTES: u64 = 256 * 1024;
/// `num_hashes` bound for a stored filter (the writer uses 3..=10); bounds per-lookup work.
const MAX_NUM_HASHES: u8 = 32;

impl RunBlooms {
    /// Bytes this value holds in RAM: its weight in `RunIo`'s decoded cache.
    pub fn heap_bytes(&self) -> usize {
        self.trace.bits.len() + self.thread.bits.len() + 64
    }
}

/// First 8 bytes of `blake3(len(run_id) u32 LE | run_id | body)`. Binding the run id means a frame
/// that is valid for run A does not verify as run B's.
fn frame_checksum(run_id: &str, body: &[u8]) -> [u8; CHECKSUM_LEN] {
    standin_digest(&[&(run_id.len() as u32).to_le_bytes(), run_id.as_bytes(), body])[..CHECKSUM_LEN].try_into().unwrap()
}

/// Encode both filters of run `run_id` as one zstd skippable frame:
/// `magic u32 LE | payload_len u32 LE | "KRBL" 0x01 | (k u8, len u32 LE, bits) x2 | checksum`,
/// where `checksum` is [`frame_checksum`] over the run id and everything after the header.
pub fn encode_bloom_frame(run_id: &str, blooms: &RunBlooms) -> Vec<u8> {
    let mut payload = Vec::with_capacity(32 + blooms.trace.bits.len() + blooms.thread.bits.len());
    payload.extend_from_slice(BLOOM_FRAME_MAGIC);
    for b in [&blooms.trace, &blooms.thread] {
        payload.push(b.num_hashes);
        payload.extend_from_slice(&(b.bits.len() as u32).to_le_bytes());
        payload.extend_from_slice(&b.bits);
    }
    let sum = frame_checksum(run_id, &payload);
    payload.extend_from_slice(&sum);
    let mut out = Vec::with_capacity(FRAME_HEADER_LEN + payload.len());
    out.extend_from_slice(&SKIPPABLE_MAGIC.to_le_bytes());
    out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    out.extend_from_slice(&payload);
    out
}

/// Decode run `run_id`'s frame written by [`encode_bloom_frame`]. Every length is checked against
/// the bytes actually present and the checksum (which covers `run_id`) must match, so a
/// truncated, bit-rotted, foreign or other-run frame is `CorruptData`, never a panic, a huge
/// allocation, or a filter with silently wrong bits (wrong bits would mean false negatives:
/// lookups and GDPR deletes that skip a run holding the trace). The `usize` is the decoded
/// value's weight for `RunIo`'s decoded cache ([`RunBlooms::heap_bytes`]).
pub fn decode_bloom_frame(run_id: &str, raw: &[u8]) -> Result<(RunBlooms, usize)> {
    let corrupt = |why: &str| KuraError::CorruptData(format!("bloom frame: {why}"));
    if raw.len() as u64 > MAX_BLOOM_FRAME_BYTES {
        return Err(corrupt("frame too large"));
    }
    let (header, payload) = raw.split_at_checked(FRAME_HEADER_LEN).ok_or_else(|| corrupt("truncated header"))?;
    if header[..4] != SKIPPABLE_MAGIC.to_le_bytes() {
        return Err(corrupt("bad frame magic"));
    }
    if u32::from_le_bytes(header[4..8].try_into().unwrap()) as usize != payload.len() {
        return Err(corrupt("frame length mismatch"));
    }
    let (body, sum) = payload
        .split_at_checked(payload.len().saturating_sub(CHECKSUM_LEN))
        .filter(|(_, s)| s.len() == CHECKSUM_LEN)
        .ok_or_else(|| corrupt("truncated checksum"))?;
    if frame_checksum(run_id, body) != *sum {
        return Err(corrupt("checksum mismatch"));
    }
    let mut rest = body.strip_prefix(BLOOM_FRAME_MAGIC).ok_or_else(|| corrupt("bad payload magic"))?;
    let mut take = || -> Result<CompactBloom> {
        let (&k, tail) = rest.split_first().ok_or_else(|| corrupt("truncated filter"))?;
        let (len, tail) = tail.split_at_checked(4).ok_or_else(|| corrupt("truncated filter length"))?;
        let len = u32::from_le_bytes(len.try_into().unwrap()) as usize;
        let (bits, tail) = tail.split_at_checked(len).ok_or_else(|| corrupt("filter longer than frame"))?;
        if !(1..=MAX_NUM_HASHES).contains(&k) || bits.is_empty() {
            return Err(corrupt("invalid filter parameters"));
        }
        rest = tail;
        Ok(CompactBloom { num_hashes: k, bits: bits.to_vec() })
    };
    let trace = take()?;
    let thread = take()?;
    if !rest.is_empty() {
        return Err(corrupt("trailing bytes"));
    }
    let blooms = RunBlooms { trace, thread };
    let weight = blooms.heap_bytes();
    Ok((blooms, weight))
}

/// Find the Bloom frame that ends `tail` (the last bytes of a `routes` extent) without knowing
/// its length, for runs whose `routes_bloom_len` an older writer dropped from `CURRENT`. Only a
/// frame whose length field reaches exactly to the end of `tail` and whose checksum matches is
/// accepted, so compressed `routes` bytes that happen to contain the magic are never mistaken
/// for a frame.
pub fn find_trailing_bloom_frame(run_id: &str, tail: &[u8]) -> Option<RunBlooms> {
    let magic = SKIPPABLE_MAGIC.to_le_bytes();
    (0..tail.len().saturating_sub(FRAME_HEADER_LEN - 1)).find_map(|i| {
        let frame = &tail[i..];
        let fits = frame[..4] == magic
            && u32::from_le_bytes(frame[4..8].try_into().unwrap()) as usize == frame.len() - FRAME_HEADER_LEN;
        fits.then(|| decode_bloom_frame(run_id, frame).ok()).flatten().map(|(b, _)| b)
    })
}


fn main() {
    // 1. No false negatives, few false positives (Kura's own unit test).
    let mut bloom = CompactBloom::with_capacity(1_000, 10, 8_192);
    for i in 0u32..1_000 {
        bloom.insert_bytes(format!("thread-{i:06}").as_bytes());
    }
    let missing = (0u32..1_000).filter(|i| !bloom.might_contain_bytes(format!("thread-{i:06}").as_bytes())).count();
    let fps = (1_000u32..2_000).filter(|i| bloom.might_contain_bytes(format!("thread-{i:06}").as_bytes())).count();
    println!("k={} bytes={} false_negatives={missing} false_positives={fps}/1000", bloom.num_hashes, bloom.bits.len());

    // 2. base64 round trip, and rejection of non-canonical input.
    let b64 = encode_base64(&bloom.bits);
    println!("base64 round trip: {}", decode_base64(&b64).as_deref() == Ok(&bloom.bits[..]));
    println!("base64 rejects: {:?} {:?} {:?}", decode_base64("QUJ"), decode_base64("QR=="), decode_base64("Q=JD"));

    // 3. Frame round trip, wrong run id, and every single-byte corruption and truncation.
    let blooms = RunBlooms { trace: bloom.clone(), thread: CompactBloom::with_capacity(10, 10, 64) };
    let frame = encode_bloom_frame("run-a", &blooms);
    let (back, weight) = decode_bloom_frame("run-a", &frame).unwrap();
    println!("frame len={} weight={weight} round trip: {}", frame.len(), back.trace.bits == blooms.trace.bits && back.thread.bits == blooms.thread.bits);
    println!("other run refused: {}", decode_bloom_frame("run-b", &frame).is_err());
    let mut accepted = 0usize;
    for i in 0..frame.len() {
        let mut bad = frame.clone();
        bad[i] ^= 0x40;
        accepted += usize::from(decode_bloom_frame("run-a", &bad).is_ok());
        accepted += usize::from(decode_bloom_frame("run-a", &frame[..i]).is_ok());
    }
    println!("corrupted or truncated frames accepted: {accepted} of {}", frame.len() * 2);

    // 4. Find the frame at the end of a longer extent that also holds a decoy magic.
    let mut extent = SKIPPABLE_MAGIC.to_le_bytes().to_vec();
    extent.extend_from_slice(&[9, 0, 0, 0, 1, 2, 3]);
    extent.extend_from_slice(&frame);
    println!("trailing frame found: {}", find_trailing_bloom_frame("run-a", &extent).is_some());
    println!("match_all never prunes: {}", RunBlooms::match_all().trace.might_contain_bytes(b"anything"));
}
