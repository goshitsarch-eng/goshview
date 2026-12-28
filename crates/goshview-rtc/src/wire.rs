//! Big-endian accessors and the two CRC32 variants used on the wire.
//!
//! The accessors panic on short slices, so callers check lengths first.

#[inline]
pub fn rd_be16(p: &[u8]) -> u16 {
    u16::from_be_bytes([p[0], p[1]])
}

#[inline]
pub fn rd_be32(p: &[u8]) -> u32 {
    u32::from_be_bytes([p[0], p[1], p[2], p[3]])
}

#[inline]
pub fn wr_be16(p: &mut [u8], v: u16) {
    p[..2].copy_from_slice(&v.to_be_bytes());
}

#[inline]
pub fn wr_be32(p: &mut [u8], v: u32) {
    p[..4].copy_from_slice(&v.to_be_bytes());
}

#[inline]
pub fn wr_be64(p: &mut [u8], v: u64) {
    p[..8].copy_from_slice(&v.to_be_bytes());
}

fn crc32_reflected(data: &[u8], poly: u32) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &byte in data {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (poly & mask);
        }
    }
    !crc
}

/// CRC-32 (IEEE), used by the STUN FINGERPRINT attribute.
pub fn crc32(data: &[u8]) -> u32 {
    crc32_reflected(data, 0xEDB8_8320)
}

/// CRC-32C (Castagnoli), used by the SCTP common header.
pub fn crc32c(data: &[u8]) -> u32 {
    crc32_reflected(data, 0x82F6_3B78)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc_check_values() {
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
        assert_eq!(crc32c(b"123456789"), 0xE306_9283);
    }
}
