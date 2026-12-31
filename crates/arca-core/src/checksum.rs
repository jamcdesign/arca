//! Fletcher-64 as APFS stores it in the first 8 bytes of every object.

const MODULUS: u64 = 0xFFFF_FFFF;

/// Checksum of `data`, which is an object's bytes *after* the 8-byte checksum field.
/// `data.len()` must be a multiple of 4.
pub fn fletcher64(data: &[u8]) -> u64 {
    debug_assert!(data.len() % 4 == 0);
    let mut sum1: u64 = 0;
    let mut sum2: u64 = 0;
    for word in data.chunks_exact(4) {
        let w = u32::from_le_bytes(word.try_into().unwrap()) as u64;
        sum1 = (sum1 + w) % MODULUS;
        sum2 = (sum2 + sum1) % MODULUS;
    }
    let c1 = MODULUS - ((sum1 + sum2) % MODULUS);
    let c2 = MODULUS - ((sum1 + c1) % MODULUS);
    (c2 << 32) | c1
}

/// True when the block's stored checksum matches its contents.
pub fn verify(block: &[u8]) -> bool {
    if block.len() < 8 || block.len() % 4 != 0 {
        return false;
    }
    let stored = u64::from_le_bytes(block[..8].try_into().unwrap());
    stored == fletcher64(&block[8..])
}

/// Computes and stores the checksum. Only used to build test images.
#[cfg(test)]
pub(crate) fn seal(block: &mut [u8]) {
    let c = fletcher64(&block[8..]);
    block[..8].copy_from_slice(&c.to_le_bytes());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sealed_block_verifies_and_any_bit_flip_is_caught() {
        let mut block = vec![0u8; 4096];
        for (i, b) in block.iter_mut().enumerate().skip(8) {
            *b = (i * 31 % 251) as u8;
        }
        seal(&mut block);
        assert!(verify(&block));

        for pos in [8usize, 9, 100, 2048, 4095] {
            let mut bad = block.clone();
            bad[pos] ^= 0x01;
            assert!(!verify(&bad), "flip at {pos} not detected");
        }
    }

    #[test]
    fn all_zero_block_is_rejected() {
        assert!(!verify(&vec![0u8; 4096]));
    }

    #[test]
    fn odd_sizes_are_rejected() {
        assert!(!verify(&[0u8; 4]));
        assert!(!verify(&[0u8; 4097]));
    }
}
