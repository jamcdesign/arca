//! File names as APFS compares and hashes them.
//! See docs/apfs-read-spec.md section 8.4.

use unicode_normalization::UnicodeNormalization;

/// Whether Arca is sure how APFS folds the case of this (decomposed) character.
/// A few characters fold in ways the simple lower-case mapping does not give
/// (the German sharp s, the Greek final sigma, ligatures); names containing
/// them are refused rather than risk a wrong hash.
fn fold_is_certain(c: char) -> bool {
    let mut lower = c.to_lowercase();
    let (Some(low), None) = (lower.next(), lower.next()) else { return false };
    let mut upper = low.to_uppercase();
    let (Some(up), None) = (upper.next(), upper.next()) else { return false };
    let mut again = up.to_lowercase();
    again.next() == Some(low) && again.next().is_none()
}

/// The code points APFS compares: canonically decomposed and, on a
/// case-insensitive volume, case-folded. `None` when Arca is not sure of them.
pub fn normalize(name: &str, case_insensitive: bool) -> Option<Vec<u32>> {
    let mut out = Vec::with_capacity(name.len());
    for c in name.nfd() {
        if !case_insensitive {
            out.push(c as u32);
        } else if fold_is_certain(c) {
            out.push(c.to_lowercase().next().unwrap() as u32);
        } else {
            return None;
        }
    }
    Some(out)
}

fn crc32c(mut crc: u32, bytes: &[u8]) -> u32 {
    for &byte in bytes {
        crc ^= byte as u32;
        for _ in 0..8 {
            crc = if crc & 1 != 0 { (crc >> 1) ^ 0x82F6_3B78 } else { crc >> 1 };
        }
    }
    crc
}

/// The 22-bit hash stored in a directory entry's key.
pub fn hash(name: &str, case_insensitive: bool) -> Option<u32> {
    let mut crc = 0xFFFF_FFFF;
    for code_point in normalize(name, case_insensitive)? {
        crc = crc32c(crc, &code_point.to_le_bytes());
    }
    Some(crc & 0x3F_FFFF)
}

/// Why a name cannot be given to a new file, if it cannot.
pub fn check(name: &str) -> Result<(), &'static str> {
    if name.is_empty() || name == "." || name == ".." {
        return Err("empty or reserved name");
    }
    if name.len() > 255 {
        return Err("name longer than 255 bytes");
    }
    if name.contains(['/', '\0']) {
        return Err("name contains a slash or a NUL");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hashes_match_names_written_by_macos() {
        // From a case-insensitive volume written by macOS.
        for (name, expected) in [("root", 0x2d9c79), ("private-dir", 0x2b29a3), ("passwords.txt", 0x1668a3), ("a_link", 0x1c9b06), (".fseventsd", 0x272f85)] {
            assert_eq!(hash(name, true), Some(expected), "{name}");
        }
        assert_eq!(hash("PassWords.TXT", true), Some(0x1668a3));
        assert_eq!(hash("stra\u{df}e", true), None);
    }
}
