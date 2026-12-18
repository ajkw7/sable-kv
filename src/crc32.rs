/// Computes one byte step of IEEE 802.3 CRC32 (polynomial `0xEDB88320`, reflected)
/// without any slice indexing.
const fn crc32_step(mut state: u32, byte: u8) -> u32 {
    state ^= byte as u32;
    let mut j = 0;
    while j < 8 {
        if state & 1 != 0 {
            state = (state >> 1) ^ 0xEDB8_8320;
        } else {
            state >>= 1;
        }
        j += 1;
    }
    state
}

/// Computes the IEEE CRC32 checksum of `data`.
#[must_use]
pub fn crc32(data: &[u8]) -> u32 {
    let mut hasher = Crc32::new();
    hasher.update(data);
    hasher.finalize()
}

/// Incremental IEEE CRC32 hasher.
#[derive(Debug, Clone, Default)]
pub struct Crc32 {
    state: u32,
}

impl Crc32 {
    /// Creates a new CRC32 hasher.
    #[must_use]
    pub const fn new() -> Self {
        Self { state: 0xFFFF_FFFF }
    }

    /// Feeds bytes into the hasher.
    pub fn update(&mut self, data: &[u8]) {
        for &b in data {
            self.state = crc32_step(self.state, b);
        }
    }

    /// Finalizes and returns the CRC32 checksum.
    #[must_use]
    pub const fn finalize(&self) -> u32 {
        !self.state
    }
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
    fn known_test_vector() {
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
        assert_eq!(crc32(b""), 0x0000_0000);
    }

    #[test]
    fn incremental_matches_oneshot() {
        let mut h = Crc32::new();
        h.update(b"hello ");
        h.update(b"world");
        assert_eq!(h.finalize(), crc32(b"hello world"));
    }
}
