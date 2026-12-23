use crate::codec::Decoder;
use crate::error::{Error, Result};

/// Default bits per key (~1% false positive rate with `k = 7`).
pub const DEFAULT_BITS_PER_KEY: usize = 10;

/// Per-SSTable Bloom filter using double-hashing.
#[derive(Debug, Clone)]
pub struct BloomFilter {
    bits: Vec<u8>,
    num_bits: u32,
    k: u8,
}

impl BloomFilter {
    /// Builds a Bloom filter from a slice of user keys.
    #[must_use]
    pub fn from_keys<'a, I>(keys: I, key_count: usize, bits_per_key: usize) -> Self
    where
        I: IntoIterator<Item = &'a [u8]>,
    {
        let mut nbits = key_count.saturating_mul(bits_per_key).max(64);
        // Round up to multiple of 8.
        nbits = (nbits + 7) & !7;
        let num_bytes = nbits / 8;
        let mut bits = vec![0u8; num_bytes];
        let num_bits = u32::try_from(nbits).unwrap_or(u32::MAX);

        // Optimal k = ln(2) * (m / n) ≈ 0.69 * bits_per_key, clamped to [1, 30].
        let k = ((bits_per_key as f64 * 0.69).round() as usize).clamp(1, 30) as u8;

        for key in keys {
            let (h1, h2) = hash_pair(key);
            for i in 0..u32::from(k) {
                let bit_pos = h1.wrapping_add(i.wrapping_mul(h2)) % num_bits;
                let byte_idx = (bit_pos / 8) as usize;
                let bit_mask = 1u8 << (bit_pos % 8);
                if let Some(slot) = bits.get_mut(byte_idx) {
                    *slot |= bit_mask;
                }
            }
        }

        Self { bits, num_bits, k }
    }

    /// Returns `false` if `key` is definitely not in the set, or `true` if it may be.
    #[must_use]
    pub fn may_contain(&self, key: &[u8]) -> bool {
        if self.num_bits == 0 || self.bits.is_empty() {
            return true;
        }
        let (h1, h2) = hash_pair(key);
        for i in 0..u32::from(self.k) {
            let bit_pos = h1.wrapping_add(i.wrapping_mul(h2)) % self.num_bits;
            let byte_idx = (bit_pos / 8) as usize;
            let bit_mask = 1u8 << (bit_pos % 8);
            match self.bits.get(byte_idx) {
                Some(&b) if (b & bit_mask) != 0 => {}
                _ => return false,
            }
        }
        true
    }

    /// Serializes the Bloom filter into bytes.
    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(5 + self.bits.len());
        out.push(self.k);
        out.extend_from_slice(&self.num_bits.to_le_bytes());
        out.extend_from_slice(&self.bits);
        out
    }

    /// Deserializes a Bloom filter from bytes.
    pub fn decode(data: &[u8]) -> Result<Self> {
        let mut dec = Decoder::new(data);
        let k = dec.read_u8()?;
        let num_bits = dec.read_u32()?;
        let expected_bytes = (num_bits as usize).div_ceil(8);
        let bits = dec.read_fixed(expected_bytes)?.to_vec();
        if dec.remaining() != 0 {
            return Err(Error::Corruption("trailing bytes in Bloom filter".into()));
        }
        Ok(Self { bits, num_bits, k })
    }
}

/// Computes two independent 32-bit hashes via 64-bit Murmur-style mixing.
fn hash_pair(key: &[u8]) -> (u32, u32) {
    let mut h: u64 = 0x9E37_79B9_7F4A_7C15;
    for &b in key {
        h ^= u64::from(b);
        h = h.wrapping_mul(0xBF58_476D_1CE4_E5B9);
        h ^= h >> 27;
    }
    h ^= (key.len() as u64).wrapping_mul(0x94D0_49BB_1331_11EB);
    h ^= h >> 30;
    h = h.wrapping_mul(0xBF58_476D_1CE4_E5B9);
    h ^= h >> 27;
    h = h.wrapping_mul(0x94D0_49BB_1331_11EB);
    h ^= h >> 31;

    let h1 = h as u32;
    let h2 = ((h >> 32) as u32) | 1; // ensure h2 is odd for full-period probing
    (h1, h2)
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]
mod tests {
    use super::*;

    #[test]
    fn zero_false_negatives_and_low_fpr() {
        let keys: Vec<Vec<u8>> = (0..5_000u32)
            .map(|i| format!("key-{i:06}").into_bytes())
            .collect();
        let bf = BloomFilter::from_keys(keys.iter().map(Vec::as_slice), keys.len(), 10);

        for k in &keys {
            assert!(bf.may_contain(k));
        }

        let mut fp = 0usize;
        let probes = 5_000u32;
        for i in 10_000..10_000 + probes {
            let k = format!("miss-{i:06}").into_bytes();
            if bf.may_contain(&k) {
                fp += 1;
            }
        }
        let fpr = fp as f64 / f64::from(probes);
        assert!(fpr < 0.025, "FPR too high: {fpr}");

        let encoded = bf.encode();
        let decoded = BloomFilter::decode(&encoded).unwrap();
        for k in &keys {
            assert!(decoded.may_contain(k));
        }
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    fn proof_bloom_zero_false_negatives() {
        let key: [u8; 4] = kani::any();
        let bits_per_key: usize = kani::any();
        kani::assume((1..=16).contains(&bits_per_key));
        let keys = [key.as_slice()];
        let bf = BloomFilter::from_keys(keys, 1, bits_per_key);
        assert!(bf.may_contain(&key));
    }

    #[kani::proof]
    fn proof_bloom_decode_arbitrary_no_panic() {
        let raw: [u8; 16] = kani::any();
        let len: usize = kani::any();
        kani::assume(len <= raw.len());
        if let Some(slice) = raw.get(..len) {
            let _ = BloomFilter::decode(slice);
        }
    }
}
